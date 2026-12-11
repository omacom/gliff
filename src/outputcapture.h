#pragma once

#include <QByteArray>
#include <QString>
#include <QtGlobal>

#include <memory>

namespace gliff {

struct CapturedOutputFrame {
  quint32 width = 0;
  quint32 height = 0;
  quint32 stride = 0;
  quint32 transform = 0;
  quint64 presentationTimeNs = 0;
  QByteArray pixels;
};

// Reuses an ext-image-copy-capture session and wl_shm buffer for one output.
// Call captureNext() from a worker thread; the first frame times out after
// five seconds, while later requests wait until damage or a display error.
class OutputCapture final {
 public:
  OutputCapture(const QString& outputName, const QString& waylandDisplay);
  ~OutputCapture();

  OutputCapture(const OutputCapture&) = delete;
  OutputCapture& operator=(const OutputCapture&) = delete;

  [[nodiscard]] CapturedOutputFrame captureNext();
  void requestStop() noexcept;

 private:
  struct Impl;
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff
