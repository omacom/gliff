#include "serversession.h"

#include "clientinput.h"
#include "framedconnection.h"
#include "hypripc.h"
#include "serverhandshake.h"
#include "softwareencoder.h"

#include <QDateTime>

#include <algorithm>
#include <cmath>
#include <stdexcept>
#include <utility>

namespace gliff {

ServerSession::ServerSession(ServerHandshake* handshake,
                             FramedConnection* connection,
                             ClientInput& input, const ClientCaps& clientCaps,
                             bool headlessOutput, QObject* parent)
    : QObject(parent),
      m_connection(connection),
      m_input(input),
      m_maxWidth(clientCaps.maxWidth),
      m_maxHeight(clientCaps.maxHeight),
      m_headlessOutput(headlessOutput) {
  if (!handshake || !connection) {
    throw std::invalid_argument(
        "ServerSession requires a handshake and connection");
  }
  m_clipboardTransfers = std::make_unique<ClipboardTransfers>(
      MessageDirection::Server,
      [this](const ProtocolMessage& message, const QList<QByteArray>& payloads) {
        return sendClipboardMessage(message, payloads);
      }, this);
  connect(m_clipboardTransfers.get(), &ClipboardTransfers::remoteOfferChanged,
          this, &ServerSession::clipboardOfferChanged);
  connect(m_clipboardTransfers.get(), &ClipboardTransfers::requestReceived,
          this, &ServerSession::clipboardRequestReceived);
  connect(m_clipboardTransfers.get(), &ClipboardTransfers::transferFinished,
          this, &ServerSession::clipboardTransferFinished);
  connect(handshake, &ServerHandshake::clientControlReceived, this,
          &ServerSession::handleControl);
  connect(handshake, &ServerHandshake::clipboardMessageReceived, this,
          &ServerSession::handleClipboard);
  connect(handshake, &ServerHandshake::payloadChunkReceived, this,
          &ServerSession::handlePayload);
  connect(handshake, &ServerHandshake::messageSkipped, this,
          &ServerSession::handleSkipped);
  connect(handshake, &ServerHandshake::failed, this, [this](const QString& message) {
    if (m_finished) return;
    m_finished = true;
    releaseInput();
    emit failed(message);
  });
}

ServerSession::~ServerSession() { releaseInput(); }

bool ServerSession::sendClipboardMessage(
    const ProtocolMessage& message, const QList<QByteArray>& payloads) {
  return !m_finished && m_connection &&
         m_connection->sendMessage(message, payloads);
}

bool ServerSession::offerClipboard(const ClipboardOfferInfo& offer) {
  return m_clipboardTransfers && m_clipboardTransfers->offer(offer);
}

quint32 ServerSession::fetchClipboard(const ClipboardItem& item, QIODevice* sink) {
  return m_clipboardTransfers ? m_clipboardTransfers->fetch(item, sink) : 0;
}

bool ServerSession::serveClipboard(quint32 id, QIODevice* source) {
  return m_clipboardTransfers && m_clipboardTransfers->serve(id, source);
}

void ServerSession::cancelClipboard(quint32 id) {
  if (m_clipboardTransfers) m_clipboardTransfers->cancel(id);
}

bool ServerSession::sendVideoFrame(quint64 frameId, quint64 presentationTimeUs,
                                   const EncodedVideoFrame& frame,
                                   const QList<Rect>& damage) {
  if (m_finished || !m_connection || frame.mainStream.isEmpty()) {
    return false;
  }
  if (frame.mainStream.size() > static_cast<qsizetype>(kMaxPayload) ||
      frame.auxiliaryStream.size() > static_cast<qsizetype>(kMaxPayload)) {
    m_finished = true;
    releaseInput();
    emit failed(QStringLiteral("encoded Gliff frame exceeds the payload limit"));
    return false;
  }

  VideoFrameInfo info;
  info.frameId = frameId;
  info.ptsUs = presentationTimeUs;
  info.keyframe = frame.keyframe;
  info.damage = damage;
  info.dataLength = static_cast<quint32>(frame.mainStream.size());
  info.auxiliaryLength = static_cast<quint32>(frame.auxiliaryStream.size());
  QList<QByteArray> payloads{frame.mainStream};
  if (!frame.auxiliaryStream.isEmpty()) {
    payloads.push_back(frame.auxiliaryStream);
  }
  if (m_connection->sendMessage(makeServerVideoFrameMessage(info), payloads)) {
    return true;
  }
  m_finished = true;
  releaseInput();
  emit failed(QStringLiteral("could not send encoded Gliff video frame"));
  return false;
}

void ServerSession::handleControl(ClientControl control) {
  if (m_finished) return;
  try {
    if (m_input.handle(control)) return;
  } catch (const std::exception& error) {
    m_finished = true;
    releaseInput();
    emit failed(QString::fromUtf8(error.what()));
    return;
  }

  if (const auto* resize = std::get_if<ResizeInput>(&control)) {
    const quint32 width = std::min(resize->width, m_maxWidth) & ~quint32{1};
    const quint32 height = std::min(resize->height, m_maxHeight) & ~quint32{1};
    const double scale = std::isfinite(resize->scale)
                             ? std::clamp(resize->scale, 0.5, 4.0)
                             : 1.0;
    if (width >= 320 && height >= 240) {
      const auto target = m_headlessOutput
                              ? headlessTarget(width, height, static_cast<float>(scale))
                              : std::pair{width, height};
      emit resizeRequested(target.first, target.second, scale);
    }
  } else if (const auto* ack = std::get_if<FrameAckInput>(&control)) {
    emit frameAcknowledged(ack->frameId, ack->decodedAtMs);
  } else if (std::holds_alternative<RequestKeyframeInput>(control)) {
    emit keyframeRequested();
  } else if (const auto* ping = std::get_if<ClientPingInput>(&control)) {
    const auto now = static_cast<quint64>(QDateTime::currentMSecsSinceEpoch());
    if (!m_connection ||
        !m_connection->sendMessage(makeServerPongMessage(ping->timestamp, now))) {
      m_finished = true;
      releaseInput();
      emit failed(QStringLiteral("could not reply to the Gliff client ping"));
    }
  } else if (const auto* pong = std::get_if<ClientPongInput>(&control)) {
    const auto now = static_cast<quint64>(QDateTime::currentMSecsSinceEpoch());
    if (now >= pong->timestamp) emit roundTripMeasured(now - pong->timestamp);
  } else if (std::holds_alternative<ByeInput>(control)) {
    m_finished = true;
    releaseInput();
    emit finished();
  } else {
    m_finished = true;
    releaseInput();
    emit failed(QStringLiteral("unhandled Gliff client control message"));
  }
}

void ServerSession::handleClipboard(ClipboardMessage message) {
  if (m_finished) return;
  const quint32 payloadLength = std::holds_alternative<ClipboardDataInfo>(message)
                                    ? std::get<ClipboardDataInfo>(message).dataLength
                                    : 0U;
  if (m_clipboardTransfers) m_clipboardTransfers->receive(message, payloadLength);
  emit clipboardMessageReceived(std::move(message));
}

void ServerSession::handlePayload(QByteArray bytes,
                                  quint32 payloadBytesRemaining) {
  if (!m_finished) {
    if (m_clipboardTransfers) {
      m_clipboardTransfers->receivePayload(bytes, payloadBytesRemaining);
    }
    emit clipboardPayloadReceived(std::move(bytes), payloadBytesRemaining);
  }
}

void ServerSession::handleSkipped(quint32 payloadLength) {
  if (!m_finished) emit messageSkipped(payloadLength);
}

void ServerSession::releaseInput() noexcept {
  if (m_inputReleased) return;
  m_inputReleased = true;
  try {
    m_input.releaseAll();
  } catch (...) {
  }
}

}  // namespace gliff
