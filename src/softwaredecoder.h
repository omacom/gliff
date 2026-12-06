#pragma once

#include "message.h"

#include <QByteArray>
#include <QByteArrayView>
#include <QtGlobal>

#include <memory>
#include <optional>

namespace gliff {

struct DecodedVideoFrame {
  quint32 width = 0;
  quint32 height = 0;
  QByteArray bgra;
};

// CPU H.264 decoder for the Gliff client. Dual420 streams are recombined to
// full-resolution 4:4:4 before conversion to BGRA for the UI.
class SoftwareDecoder final {
 public:
  SoftwareDecoder(quint32 width, quint32 height, ChromaMode chroma);
  ~SoftwareDecoder();

  SoftwareDecoder(const SoftwareDecoder&) = delete;
  SoftwareDecoder& operator=(const SoftwareDecoder&) = delete;

  [[nodiscard]] std::optional<DecodedVideoFrame> decode(
      QByteArrayView mainStream, QByteArrayView auxiliaryStream = {});

 private:
  struct Impl;
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff

Q_DECLARE_METATYPE(gliff::DecodedVideoFrame)
