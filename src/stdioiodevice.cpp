#include "stdioiodevice.h"

#include <QSocketDescriptor>

#include <algorithm>
#include <cerrno>
#include <cstring>
#include <fcntl.h>
#include <poll.h>
#include <stdexcept>
#include <unistd.h>

#include <QElapsedTimer>

namespace gliff {
namespace {

constexpr qsizetype kReadChunkBytes = 1024 * 1024;
constexpr qsizetype kMaxQueuedWriteBytes = 256 * 1024 * 1024;
// Compact the consumed prefix once this much has been written, so a
// synchronous bytesWritten handler can never grow the buffer unboundedly.
constexpr qsizetype kWriteCompactBytes = 1024 * 1024;

int nonBlockingFlags(int fd) {
  const int flags = fcntl(fd, F_GETFL);
  if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) {
    throw std::runtime_error("could not make Gliff stdio nonblocking");
  }
  return flags;
}

}  // namespace

StdioDevice::StdioDevice(QObject* parent)
    : QIODevice(parent),
      m_readNotifier(new QSocketNotifier(QSocketDescriptor(STDIN_FILENO),
                                         QSocketNotifier::Read, this)),
      m_writeNotifier(new QSocketNotifier(QSocketDescriptor(STDOUT_FILENO),
                                          QSocketNotifier::Write, this)) {
  try {
    m_inputFlags = nonBlockingFlags(STDIN_FILENO);
    m_outputFlags = nonBlockingFlags(STDOUT_FILENO);
  } catch (...) {
    restoreFileFlags();
    throw;
  }
  m_writeNotifier->setEnabled(false);
  connect(m_readNotifier, &QSocketNotifier::activated, this,
          [this](QSocketDescriptor, QSocketNotifier::Type) { readAvailable(); });
  connect(m_writeNotifier, &QSocketNotifier::activated, this,
          [this](QSocketDescriptor, QSocketNotifier::Type) { flushOutput(); });
  if (!open(QIODevice::ReadWrite | QIODevice::Unbuffered)) {
    restoreFileFlags();
    throw std::runtime_error("could not open Gliff stdio device");
  }
}

StdioDevice::~StdioDevice() { restoreFileFlags(); }

bool StdioDevice::isSequential() const { return true; }

qint64 StdioDevice::bytesAvailable() const {
  return static_cast<qint64>(m_readBuffer.size()) + QIODevice::bytesAvailable();
}

qint64 StdioDevice::bytesToWrite() const {
  return static_cast<qint64>(m_writeBuffer.size() - m_writeOffset) +
         QIODevice::bytesToWrite();
}

qint64 StdioDevice::inflightBytes() const {
  return m_inflightBytes.load(std::memory_order_relaxed);
}

bool StdioDevice::waitForDrained(int timeoutMs) {
  QElapsedTimer timer;
  timer.start();
  while (!m_failed && bytesToWrite() > 0) {
    flushOutput();
    if (bytesToWrite() == 0) {
      return true;
    }
    if (timer.hasExpired(timeoutMs)) {
      return false;
    }
    pollfd fd{STDOUT_FILENO, POLLOUT, 0};
    if (poll(&fd, 1, 10) < 0 && errno != EINTR) {
      break;
    }
  }
  return !m_failed && bytesToWrite() == 0;
}

qint64 StdioDevice::readData(char* data, qint64 maxSize) {
  if (m_readBuffer.isEmpty()) {
    return m_inputClosed ? -1 : 0;
  }
  const auto count = std::min(maxSize, static_cast<qint64>(m_readBuffer.size()));
  std::copy_n(m_readBuffer.constData(), count, data);
  m_readBuffer.remove(0, count);
  return count;
}

qint64 StdioDevice::writeData(const char* data, qint64 size) {
  const qint64 queued = bytesToWrite();
  if (m_failed || size < 0 || queued < 0 || queued > kMaxQueuedWriteBytes ||
      size > kMaxQueuedWriteBytes - queued) {
    m_failed = true;
    m_writeNotifier->setEnabled(false);
    setErrorString(QStringLiteral("Gliff stdio write queue exceeds 256 MiB"));
    emit failed(errorString());
    return -1;
  }
  m_writeBuffer.append(data, size);
  m_inflightBytes.fetch_add(size, std::memory_order_relaxed);
  m_writeNotifier->setEnabled(true);
  return size;
}

void StdioDevice::readAvailable() {
  if (m_inputClosed || m_failed) {
    return;
  }
  QByteArray chunk(kReadChunkBytes, Qt::Uninitialized);
  const auto count = ::read(STDIN_FILENO, chunk.data(), static_cast<size_t>(chunk.size()));
  if (count > 0) {
    chunk.resize(count);
    m_readBuffer.append(chunk);
    emit readyRead();
    return;
  }
  if (count == 0) {
    m_inputClosed = true;
    m_readNotifier->setEnabled(false);
    emit inputClosed();
    emit readChannelFinished();
    emit readyRead();
    return;
  }
  if (errno == EAGAIN || errno == EWOULDBLOCK) {
    return;
  }
  if (errno == EINTR) {
    QMetaObject::invokeMethod(this, &StdioDevice::readAvailable,
                              Qt::QueuedConnection);
    return;
  }
  m_failed = true;
  m_readNotifier->setEnabled(false);
  setErrorString(QStringLiteral("could not read Gliff stdio: %1")
                     .arg(QString::fromLocal8Bit(strerror(errno))));
  emit failed(errorString());
}

void StdioDevice::flushOutput() {
  while (!m_failed && m_writeOffset < m_writeBuffer.size()) {
    const auto* data = m_writeBuffer.constData() + m_writeOffset;
    const auto remaining = static_cast<size_t>(m_writeBuffer.size() - m_writeOffset);
    const auto count = ::write(STDOUT_FILENO, data, remaining);
    if (count > 0) {
      m_writeOffset += count;
      m_inflightBytes.fetch_sub(count, std::memory_order_relaxed);
      if (m_writeOffset >= kWriteCompactBytes) {
        m_writeBuffer.remove(0, static_cast<int>(m_writeOffset));
        m_writeOffset = 0;
      }
      emit bytesWritten(count);
      continue;
    }
    if (count < 0 && errno == EINTR) {
      continue;
    }
    if (count < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
      m_writeNotifier->setEnabled(true);
      return;
    }
    if (count == 0) {
      m_failed = true;
      m_writeNotifier->setEnabled(false);
      setErrorString(QStringLiteral("Gliff stdio write returned zero bytes"));
      emit failed(errorString());
      return;
    }
    m_failed = true;
    m_writeNotifier->setEnabled(false);
    setErrorString(QStringLiteral("could not write Gliff stdio: %1")
                       .arg(QString::fromLocal8Bit(strerror(errno))));
    emit failed(errorString());
    return;
  }
  if (m_writeOffset == m_writeBuffer.size()) {
    m_writeBuffer.clear();
    m_writeOffset = 0;
    m_writeNotifier->setEnabled(false);
  }
}

void StdioDevice::restoreFileFlags() noexcept {
  if (m_inputFlags >= 0) {
    fcntl(STDIN_FILENO, F_SETFL, m_inputFlags);
    m_inputFlags = -1;
  }
  if (m_outputFlags >= 0) {
    fcntl(STDOUT_FILENO, F_SETFL, m_outputFlags);
    m_outputFlags = -1;
  }
}

}  // namespace gliff
