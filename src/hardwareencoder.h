#pragma once

#include "softwareencoder.h"

namespace gliff {

// VA-API H.264 encoder. Throws during construction when the device or codec
// is unavailable so callers can select SoftwareEncoder instead.
class HardwareEncoder final {
 public:
  HardwareEncoder(SoftwareEncoderSettings settings, ChromaMode chroma);
  ~HardwareEncoder();

  HardwareEncoder(const HardwareEncoder&) = delete;
  HardwareEncoder& operator=(const HardwareEncoder&) = delete;

  [[nodiscard]] EncodedVideoFrame encode(std::span<const std::uint8_t> bgra,
                                         std::size_t stride,
                                         bool forceKeyframe = false);

 private:
  struct Impl;
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff
