#include "hardwareencoder.h"

#include "chroma.h"
#include "color.h"

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <libavutil/dict.h>
}

#include <algorithm>
#include <cstring>
#include <stdexcept>
#include <string>
#include <utility>

namespace gliff {
namespace {

std::string avError(int code) {
  char buffer[AV_ERROR_MAX_STRING_SIZE]{};
  av_strerror(code, buffer, sizeof(buffer));
  return buffer;
}

void requireAv(int code, const char* operation) {
  if (code < 0) {
    throw std::runtime_error(std::string("VA-API H.264 could not ") + operation +
                             ": " + avError(code));
  }
}

}  // namespace

struct HardwareEncoder::Impl {
  struct Stream {
    AVCodecContext* codec = nullptr;
    AVBufferRef* frames = nullptr;
    AVFrame* softwareFrame = nullptr;
    AVFrame* hardwareFrame = nullptr;
    AVPacket* packet = nullptr;

    ~Stream() {
      av_packet_free(&packet);
      av_frame_free(&hardwareFrame);
      av_frame_free(&softwareFrame);
      av_buffer_unref(&frames);
      avcodec_free_context(&codec);
    }
  };

  SoftwareEncoderSettings settings;
  ChromaMode chroma;
  AVBufferRef* device = nullptr;
  Stream main;
  Stream auxiliary;
  quint64 frameNumber = 0;

  Impl(SoftwareEncoderSettings encoderSettings, ChromaMode mode)
      : settings(encoderSettings), chroma(mode) {
    if (chroma != ChromaMode::Single420 && chroma != ChromaMode::Dual420) {
      throw std::invalid_argument("VA-API H.264 requires a 4:2:0 chroma mode");
    }
    if (settings.width == 0 || settings.height == 0 ||
        (settings.width & 1U) != 0 || (settings.height & 1U) != 0 ||
        settings.width > SoftwareEncoder::kMaxWidth ||
        settings.height > SoftwareEncoder::kMaxHeight || settings.bitrate == 0 ||
        settings.framerate == 0 || settings.framerate > 120) {
      throw std::invalid_argument("VA-API H.264 settings are out of range");
    }

    const int deviceResult = av_hwdevice_ctx_create(
        &device, AV_HWDEVICE_TYPE_VAAPI, nullptr, nullptr, 0);
    requireAv(deviceResult, "open a VA-API device");
    try {
      initialize(main, settings.bitrate);
      if (chroma == ChromaMode::Dual420) {
        initialize(auxiliary, settings.bitrate);
      }
    } catch (...) {
      av_buffer_unref(&device);
      throw;
    }
  }

  ~Impl() { av_buffer_unref(&device); }

  void initialize(Stream& stream, quint32 bitrate) {
    const AVCodec* encoder = avcodec_find_encoder_by_name("h264_vaapi");
    if (!encoder) {
      throw std::runtime_error("FFmpeg h264_vaapi encoder is unavailable");
    }
    stream.codec = avcodec_alloc_context3(encoder);
    if (!stream.codec) {
      throw std::runtime_error("FFmpeg could not allocate a VA-API codec context");
    }
    auto* context = stream.codec;
    context->width = static_cast<int>(settings.width);
    context->height = static_cast<int>(settings.height);
    context->time_base = AVRational{1, static_cast<int>(settings.framerate)};
    context->framerate = AVRational{static_cast<int>(settings.framerate), 1};
    context->bit_rate = bitrate;
    context->gop_size = static_cast<int>(settings.framerate * 2);
    context->max_b_frames = 0;
    context->thread_count = 1;
    context->flags |= AV_CODEC_FLAG_LOW_DELAY;
    context->color_range = AVCOL_RANGE_MPEG;
    context->colorspace = AVCOL_SPC_BT709;
    context->color_primaries = AVCOL_PRI_BT709;
    context->color_trc = AVCOL_TRC_BT709;
    context->pix_fmt = AV_PIX_FMT_VAAPI;
    context->hw_device_ctx = av_buffer_ref(device);
    if (!context->hw_device_ctx) {
      throw std::runtime_error("FFmpeg could not reference the VA-API device");
    }

    stream.frames = av_hwframe_ctx_alloc(device);
    if (!stream.frames) {
      throw std::runtime_error("FFmpeg could not allocate VA-API frame storage");
    }
    auto* frames = reinterpret_cast<AVHWFramesContext*>(stream.frames->data);
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = context->width;
    frames->height = context->height;
    frames->initial_pool_size = 4;
    requireAv(av_hwframe_ctx_init(stream.frames), "initialize VA-API frame storage");
    context->hw_frames_ctx = av_buffer_ref(stream.frames);
    if (!context->hw_frames_ctx) {
      throw std::runtime_error("FFmpeg could not reference VA-API frame storage");
    }
    AVDictionary* options = nullptr;
    av_dict_set(&options, "async_depth", "1", 0);
    const int openResult = avcodec_open2(context, encoder, &options);
    av_dict_free(&options);
    requireAv(openResult, "open the H.264 encoder");

    stream.softwareFrame = av_frame_alloc();
    stream.hardwareFrame = av_frame_alloc();
    stream.packet = av_packet_alloc();
    if (!stream.softwareFrame || !stream.hardwareFrame || !stream.packet) {
      throw std::runtime_error("FFmpeg could not allocate encoder frames");
    }
    stream.softwareFrame->format = AV_PIX_FMT_NV12;
    stream.softwareFrame->width = context->width;
    stream.softwareFrame->height = context->height;
    requireAv(av_frame_get_buffer(stream.softwareFrame, 32), "allocate NV12 input");
    stream.hardwareFrame->format = AV_PIX_FMT_VAAPI;
    stream.hardwareFrame->width = context->width;
    stream.hardwareFrame->height = context->height;
    stream.hardwareFrame->hw_frames_ctx = av_buffer_ref(stream.frames);
    if (!stream.hardwareFrame->hw_frames_ctx) {
      throw std::runtime_error("FFmpeg could not attach VA-API frame storage");
    }
  }

