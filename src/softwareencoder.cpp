#include "softwareencoder.h"

#include "chroma.h"
#include "color.h"

#include <wels/codec_api.h>

#include <algorithm>
#include <cstring>
#include <limits>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

namespace gliff {
namespace {

struct I420Frame {
  std::vector<std::uint8_t> y;
  std::vector<std::uint8_t> u;
  std::vector<std::uint8_t> v;
};

I420Frame toI420(const Nv12& source) {
  const auto chromaSamples = source.width * source.height / 4;
  I420Frame result{source.y, std::vector<std::uint8_t>(chromaSamples),
                   std::vector<std::uint8_t>(chromaSamples)};
  for (std::size_t sample = 0; sample < chromaSamples; ++sample) {
    result.u[sample] = source.uv[2 * sample];
    result.v[sample] = source.uv[2 * sample + 1];
  }
  return result;
}

Nv12 toSingle420(const Yuv444& source) {
  Nv12 result(source.width, source.height);
  result.y = source.y;
  for (std::size_t row = 0; row < source.height; row += 2) {
    for (std::size_t column = 0; column < source.width; column += 2) {
      const auto input = row * source.width + column;
      const auto output = (row / 2) * source.width + column;
      result.uv[output] = source.u[input];
      result.uv[output + 1] = source.v[input];
    }
  }
  return result;
}

void requireCodecSuccess(int result, const char* operation) {
  if (result != cmResultSuccess) {
    throw std::runtime_error(std::string("OpenH264 failed to ") + operation +
                             " (error " + std::to_string(result) + ")");
  }
}

}  // namespace

struct SoftwareEncoder::Impl {
  SoftwareEncoderSettings settings;
  ChromaMode chroma;
  ISVCEncoder* main = nullptr;
  ISVCEncoder* auxiliary = nullptr;
  quint64 frameNumber = 0;

  Impl(SoftwareEncoderSettings encoderSettings, ChromaMode mode)
      : settings(encoderSettings), chroma(mode) {
    if (chroma != ChromaMode::Single420 && chroma != ChromaMode::Dual420) {
      throw std::invalid_argument("software H.264 encoder requires a 4:2:0 chroma mode");
    }
    if (settings.width == 0 || settings.height == 0 ||
        (settings.width & 1U) != 0 || (settings.height & 1U) != 0 ||
        settings.width > SoftwareEncoder::kMaxWidth ||
        settings.height > SoftwareEncoder::kMaxHeight) {
      throw std::invalid_argument("software H.264 dimensions must be even and at most 3840x2160");
    }
    if (settings.bitrate == 0 ||
        settings.bitrate > static_cast<quint32>(std::numeric_limits<int>::max()) ||
        settings.framerate == 0 || settings.framerate > 120) {
      throw std::invalid_argument("software H.264 bitrate or framerate is out of range");
    }
    main = createEncoder();
    try {
      if (chroma == ChromaMode::Dual420) {
        auxiliary = createEncoder();
      }
    } catch (...) {
      destroy(main);
      throw;
    }
  }

  ~Impl() {
    destroy(auxiliary);
    destroy(main);
  }

  static void destroy(ISVCEncoder*& encoder) noexcept {
    if (!encoder) {
      return;
    }
    encoder->Uninitialize();
    WelsDestroySVCEncoder(encoder);
    encoder = nullptr;
  }

  ISVCEncoder* createEncoder() const {
    ISVCEncoder* encoder = nullptr;
    requireCodecSuccess(WelsCreateSVCEncoder(&encoder), "create encoder");
    try {
      SEncParamExt params{};
      requireCodecSuccess(encoder->GetDefaultParams(&params), "read default parameters");
      params.iUsageType = SCREEN_CONTENT_REAL_TIME;
      params.iPicWidth = static_cast<int>(settings.width);
      params.iPicHeight = static_cast<int>(settings.height);
      params.iTargetBitrate = static_cast<int>(settings.bitrate);
      params.iRCMode = RC_BITRATE_MODE;
      params.fMaxFrameRate = static_cast<float>(settings.framerate);
      params.iTemporalLayerNum = 1;
      params.iSpatialLayerNum = 1;
      params.iComplexityMode = MEDIUM_COMPLEXITY;
      params.uiIntraPeriod = settings.framerate * 2;
      params.iNumRefFrame = 1;
      params.bEnableFrameSkip = false;
      params.iMaxBitrate = static_cast<int>(settings.bitrate);
      params.iMinQp = 12;
      params.iMaxQp = 35;
      params.iMultipleThreadIdc = 1;
      auto& layer = params.sSpatialLayers[0];
      layer.iVideoWidth = static_cast<int>(settings.width);
      layer.iVideoHeight = static_cast<int>(settings.height);
      layer.fFrameRate = static_cast<float>(settings.framerate);
      layer.iSpatialBitrate = static_cast<int>(settings.bitrate);
      layer.iMaxSpatialBitrate = static_cast<int>(settings.bitrate);
      layer.uiProfileIdc = PRO_BASELINE;
      layer.iDLayerQp = 26;
      layer.sSliceArgument.uiSliceMode = SM_SINGLE_SLICE;
      layer.bVideoSignalTypePresent = true;
      layer.uiVideoFormat = VF_UNDEF;
      layer.bFullRange = false;
      layer.bColorDescriptionPresent = true;
      layer.uiColorPrimaries = CP_BT709;
      layer.uiTransferCharacteristics = TRC_BT709;
      layer.uiColorMatrix = CM_BT709;

      int traceLevel = WELS_LOG_QUIET;
      requireCodecSuccess(encoder->SetOption(ENCODER_OPTION_TRACE_LEVEL, &traceLevel),
                           "silence codec logging");
      requireCodecSuccess(encoder->InitializeExt(&params), "initialize encoder");

      int format = videoFormatI420;
      requireCodecSuccess(encoder->SetOption(ENCODER_OPTION_DATAFORMAT, &format),
                           "set I420 input format");
      return encoder;
    } catch (...) {
      destroy(encoder);
      throw;
    }
  }

  QByteArray encodeOne(ISVCEncoder* encoder, const I420Frame& frame,
                       quint64 timestampMs, bool forceKeyframe,
                       bool* keyframe) const {
    if (forceKeyframe) {
      requireCodecSuccess(encoder->ForceIntraFrame(true), "request keyframe");
    }
    SSourcePicture picture{};
    picture.iColorFormat = videoFormatI420;
    picture.iPicWidth = static_cast<int>(settings.width);
    picture.iPicHeight = static_cast<int>(settings.height);
    picture.iStride[0] = static_cast<int>(settings.width);
    picture.iStride[1] = picture.iStride[2] = static_cast<int>(settings.width / 2);
    picture.pData[0] = const_cast<unsigned char*>(frame.y.data());
    picture.pData[1] = const_cast<unsigned char*>(frame.u.data());
    picture.pData[2] = const_cast<unsigned char*>(frame.v.data());
    picture.uiTimeStamp = static_cast<long long>(timestampMs);

    SFrameBSInfo info{};
    requireCodecSuccess(encoder->EncodeFrame(&picture, &info), "encode frame");
    if (info.iLayerNum < 0 || info.iLayerNum > MAX_LAYER_NUM_OF_FRAME ||
        info.iFrameSizeInBytes < 0) {
      throw std::runtime_error("OpenH264 returned invalid frame metadata");
    }
    *keyframe = info.eFrameType == videoFrameTypeIDR ||
                info.eFrameType == videoFrameTypeI;
    QByteArray output;
    for (int layerIndex = 0; layerIndex < info.iLayerNum; ++layerIndex) {
      const auto& layer = info.sLayerInfo[layerIndex];
      if (layer.iNalCount < 0 || (layer.iNalCount > 0 &&
                                  (!layer.pBsBuf || !layer.pNalLengthInByte))) {
        throw std::runtime_error("OpenH264 returned an invalid bitstream layer");
      }
      const auto* nal = layer.pBsBuf;
      for (int nalIndex = 0; nalIndex < layer.iNalCount; ++nalIndex) {
        const int length = layer.pNalLengthInByte[nalIndex];
        if (length < 0) {
          throw std::runtime_error("OpenH264 returned a negative NAL length");
        }
        if (length > 0) {
          output.append(reinterpret_cast<const char*>(nal), length);
          nal += length;
        }
      }
    }
    return output;
  }

  EncodedVideoFrame encode(std::span<const std::uint8_t> bgra,
                           std::size_t stride, bool forceKeyframe) {
    auto full = bgraToYuv444(bgra, stride, settings.width, settings.height);
    I420Frame mainFrame;
    I420Frame auxiliaryFrame;
    if (chroma == ChromaMode::Dual420) {
      auto streams = splitYuv444(full);
      mainFrame = toI420(streams.first);
      auxiliaryFrame = toI420(streams.second);
    } else {
      mainFrame = toI420(toSingle420(full));
    }

    const quint64 timestampMs = frameNumber * 1000 / settings.framerate;
    ++frameNumber;
    EncodedVideoFrame result;
    bool mainKeyframe = false;
    result.mainStream = encodeOne(main, mainFrame, timestampMs, forceKeyframe,
                                  &mainKeyframe);
    if (auxiliary) {
      bool auxiliaryKeyframe = false;
      result.auxiliaryStream = encodeOne(auxiliary, auxiliaryFrame, timestampMs,
                                        forceKeyframe, &auxiliaryKeyframe);
      result.keyframe = mainKeyframe && auxiliaryKeyframe;
    } else {
      result.keyframe = mainKeyframe;
    }
    return result;
  }
};

SoftwareEncoder::SoftwareEncoder(SoftwareEncoderSettings settings, ChromaMode chroma)
    : m_impl(std::make_unique<Impl>(settings, chroma)) {}

SoftwareEncoder::~SoftwareEncoder() = default;

EncodedVideoFrame SoftwareEncoder::encode(std::span<const std::uint8_t> bgra,
                                          std::size_t stride,
                                          bool forceKeyframe) {
  return m_impl->encode(bgra, stride, forceKeyframe);
}

}  // namespace gliff
