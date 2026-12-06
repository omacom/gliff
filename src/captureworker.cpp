#include "captureworker.h"

#include "hardwareencoder.h"
#include "outputcapture.h"

#include <QMetaType>
#include <QDebug>

#include <cstdint>
#include <exception>
#include <memory>
#include <span>
#include <stdexcept>
#include <utility>

namespace gliff {

CaptureWorker::CaptureWorker(QString outputName,
                             SoftwareEncoderSettings settings,
                             ChromaMode chroma)
    : m_outputName(std::move(outputName)),
      m_settings(settings),
      m_chroma(chroma) {
  qRegisterMetaType<EncodedVideoFrame>();
  if (m_outputName.isEmpty()) {
    throw std::invalid_argument("capture worker requires an output name");
  }
}

void CaptureWorker::requestStop() noexcept {
  m_stopRequested.store(true, std::memory_order_release);
  std::lock_guard lock(m_captureMutex);
  if (m_capture) {
    m_capture->requestStop();
  }
}

void CaptureWorker::requestKeyframe() noexcept {
  m_keyframeRequested.store(true, std::memory_order_release);
}

void CaptureWorker::run() {
  quint64 frameId = 0;
  std::unique_ptr<OutputCapture> capture;
  try {
    std::unique_ptr<HardwareEncoder> hardwareEncoder;
    std::unique_ptr<SoftwareEncoder> softwareEncoder;
    try {
      hardwareEncoder = std::make_unique<HardwareEncoder>(m_settings, m_chroma);
      qInfo("Gliff capture is using VA-API H.264 encoding");
    } catch (const std::exception& error) {
      qWarning("Gliff VA-API encoder unavailable (%s); using OpenH264 software encoding",
               error.what());
      softwareEncoder = std::make_unique<SoftwareEncoder>(m_settings, m_chroma);
    }
    capture = std::make_unique<OutputCapture>(m_outputName);
    {
      std::lock_guard lock(m_captureMutex);
      m_capture = capture.get();
      if (m_stopRequested.load(std::memory_order_acquire)) {
        m_capture->requestStop();
      }
    }

    while (!m_stopRequested.load(std::memory_order_acquire)) {
      const auto image = capture->captureNext();
      if (m_stopRequested.load(std::memory_order_acquire)) {
        break;
      }
      if (image.transform != 0) {
        throw std::runtime_error("rotated output capture is not supported by the CPU pipeline");
      }
      if (image.width != m_settings.width || image.height != m_settings.height) {
        throw std::runtime_error("captured output size differs from the encoder configuration");
      }
      const auto* pixels = reinterpret_cast<const std::uint8_t*>(image.pixels.constData());
      const std::span<const std::uint8_t> bgra(
          pixels, static_cast<std::size_t>(image.pixels.size()));
      const bool forceKeyframe =
          m_keyframeRequested.exchange(false, std::memory_order_acq_rel);
      EncodedVideoFrame encoded;
      if (hardwareEncoder) {
        try {
          encoded = hardwareEncoder->encode(bgra, image.stride, forceKeyframe);
        } catch (const std::exception& error) {
          qWarning("Gliff VA-API encoding failed (%s); switching to OpenH264",
                   error.what());
          hardwareEncoder.reset();
          softwareEncoder = std::make_unique<SoftwareEncoder>(m_settings, m_chroma);
          encoded = softwareEncoder->encode(bgra, image.stride, true);
        }
      } else {
        encoded = softwareEncoder->encode(bgra, image.stride, forceKeyframe);
      }
      if (encoded.mainStream.isEmpty()) {
        continue;
      }
      emit frameEncoded(frameId, image.presentationTimeNs / 1000,
                        std::move(encoded));
      ++frameId;
    }
  } catch (const std::exception& error) {
    if (!m_stopRequested.load(std::memory_order_acquire)) {
      emit failed(QString::fromUtf8(error.what()));
    }
  } catch (...) {
    if (!m_stopRequested.load(std::memory_order_acquire)) {
      emit failed(QStringLiteral("unknown Gliff capture or encoder failure"));
    }
  }
  {
    std::lock_guard lock(m_captureMutex);
    m_capture = nullptr;
  }
  emit finished();
}

}  // namespace gliff
