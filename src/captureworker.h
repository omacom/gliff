#pragma once

#include "softwareencoder.h"

#include <QObject>

#include <atomic>
#include <mutex>

namespace gliff {

class OutputCapture;

// Captures and encodes on its owning worker thread. Backpressure comes from
// the transport: the consumer drops encoded frames while the write queue is
// saturated and calls requestKeyframe once the link recovers.
class CaptureWorker final : public QObject {
  Q_OBJECT

 public:
  CaptureWorker(QString outputName, SoftwareEncoderSettings settings,
                ChromaMode chroma);

  // Safe from another thread; wakes an idle Wayland capture immediately.
  void requestStop() noexcept;

  // Safe from another thread; forces the next encoded frame to be a keyframe,
  // whether to satisfy a client request or to resync after dropped frames.
  void requestKeyframe() noexcept;

 public slots:
  void run();

 signals:
  void frameEncoded(quint64 frameId, quint64 presentationTimeUs,
                    gliff::EncodedVideoFrame frame);
  void failed(QString message);
  void finished();

 private:
  QString m_outputName;
  SoftwareEncoderSettings m_settings;
  ChromaMode m_chroma;
  std::atomic_bool m_stopRequested = false;
  std::atomic_bool m_keyframeRequested = false;
  std::mutex m_captureMutex;
  OutputCapture* m_capture = nullptr;
};

}  // namespace gliff
