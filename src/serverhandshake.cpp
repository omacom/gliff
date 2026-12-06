#include "serverhandshake.h"

#include "framedconnection.h"

#include <stdexcept>

namespace gliff {

ServerHandshake::ServerHandshake(FramedConnection* connection, QObject* parent)
    : QObject(parent), m_connection(connection) {
  if (!connection) {
    throw std::invalid_argument("ServerHandshake requires a FramedConnection");
  }
  qRegisterMetaType<ClientControl>();
  qRegisterMetaType<ClipboardMessage>();
  connect(connection, &FramedConnection::messageReceived, this,
          &ServerHandshake::receiveMessage);
  connect(connection, &FramedConnection::payloadChunk, this,
          &ServerHandshake::receivePayload);
  connect(connection, &FramedConnection::messageSkipped, this,
          &ServerHandshake::receiveSkipped);
  connect(connection, &FramedConnection::transportError, this,
          &ServerHandshake::receiveTransportError);
}

ServerHandshake::State ServerHandshake::state() const { return m_state; }

const std::optional<ClientHello>& ServerHandshake::clientHello() const {
  return m_clientHello;
}

bool ServerHandshake::acknowledge(const SessionInfo& session,
                                  const QList<OutputInfo>& outputs,
                                  const QStringList& features) {
  if (m_state != State::Preparing || !m_connection || !m_connection->isOpen()) {
    return false;
  }
  if (!m_connection->sendMessage(makeServerHelloAck(session, outputs, features))) {
    fail(QStringLiteral("could not send the Gliff session acknowledgement"),
         std::nullopt);
    return false;
  }
  m_state = State::Ready;
  return true;
}

void ServerHandshake::reportSetupFailure(const QString& message) {
  if (m_state != State::Preparing) return;
  fail(message, kErrorSetup);
}

void ServerHandshake::receiveMessage(ProtocolMessage message,
                                     quint32 payloadLength) {
  if (m_state == State::Failed) return;
  if (m_state == State::AwaitingHello) {
    if (payloadLength != 0) {
      fail(QStringLiteral("Gliff client hello must not carry a payload"),
           kErrorSetup);
      return;
    }
    try {
      const auto greeting = parseClientGreeting(message);
      if (!greeting) {
        fail(QStringLiteral("expected Gliff client hello"), kErrorSetup);
        return;
      }
      if (greeting->version != kProtocolVersion) {
        fail(versionMismatch(greeting->version, kProtocolVersion), kErrorVersion);
        return;
      }
      if (!greeting->currentVersionHello) {
        fail(QStringLiteral("malformed Gliff client hello"), kErrorSetup);
        return;
      }
      m_clientHello = *greeting->currentVersionHello;
      m_state = State::Preparing;
      emit helloReceived();
    } catch (const std::exception& error) {
      fail(QString::fromUtf8(error.what()), kErrorSetup);
    }
    return;
  }

  if (m_state == State::Preparing) {
    fail(QStringLiteral("received client data before session setup completed"),
         kErrorSetup);
    return;
  }
  if (message.variant == static_cast<quint64>(ClientMessageType::Hello)) {
    fail(QStringLiteral("unexpected second Gliff client hello"), kErrorSetup);
    return;
  }
  try {
    if (const auto control = parseClientControl(message)) {
      emit clientControlReceived(*control);
    } else if (const auto clipboard =
                   parseClipboardMessage(MessageDirection::Client, message)) {
      emit clipboardMessageReceived(*clipboard);
    } else {
      fail(QStringLiteral("unsupported Gliff client message"), kErrorSetup);
      return;
    }
  } catch (const std::exception& error) {
    fail(QString::fromUtf8(error.what()), kErrorSetup);
  }
}

void ServerHandshake::receivePayload(QByteArray bytes,
                                     quint32 payloadBytesRemaining) {
  if (m_state == State::Ready) {
    emit payloadChunkReceived(std::move(bytes), payloadBytesRemaining);
  }
}

void ServerHandshake::receiveSkipped(quint32 payloadLength) {
  if (m_state == State::Ready) {
    emit messageSkipped(payloadLength);
  } else {
    fail(QStringLiteral("received an unknown client message before session setup"),
         kErrorSetup);
  }
}

void ServerHandshake::receiveTransportError(const QString& message) {
  if (m_state != State::Failed) fail(message, std::nullopt);
}

void ServerHandshake::fail(const QString& message,
                           std::optional<quint16> errorCode) {
  if (m_state == State::Failed) return;
  m_state = State::Failed;
  if (errorCode && m_connection && m_connection->isOpen()) {
    const bool sent = m_connection->sendMessage(makeServerErrorMessage(
        *errorCode, message, kProtocolVersion));
    Q_UNUSED(sent);
  }
  emit failed(message);
}

}  // namespace gliff
