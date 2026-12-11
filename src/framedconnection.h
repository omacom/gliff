#pragma once

#include "frame.h"
#include "message.h"

#include <QIODevice>
#include <QObject>
#include <QPointer>

#include <array>
#include <deque>
#include <optional>
#include <vector>

namespace gliff {

// Event-driven length-prefixed transport for SSH pipes and TCP sockets.
// Video/clipboard bytes remain separate from the CBOR body and arrive as
// bounded chunks, so consumers do not need to buffer an entire keyframe.
class FramedConnection final : public QObject {
  Q_OBJECT

 public:
  explicit FramedConnection(QIODevice* device, MessageDirection inboundDirection,
                            MessageDirection outboundDirection, QObject* parent = nullptr);

  [[nodiscard]] bool sendMessage(const ProtocolMessage& message,
                                 const QList<QByteArray>& payloads = {});
  [[nodiscard]] bool isOpen() const;

 signals:
  void messageReceived(gliff::ProtocolMessage message, quint32 payloadLength);
  void payloadChunk(QByteArray bytes, quint32 payloadBytesRemaining);
  void messageSkipped(quint32 payloadLength);
  void transportError(QString message);

 private slots:
  void readAvailable();
  void pumpWrites();
  void handleBytesWritten(qint64 count);

 private:
  struct WriteFrame {
    std::vector<QByteArray> parts;
    std::size_t partIndex = 0;
    qsizetype partOffset = 0;
  };

  void resetIncomingFrame();
  void fail(const QString& message);

  QPointer<QIODevice> m_device;
  MessageDirection m_inboundDirection;
  MessageDirection m_outboundDirection;
  std::array<std::uint8_t, kFrameHeaderLength> m_headerBytes{};
  std::size_t m_headerRead = 0;
  std::optional<FrameHeader> m_incomingHeader;
  QByteArray m_incomingBody;
  std::uint32_t m_bodyRead = 0;
  std::uint32_t m_payloadRemaining = 0;
  bool m_incomingDecoded = false;
  bool m_incomingKnown = false;
  bool m_reading = false;
  bool m_failed = false;
  std::deque<WriteFrame> m_writes;
};

}  // namespace gliff
