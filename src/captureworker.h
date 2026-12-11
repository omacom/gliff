#pragma once

#include "softwareencoder.h"

#include <QObject>

#include <atomic>
#include <functional>
#include <mutex>

namespace gliff {

class OutputCapture;

// Captures and encodes on its owning worker thread. Connect frameEncoded to
// the session with a blocking queued connection to provide backpressure.
class CaptureWorker final : public QObject {
  Q_OBJECT

 public:
  CaptureWorker(QString outputName, QString waylandDisplay,
                SoftwareEncoderSettings settings, ChromaMode chroma);

  // Safe from another thread; wakes an idle Wayland capture immediately.
  void requestStop() noexcept;
  void requestKeyframe() noexcept;
  // Called on the worker thread before each encode; returning false means the
  // output pipe is backed up and the frame should be dropped.
  void setOutputSpaceProbe(std::function<bool()> probe);

 public slots:
  void run();

 signals:
  void frameEncoded(quint64 frameId, quint64 presentationTimeUs,
                    gliff::EncodedVideoFrame frame);
  void failed(QString message);
  void finished();

 private:
  QString m_outputName;
  QString m_waylandDisplay;
  SoftwareEncoderSettings m_settings;
  ChromaMode m_chroma;
  std::atomic_bool m_stopRequested = false;
  std::atomic_bool m_keyframeRequested = false;
  std::function<bool()> m_outputSpaceProbe;
  std::mutex m_captureMutex;
  OutputCapture* m_capture = nullptr;
};

}  // namespace gliff
