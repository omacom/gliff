#pragma once

#include <QByteArray>
#include <QIODevice>
#include <QSocketNotifier>

#include <atomic>

namespace gliff {

// Nonblocking duplex QIODevice for a remote Gliff process speaking over SSH
// stdin/stdout. Diagnostics must go to stderr, never stdout.
class StdioDevice final : public QIODevice {
  Q_OBJECT

 public:
  explicit StdioDevice(QObject* parent = nullptr);
  ~StdioDevice() override;

  [[nodiscard]] bool isSequential() const override;
  [[nodiscard]] qint64 bytesAvailable() const override;
  [[nodiscard]] qint64 bytesToWrite() const override;
  // Thread-safe count of queued bytes not yet written to stdout.
  [[nodiscard]] qint64 inflightBytes() const;
  // Synchronously write out the queued bytes (used before exiting so error
  // messages reach the client). Returns false on failure or timeout.
  bool waitForDrained(int timeoutMs);

 signals:
  void inputClosed();
  void failed(QString message);

 protected:
  qint64 readData(char* data, qint64 maxSize) override;
  qint64 writeData(const char* data, qint64 size) override;

 private slots:
  void readAvailable();
  void flushOutput();

 private:
  void restoreFileFlags() noexcept;

  QSocketNotifier* m_readNotifier = nullptr;
  QSocketNotifier* m_writeNotifier = nullptr;
  QByteArray m_readBuffer;
  QByteArray m_writeBuffer;
  qsizetype m_writeOffset = 0;
  int m_inputFlags = -1;
  int m_outputFlags = -1;
  bool m_inputClosed = false;
  bool m_failed = false;
  std::atomic<qint64> m_inflightBytes{0};
};

}  // namespace gliff
