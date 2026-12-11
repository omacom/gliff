#include "softwaredecoder.h"

#include "chroma.h"
#include "color.h"

#include <wels/codec_api.h>

#include <algorithm>
#include <cstring>
#include <limits>
#include <stdexcept>
#include <string>
#include <vector>

namespace gliff {
namespace {

struct DecoderHandle final {
  ISVCDecoder* value = nullptr;
  bool initialized = false;

  void reset() noexcept {
    if (value && initialized) value->Uninitialize();
    if (value) {
      WelsDestroyDecoder(value);
      value = nullptr;
      initialized = false;
    }
  }

  ~DecoderHandle() { reset(); }

  DecoderHandle() = default;
  DecoderHandle(const DecoderHandle&) = delete;
  DecoderHandle& operator=(const DecoderHandle&) = delete;
  DecoderHandle(DecoderHandle&& other) noexcept
      : value(other.value), initialized(other.initialized) {
    other.value = nullptr;
    other.initialized = false;
  }
  DecoderHandle& operator=(DecoderHandle&& other) noexcept {
    if (this == &other) return *this;
    reset();
    value = other.value;
    initialized = other.initialized;
    other.value = nullptr;
    other.initialized = false;
    return *this;
  }
};

void requireCodecSuccess(long result, const char* operation) {
  if (result != cmResultSuccess) {
    throw std::runtime_error(std::string("OpenH264 failed to ") + operation +
                             " (error " + std::to_string(result) + ")");
  }
}

DecoderHandle createDecoder() {
  DecoderHandle result;
  requireCodecSuccess(WelsCreateDecoder(&result.value), "create decoder");
  SDecodingParam parameters{};
  parameters.sVideoProperty.eVideoBsType = VIDEO_BITSTREAM_AVC;
  parameters.uiTargetDqLayer = 255;
  parameters.eEcActiveIdc = ERROR_CON_FRAME_COPY;
  requireCodecSuccess(result.value->Initialize(&parameters), "initialize decoder");
  result.initialized = true;
  int traceLevel = WELS_LOG_QUIET;
  requireCodecSuccess(result.value->SetOption(DECODER_OPTION_TRACE_LEVEL, &traceLevel),
                      "silence decoder logging");
  return result;
}

std::optional<Nv12> decodeI420(ISVCDecoder* decoder, QByteArrayView accessUnit,
                              quint32 expectedWidth, quint32 expectedHeight) {
  if (!decoder || accessUnit.isEmpty()) return std::nullopt;
  if (accessUnit.size() > std::numeric_limits<int>::max()) {
    throw std::length_error("H.264 access unit exceeds the OpenH264 limit");
  }

  unsigned char* planes[3] = {nullptr, nullptr, nullptr};
  SBufferInfo output{};
  const long result = decoder->DecodeFrameNoDelay(
      reinterpret_cast<const unsigned char*>(accessUnit.data()),
      static_cast<int>(accessUnit.size()), planes, &output);
  if (result != dsErrorFree && result != dsFramePending) {
    throw std::runtime_error("OpenH264 could not decode a frame");
  }
  if (output.iBufferStatus == 0) return std::nullopt;

  const auto& system = output.UsrData.sSystemBuffer;
  if (system.iFormat != videoFormatI420 || system.iWidth <= 0 || system.iHeight <= 0 ||
      (system.iWidth & 1) != 0 || (system.iHeight & 1) != 0 ||
      system.iWidth != static_cast<int>(expectedWidth) ||
      system.iHeight != static_cast<int>(expectedHeight) || !planes[0] || !planes[1] ||
      !planes[2]) {
    throw std::runtime_error("OpenH264 returned an invalid I420 frame");
  }
  const int yStride = system.iStride[0];
  const int uvStride = system.iStride[1];
  if (yStride < system.iWidth || uvStride < system.iWidth / 2) {
    throw std::runtime_error("OpenH264 returned invalid I420 strides");
  }

  Nv12 frame(expectedWidth, expectedHeight);
  for (quint32 row = 0; row < expectedHeight; ++row) {
    std::copy_n(planes[0] + static_cast<std::size_t>(row) * yStride,
                expectedWidth,
                frame.y.begin() + static_cast<std::ptrdiff_t>(row * expectedWidth));
  }
  for (quint32 row = 0; row < expectedHeight / 2; ++row) {
    auto* destination = frame.uv.data() + static_cast<std::size_t>(row) * expectedWidth;
    const auto* u = planes[1] + static_cast<std::size_t>(row) * uvStride;
    const auto* v = planes[2] + static_cast<std::size_t>(row) * uvStride;
    for (quint32 column = 0; column < expectedWidth / 2; ++column) {
      destination[column * 2] = u[column];
      destination[column * 2 + 1] = v[column];
    }
  }
  return frame;
}

}  // namespace

struct SoftwareDecoder::Impl final {
  quint32 width;
  quint32 height;
  ChromaMode chroma;
  DecoderHandle main;
  DecoderHandle auxiliary;

  Impl(quint32 frameWidth, quint32 frameHeight, ChromaMode mode)
      : width(frameWidth), height(frameHeight), chroma(mode), main(createDecoder()) {
    if (width < 2 || height < 2 || (width & 1U) != 0 || (height & 1U) != 0 ||
        width > 4096 || height > 4096) {
      throw std::invalid_argument("H.264 dimensions must be even and at most 4096x4096");
    }
    if (chroma != ChromaMode::Single420 && chroma != ChromaMode::Dual420) {
      throw std::invalid_argument("CPU decoder requires a 4:2:0 chroma mode");
    }
    if (chroma == ChromaMode::Dual420) auxiliary = createDecoder();
  }

  std::optional<DecodedVideoFrame> decode(QByteArrayView mainBytes,
                                           QByteArrayView auxiliaryBytes) {
    auto mainFrame = decodeI420(main.value, mainBytes, width, height);
    std::optional<Nv12> auxiliaryFrame;
    if (chroma == ChromaMode::Dual420) {
      auxiliaryFrame = decodeI420(auxiliary.value, auxiliaryBytes, width, height);
      if (mainFrame.has_value() != auxiliaryFrame.has_value()) {
        throw std::runtime_error("main and auxiliary H.264 streams fell out of step");
      }
    } else if (!auxiliaryBytes.isEmpty()) {
      throw std::invalid_argument("single-stream H.264 frame includes auxiliary data");
    }
    if (!mainFrame) return std::nullopt;

    Yuv444 full = chroma == ChromaMode::Dual420
                      ? recombineYuv444(*mainFrame, *auxiliaryFrame)
                      : nv12ToYuv444(*mainFrame);
    const auto pixels = yuv444ToBgra(full);
    DecodedVideoFrame result;
    result.width = width;
    result.height = height;
    result.bgra = QByteArray(reinterpret_cast<const char*>(pixels.data()),
                             static_cast<qsizetype>(pixels.size()));
    return result;
  }
};

SoftwareDecoder::SoftwareDecoder(quint32 width, quint32 height, ChromaMode chroma)
    : m_impl(std::make_unique<Impl>(width, height, chroma)) {}

SoftwareDecoder::~SoftwareDecoder() = default;

std::optional<DecodedVideoFrame> SoftwareDecoder::decode(
    QByteArrayView mainStream, QByteArrayView auxiliaryStream) {
  return m_impl->decode(mainStream, auxiliaryStream);
}

}  // namespace gliff
