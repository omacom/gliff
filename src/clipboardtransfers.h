#pragma once

#include "message.h"

#include <QIODevice>
#include <QObject>
#include <QPointer>

#include <functional>
#include <optional>
#include <unordered_map>
#include <vector>

namespace gliff {

// Chunked clipboard protocol engine shared by the client and server. Local
// clipboard adapters announce offers, supply requested QIODevice sources, and
// provide writable sinks when a local application pastes remote data.
class ClipboardTransfers final : public QObject {
  Q_OBJECT

 public:
  using Sender = std::function<bool(const ProtocolMessage&, const QList<QByteArray>&)>;

  ClipboardTransfers(MessageDirection outboundDirection, Sender sender,
                     QObject* parent = nullptr);

  [[nodiscard]] bool offer(const ClipboardOfferInfo& offer);
  [[nodiscard]] std::optional<ClipboardOfferInfo> remoteOffer() const;
  [[nodiscard]] quint32 fetch(const ClipboardItem& item, QIODevice* sink);
  [[nodiscard]] bool serve(quint32 id, QIODevice* source);
  void receive(ClipboardMessage message, quint32 payloadLength);
  void receivePayload(QByteArray bytes, quint32 payloadBytesRemaining);
  void cancel(quint32 id);
  void abortAll();

 signals:
  void remoteOfferChanged(gliff::ClipboardOfferInfo offer);
  void requestReceived(gliff::ClipboardRequestInfo request);
  void transferFinished(quint32 id, bool success, QString error);

 private:
  struct Incoming {
    ClipboardRequestInfo request;
    QPointer<QIODevice> sink;
    quint64 limit = 0;
    quint64 received = 0;
  };
  struct Outgoing {
    ClipboardRequestInfo request;
    QPointer<QIODevice> source;
    quint64 limit = 0;
    quint64 sent = 0;
    quint64 acknowledged = 0;
    std::vector<quint64> outstandingEnds;
    bool doneSent = false;
  };

  [[nodiscard]] quint32 allocateId();
  [[nodiscard]] bool send(const ProtocolMessage& message,
                          const QList<QByteArray>& payloads = {});
  void processPayload();
  void pumpOutgoing(quint32 id);
  void finishIncoming(quint32 id, bool success, QString error = {});
  void finishOutgoing(quint32 id, bool success, QString error = {});
  void protocolFailure(quint32 id, QString error);

  MessageDirection m_outboundDirection;
  MessageDirection m_inboundDirection;
  Sender m_sender;
  std::optional<ClipboardOfferInfo> m_localOffer;
  std::optional<ClipboardOfferInfo> m_remoteOffer;
  quint32 m_nextId = 0;
  std::unordered_map<quint32, ClipboardRequestInfo> m_peerRequests;
  std::unordered_map<quint32, Incoming> m_incoming;
  std::unordered_map<quint32, Outgoing> m_outgoing;
  std::optional<ClipboardDataInfo> m_pendingData;
  QByteArray m_pendingPayload;
};

}  // namespace gliff