  QByteArray encodeOne(Stream& stream, const Nv12& input, bool forceKeyframe,
                      bool* keyframe) {
    auto* frame = stream.softwareFrame;
    requireAv(av_frame_make_writable(frame), "prepare NV12 input");
    for (int row = 0; row < frame->height; ++row) {
      std::memcpy(frame->data[0] + row * frame->linesize[0],
                  input.y.data() + static_cast<std::size_t>(row) * settings.width,
                  settings.width);
    }
    for (int row = 0; row < frame->height / 2; ++row) {
      std::memcpy(frame->data[1] + row * frame->linesize[1],
                  input.uv.data() + static_cast<std::size_t>(row) * settings.width,
                  settings.width);
    }
    frame->pts = static_cast<std::int64_t>(frameNumber);
    frame->pict_type = forceKeyframe ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    frame->color_range = AVCOL_RANGE_MPEG;
    frame->colorspace = AVCOL_SPC_BT709;
    frame->color_primaries = AVCOL_PRI_BT709;
    frame->color_trc = AVCOL_TRC_BT709;
    auto* hardware = stream.hardwareFrame;
    av_frame_unref(hardware);
    hardware->format = AV_PIX_FMT_VAAPI;
    hardware->width = frame->width;
    hardware->height = frame->height;
    hardware->hw_frames_ctx = av_buffer_ref(stream.frames);
    if (!hardware->hw_frames_ctx) {
      throw std::runtime_error("FFmpeg could not attach frame storage");
    }
    requireAv(av_hwframe_transfer_data(hardware, frame, 0), "upload an NV12 frame");
    hardware->pts = frame->pts;
    hardware->pict_type = frame->pict_type;
    requireAv(avcodec_send_frame(stream.codec, hardware), "submit a frame");

    QByteArray output;
    *keyframe = false;
    while (true) {
      const int result = avcodec_receive_packet(stream.codec, stream.packet);
      if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        break;
      }
      requireAv(result, "receive an encoded frame");
      if (stream.packet->size > 0) {
        output.append(reinterpret_cast<const char*>(stream.packet->data),
                      stream.packet->size);
      }
      *keyframe = *keyframe || (stream.packet->flags & AV_PKT_FLAG_KEY) != 0;
      av_packet_unref(stream.packet);
    }
    if (output.isEmpty()) {
      throw std::runtime_error("VA-API encoder returned no frame for the submitted input");
    }
    return output;
  }

  EncodedVideoFrame encode(std::span<const std::uint8_t> bgra,
                           std::size_t stride, bool forceKeyframe) {
    const auto full = bgraToYuv444(bgra, stride, settings.width, settings.height);
    auto streams = chroma == ChromaMode::Dual420
                       ? splitYuv444(full)
                       : std::pair<Nv12, Nv12>{yuv444ToNv12(full), Nv12{}};
    EncodedVideoFrame result;
    bool mainKeyframe = false;
    result.mainStream = encodeOne(main, streams.first, forceKeyframe, &mainKeyframe);
    if (chroma == ChromaMode::Dual420) {
      bool auxiliaryKeyframe = false;
      result.auxiliaryStream = encodeOne(auxiliary, streams.second, forceKeyframe,
                                         &auxiliaryKeyframe);
      result.keyframe = mainKeyframe && auxiliaryKeyframe;
    } else {
      result.keyframe = mainKeyframe;
    }
    ++frameNumber;
    return result;
  }
};

HardwareEncoder::HardwareEncoder(SoftwareEncoderSettings settings, ChromaMode chroma)
    : m_impl(std::make_unique<Impl>(settings, chroma)) {}

HardwareEncoder::~HardwareEncoder() = default;

EncodedVideoFrame HardwareEncoder::encode(std::span<const std::uint8_t> bgra,
                                          std::size_t stride,
                                          bool forceKeyframe) {
  return m_impl->encode(bgra, stride, forceKeyframe);
}

}  // namespace gliff
