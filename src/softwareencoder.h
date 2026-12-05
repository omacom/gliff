#pragma once

#include "message.h"

#include <QByteArray>
#include <QMetaType>
#include <QtGlobal>

#include <cstddef>
#include <cstdint>
#include <memory>
#include <span>

namespace gliff {

struct SoftwareEncoderSettings {
  quint32 width = 0;
  quint32 height = 0;
  quint32 bitrate = 0;
  quint32 framerate = 0;
};

struct EncodedVideoFrame {
  QByteArray mainStream;
  QByteArray auxiliaryStream;
  bool keyframe = false;
};

// CPU H.264 encoder used when the VA-API path is unavailable. Input pixels
// use the little-endian BGRA layout returned by wl_shm XRGB/ARGB captures.
class SoftwareEncoder final {
 public:
  static constexpr quint32 kMaxWidth = 3840;
  static constexpr quint32 kMaxHeight = 2160;

  SoftwareEncoder(SoftwareEncoderSettings settings, ChromaMode chroma);
  ~SoftwareEncoder();

  SoftwareEncoder(const SoftwareEncoder&) = delete;
  SoftwareEncoder& operator=(const SoftwareEncoder&) = delete;

  [[nodiscard]] EncodedVideoFrame encode(std::span<const std::uint8_t> bgra,
                                         std::size_t stride,
                                         bool forceKeyframe = false);

 private:
  struct Impl;
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff

Q_DECLARE_METATYPE(gliff::EncodedVideoFrame)
