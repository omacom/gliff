#pragma once

#include "message.h"

#include <QObject>
#include <QPointer>

#include <optional>

namespace gliff {

class FramedConnection;

// Validates the first client message and gates the session until setup is
// acknowledged. Capture and codec setup stay in the session that owns them.
class ServerHandshake final : public QObject {
  Q_OBJECT

 public:
  enum class State { AwaitingHello, Preparing, Ready, Failed };

  explicit ServerHandshake(FramedConnection* connection,
                           QObject* parent = nullptr);

  [[nodiscard]] State state() const;
  [[nodiscard]] const std::optional<ClientHello>& clientHello() const;

  [[nodiscard]] bool acknowledge(const SessionInfo& session,
                                 const QList<OutputInfo>& outputs,
                                 const QStringList& features = {});
  void reportSetupFailure(const QString& message);

 signals:
  void helloReceived();
  void clientControlReceived(gliff::ClientControl control);
  void clipboardMessageReceived(gliff::ClipboardMessage message);
  void payloadChunkReceived(QByteArray bytes, quint32 payloadBytesRemaining);
  void messageSkipped(quint32 payloadLength);
  void failed(QString message);

 private slots:
  void receiveMessage(gliff::ProtocolMessage message, quint32 payloadLength);
  void receivePayload(QByteArray bytes, quint32 payloadBytesRemaining);
  void receiveSkipped(quint32 payloadLength);
  void receiveTransportError(const QString& message);

 private:
  void fail(const QString& message, std::optional<quint16> errorCode);

  QPointer<FramedConnection> m_connection;
  State m_state = State::AwaitingHello;
  std::optional<ClientHello> m_clientHello;
};

}  // namespace gliff
