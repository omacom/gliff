#include "framedconnection.h"

#include <algorithm>
#include <stdexcept>
#include <QMetaObject>
#include <QTimer>

namespace gliff {
namespace {

constexpr qint64 kWriteHighWatermark = 2 * 1024 * 1024;
constexpr qint64 kWriteChunkSize = 256 * 1024;
constexpr qint64 kReadChunkSize = 1024 * 1024;
constexpr qint64 kReadBudget = 8 * 1024 * 1024;
constexpr quint64 kMaxQueuedBytes = 256ULL * 1024ULL * 1024ULL;

}  // namespace

FramedConnection::FramedConnection(QIODevice* device, MessageDirection inboundDirection,
                                   MessageDirection outboundDirection, QObject* parent)
    : QObject(parent),
      m_device(device),
      m_inboundDirection(inboundDirection),
      m_outboundDirection(outboundDirection) {
  if (!device) {
    throw std::invalid_argument("FramedConnection requires a QIODevice");
  }
  qRegisterMetaType<ProtocolMessage>();
  connect(device, &QIODevice::readyRead, this, &FramedConnection::readAvailable);
  connect(device, &QIODevice::bytesWritten, this, &FramedConnection::handleBytesWritten);
  connect(device, &QObject::destroyed, this, [this] {
    m_device = nullptr;
    m_failed = true;
    m_writes.clear();
  });
  if (device->isReadable()) {
    QMetaObject::invokeMethod(this, &FramedConnection::readAvailable,
                              Qt::QueuedConnection);
  }
}

bool FramedConnection::isOpen() const {
  return m_device && m_device->isOpen() && !m_failed;
}

bool FramedConnection::sendMessage(const ProtocolMessage& message,
                                   const QList<QByteArray>& payloads) {
  if (!isOpen() || !m_device->isWritable()) {
    return false;
  }

  std::vector<std::size_t> lengths;
  lengths.reserve(static_cast<std::size_t>(payloads.size()));
  quint64 payloadTotal = 0;
  for (const auto& payload : payloads) {
    lengths.push_back(static_cast<std::size_t>(payload.size()));
    payloadTotal += static_cast<quint64>(payload.size());
  }
  validatePayloadLengths(lengths);
  validateProtocolPayload(message, m_outboundDirection, static_cast<quint32>(payloadTotal));
  const QByteArray body = encodeProtocolMessage(message, m_outboundDirection);
  if (payloadTotal > kMaxFramePayload) {
    throw std::length_error("aggregate payload exceeds the protocol limit");
  }

  const auto wireSize = static_cast<quint64>(kFrameHeaderLength) +
                        static_cast<quint64>(body.size()) + payloadTotal;
  quint64 queuedBytes = wireSize;
  for (const auto& frame : m_writes) {
    for (std::size_t index = frame.partIndex; index < frame.parts.size(); ++index) {
      const auto offset = index == frame.partIndex ? frame.partOffset : 0;
      queuedBytes += static_cast<quint64>(frame.parts[index].size() - offset);
    }
  }
  if (queuedBytes > kMaxQueuedBytes) {
    emit transportError(QStringLiteral("outbound queue exceeds 256 MiB"));
    return false;
  }

  const auto header = encodeFrameHeader(
      {static_cast<std::uint32_t>(body.size()), static_cast<std::uint32_t>(payloadTotal)});
  WriteFrame frame;
  frame.parts.emplace_back(reinterpret_cast<const char*>(header.data()),
                           static_cast<qsizetype>(header.size()));
  frame.parts.push_back(body);
  for (const auto& payload : payloads) {
    frame.parts.push_back(payload);
  }
  m_writes.push_back(std::move(frame));
  pumpWrites();
  return !m_failed;
}

void FramedConnection::readAvailable() {
  if (m_reading || !isOpen() || !m_device->isReadable()) {
    return;
  }
  m_reading = true;
  qint64 readBudget = kReadBudget;

  while (m_device && m_device->bytesAvailable() > 0 && readBudget > 0) {
    if (!m_incomingHeader) {
      const auto remaining = static_cast<qint64>(kFrameHeaderLength - m_headerRead);
      const QByteArray bytes = m_device->read(remaining);
      if (bytes.isEmpty()) {
        break;
      }
      readBudget -= bytes.size();
      std::copy_n(reinterpret_cast<const std::uint8_t*>(bytes.constData()),
                  static_cast<std::size_t>(bytes.size()), m_headerBytes.begin() +
                      static_cast<std::ptrdiff_t>(m_headerRead));
      m_headerRead += static_cast<std::size_t>(bytes.size());
      if (m_headerRead < kFrameHeaderLength) {
        continue;
      }
      try {
        m_incomingHeader = decodeFrameHeader(m_headerBytes);
      } catch (const std::exception& error) {
        fail(QString::fromUtf8(error.what()));
        break;
      }
      m_payloadRemaining = m_incomingHeader->payloadLength;
      m_incomingBody.clear();
      m_incomingBody.reserve(static_cast<qsizetype>(m_incomingHeader->bodyLength));
      m_bodyRead = 0;
      m_incomingDecoded = false;
      m_incomingKnown = false;
    }

    if (!m_incomingDecoded) {
      const auto bodyLength = m_incomingHeader->bodyLength;
      const auto left = bodyLength - m_bodyRead;
      if (left > 0) {
        const auto count = std::min<qint64>(left, m_device->bytesAvailable());
        const QByteArray bytes = m_device->read(count);
        if (bytes.isEmpty()) {
          break;
        }
        readBudget -= bytes.size();
        m_incomingBody.append(bytes);
        m_bodyRead += static_cast<std::uint32_t>(bytes.size());
        if (m_bodyRead < bodyLength) {
          continue;
        }
      }
      try {
        const auto message = decodeProtocolMessage(m_incomingBody, m_inboundDirection);
        m_incomingKnown = message.has_value();
        m_incomingDecoded = true;
        if (message) {
          validateProtocolPayload(*message, m_inboundDirection,
                                  m_incomingHeader->payloadLength);
          emit messageReceived(*message, m_payloadRemaining);
        } else {
          emit messageSkipped(m_payloadRemaining);
        }
      } catch (const std::exception& error) {
        fail(QString::fromUtf8(error.what()));
        break;
      }
      if (m_payloadRemaining == 0) {
        resetIncomingFrame();
        continue;
      }
    }

    if (m_payloadRemaining > 0) {
      const auto count = std::min<qint64>(
          {static_cast<qint64>(m_payloadRemaining), m_device->bytesAvailable(), kReadChunkSize});
      if (count <= 0) {
        break;
      }
      const QByteArray bytes = m_device->read(count);
      if (bytes.isEmpty()) {
        break;
      }
      readBudget -= bytes.size();
      m_payloadRemaining -= static_cast<std::uint32_t>(bytes.size());
      if (m_incomingKnown) {
        emit payloadChunk(bytes, m_payloadRemaining);
      }
      if (m_payloadRemaining == 0) {
        resetIncomingFrame();
      }
    }
  }

  m_reading = false;
  if (m_device && m_device->bytesAvailable() > 0 && readBudget <= 0) {
    QTimer::singleShot(0, this, &FramedConnection::readAvailable);
  }
}

void FramedConnection::pumpWrites() {
  if (!isOpen() || !m_device->isWritable()) {
    return;
  }
  while (!m_writes.empty() && m_device->bytesToWrite() < kWriteHighWatermark) {
    auto& frame = m_writes.front();
    while (frame.partIndex < frame.parts.size() &&
           frame.partOffset >= frame.parts[frame.partIndex].size()) {
      ++frame.partIndex;
      frame.partOffset = 0;
    }
    if (frame.partIndex >= frame.parts.size()) {
      m_writes.pop_front();
      continue;
    }

    const auto& part = frame.parts[frame.partIndex];
    const auto available = kWriteHighWatermark - m_device->bytesToWrite();
    const auto count = std::min<qint64>(
        {static_cast<qint64>(part.size() - frame.partOffset), available, kWriteChunkSize});
    if (count <= 0) {
      break;
    }
    const qint64 written = m_device->write(part.constData() + frame.partOffset, count);
    if (written < 0) {
      fail(QStringLiteral("device rejected an outbound frame"));
      return;
    }
    if (written == 0) {
      break;
    }
    frame.partOffset += written;
    if (written < count) {
      break;
    }
  }
}

void FramedConnection::handleBytesWritten(qint64) { pumpWrites(); }

void FramedConnection::resetIncomingFrame() {
  m_headerBytes.fill(0);
  m_headerRead = 0;
  m_incomingHeader.reset();
  m_incomingBody.clear();
  m_bodyRead = 0;
  m_payloadRemaining = 0;
  m_incomingDecoded = false;
  m_incomingKnown = false;
}

void FramedConnection::fail(const QString& message) {
  if (m_failed) {
    return;
  }
  m_failed = true;
  m_writes.clear();
  if (m_device) {
    m_device->close();
  }
  emit transportError(message);
}

}  // namespace gliff
