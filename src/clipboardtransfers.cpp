#include "clipboardtransfers.h"

#include <algorithm>
#include <limits>
#include <stdexcept>
#include <utility>

namespace gliff {
namespace {

constexpr quint32 kClipboardChunk = 256U * 1024U;
constexpr quint32 kClipboardWindow = 4;
constexpr quint64 kMaxClipboardItem = 32ULL * 1024ULL * 1024ULL;
constexpr quint64 kMaxClipboardFiles = 4ULL * 1024ULL * 1024ULL * 1024ULL;

quint32 ownIdParity(MessageDirection outbound) {
  return outbound == MessageDirection::Client ? 1U : 0U;
}

quint64 transferLimit(const ClipboardRequestInfo& request,
                      const ClipboardOfferInfo& offer) {
  if (request.item.type == ClipboardItem::Type::Mime) return kMaxClipboardItem;
  const auto index = static_cast<qsizetype>(request.item.fileIndex);
  if (index < 0 || index >= offer.files.size()) return 0;
  return std::min(offer.files.at(index).size, kMaxClipboardFiles);
}

}  // namespace

ClipboardTransfers::ClipboardTransfers(MessageDirection outboundDirection,
                                       Sender sender, QObject* parent)
    : QObject(parent),
      m_outboundDirection(outboundDirection),
      m_inboundDirection(outboundDirection == MessageDirection::Client
                             ? MessageDirection::Server
                             : MessageDirection::Client),
      m_sender(std::move(sender)),
      m_nextId(outboundDirection == MessageDirection::Client ? 1U : 2U) {
  if (!m_sender) throw std::invalid_argument("clipboard sender is required");
}

bool ClipboardTransfers::offer(const ClipboardOfferInfo& offerInfo) {
  if (offerInfo.mimeTypes.size() > 256 || offerInfo.files.size() > 10'000) {
    return false;
  }
  for (const auto& [id, _] : m_peerRequests) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
  }
  m_peerRequests.clear();
  m_localOffer = offerInfo;
  return send(makeClipboardOfferMessage(m_outboundDirection, offerInfo.serial,
                                        offerInfo.mimeTypes, offerInfo.files));
}

std::optional<ClipboardOfferInfo> ClipboardTransfers::remoteOffer() const {
  return m_remoteOffer;
}

quint32 ClipboardTransfers::allocateId() {
  const quint32 parity = ownIdParity(m_outboundDirection);
  for (quint64 attempts = 0; attempts < (1ULL << 31); ++attempts) {
    quint32 candidate = m_nextId;
    m_nextId += 2;
    if (m_nextId < candidate) m_nextId = parity == 1U ? 1U : 2U;
    if (!m_incoming.contains(candidate) && !m_outgoing.contains(candidate)) {
      return candidate;
    }
  }
  return 0;
}

quint32 ClipboardTransfers::fetch(const ClipboardItem& item, QIODevice* sink) {
  if (!m_remoteOffer || !sink || !sink->isOpen() || !sink->isWritable()) return 0;
  ClipboardRequestInfo request;
  request.id = allocateId();
  request.serial = m_remoteOffer->serial;
  request.item = item;
  if (request.id == 0) return 0;
  if (item.type == ClipboardItem::Type::Mime) {
    if (!m_remoteOffer->mimeTypes.contains(item.mime)) return 0;
  } else {
    if (item.fileIndex >= static_cast<quint32>(m_remoteOffer->files.size()) ||
        m_remoteOffer->files.at(static_cast<qsizetype>(item.fileIndex)).directory) {
      return 0;
    }
  }

  m_incoming.emplace(request.id,
                      Incoming{request, sink,
                               transferLimit(request, *m_remoteOffer), 0});
  if (!send(makeClipboardRequestMessage(m_outboundDirection, request.id,
                                        request.serial, request.item))) {
    finishIncoming(request.id, false, QStringLiteral("clipboard request could not be sent"));
    return 0;
  }
  return request.id;
}

bool ClipboardTransfers::serve(quint32 id, QIODevice* source) {
  const auto requestIt = m_peerRequests.find(id);
  if (requestIt == m_peerRequests.end() || !m_localOffer || !source ||
      !source->isOpen() || !source->isReadable() ||
      requestIt->second.serial != m_localOffer->serial) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
    m_peerRequests.erase(id);
    return false;
  }
  const auto request = requestIt->second;
  if ((request.item.type == ClipboardItem::Type::Mime &&
       (!m_localOffer->mimeTypes.contains(request.item.mime) ||
        transferLimit(request, *m_localOffer) == 0)) ||
      (request.item.type == ClipboardItem::Type::File &&
       (request.item.fileIndex >= static_cast<quint32>(m_localOffer->files.size()) ||
        m_localOffer->files.at(static_cast<qsizetype>(request.item.fileIndex)).directory))) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
    m_peerRequests.erase(requestIt);
    return false;
  }

  const quint64 limit = transferLimit(request, *m_localOffer);
  auto [outgoingIt, inserted] =
      m_outgoing.emplace(id, Outgoing{request, source, limit, 0, 0, {}, false});
  if (!inserted) return false;
  m_peerRequests.erase(requestIt);
  connect(source, &QIODevice::readyRead, this,
          [this, id] { pumpOutgoing(id); });
  connect(source, &QIODevice::readChannelFinished, this,
          [this, id] { pumpOutgoing(id); });
  pumpOutgoing(id);
  return true;
}

void ClipboardTransfers::receive(ClipboardMessage message,
                                 quint32 payloadLength) {
  if (const auto* offerInfo = std::get_if<ClipboardOfferInfo>(&message)) {
    m_remoteOffer = *offerInfo;
    emit remoteOfferChanged(*offerInfo);
    return;
  }
  if (const auto* request = std::get_if<ClipboardRequestInfo>(&message)) {
    if (request->id % 2U == ownIdParity(m_outboundDirection) ||
        !m_localOffer || request->serial != m_localOffer->serial ||
        m_peerRequests.contains(request->id) || m_outgoing.contains(request->id)) {
      static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, request->id)));
      return;
    }
    m_peerRequests.emplace(request->id, *request);
    emit requestReceived(*request);
    return;
  }
  if (const auto* data = std::get_if<ClipboardDataInfo>(&message)) {
    const auto incomingIt = m_incoming.find(data->id);
    if (incomingIt == m_incoming.end() || m_pendingData ||
        data->dataLength != payloadLength || data->dataLength > kClipboardChunk ||
        (data->dataLength == 0 && !data->done) ||
        data->offset != incomingIt->second.received) {
      protocolFailure(data->id, QStringLiteral("invalid clipboard data chunk"));
      return;
    }
    m_pendingData = *data;
    m_pendingPayload.clear();
    m_pendingPayload.reserve(static_cast<qsizetype>(data->dataLength));
    if (payloadLength == 0) processPayload();
    return;
  }
  if (const auto* ack = std::get_if<ClipboardAckInfo>(&message)) {
    const auto it = m_outgoing.find(ack->id);
    if (it == m_outgoing.end() || ack->received < it->second.acknowledged ||
        ack->received > it->second.sent) {
      protocolFailure(ack->id, QStringLiteral("invalid clipboard acknowledgement"));
      return;
    }
    auto& outgoing = it->second;
    outgoing.acknowledged = ack->received;
    while (!outgoing.outstandingEnds.empty() &&
           outgoing.outstandingEnds.front() <= ack->received) {
      outgoing.outstandingEnds.erase(outgoing.outstandingEnds.begin());
    }
    if (outgoing.doneSent && outgoing.acknowledged == outgoing.sent) {
      finishOutgoing(ack->id, true);
    } else {
      pumpOutgoing(ack->id);
    }
    return;
  }
  const auto* abort = std::get_if<ClipboardAbortInfo>(&message);
  if (!abort) return;
  if (m_incoming.contains(abort->id)) {
    finishIncoming(abort->id, false, QStringLiteral("peer aborted clipboard transfer"));
  }
  if (m_outgoing.contains(abort->id)) {
    finishOutgoing(abort->id, false, QStringLiteral("peer aborted clipboard transfer"));
  }
  m_peerRequests.erase(abort->id);
}

void ClipboardTransfers::receivePayload(QByteArray bytes,
                                        quint32 payloadBytesRemaining) {
  if (!m_pendingData) return;
  if (bytes.size() > static_cast<qsizetype>(kClipboardChunk) - m_pendingPayload.size()) {
    protocolFailure(m_pendingData->id, QStringLiteral("clipboard payload exceeds chunk limit"));
    return;
  }
  m_pendingPayload.append(bytes);
  if (payloadBytesRemaining == 0) processPayload();
}

void ClipboardTransfers::processPayload() {
  if (!m_pendingData) return;
  const auto data = *m_pendingData;
  const auto it = m_incoming.find(data.id);
  m_pendingData.reset();
  if (it == m_incoming.end()) {
    m_pendingPayload.clear();
    return;
  }
  auto& incoming = it->second;
  if (incoming.sink.isNull() || !incoming.sink->isWritable() ||
      m_pendingPayload.size() != static_cast<qsizetype>(data.dataLength)) {
    protocolFailure(data.id, QStringLiteral("clipboard destination is unavailable"));
    return;
  }
  const quint64 limit = incoming.limit;
  if (data.dataLength > limit - std::min(limit, incoming.received)) {
    protocolFailure(data.id, QStringLiteral("clipboard item exceeds its size limit"));
    return;
  }
  if (data.done && incoming.request.item.type == ClipboardItem::Type::File &&
      incoming.received + data.dataLength != limit) {
    protocolFailure(data.id, QStringLiteral("clipboard file ended at an unexpected size"));
    return;
  }
  if (!m_pendingPayload.isEmpty()) {
    const qint64 written = incoming.sink->write(m_pendingPayload);
    if (written != m_pendingPayload.size()) {
      protocolFailure(data.id, QStringLiteral("clipboard destination write failed"));
      return;
    }
  }
  m_pendingPayload.clear();
  incoming.received += data.dataLength;
  if (!send(makeClipboardAckMessage(m_outboundDirection, data.id,
                                    incoming.received))) {
    finishIncoming(data.id, false, QStringLiteral("clipboard acknowledgement failed"));
    return;
  }
  if (data.done) {
    finishIncoming(data.id, true);
  }
}

void ClipboardTransfers::pumpOutgoing(quint32 id) {
  auto it = m_outgoing.find(id);
  if (it == m_outgoing.end()) return;
  auto& outgoing = it->second;
  if (outgoing.source.isNull() || !outgoing.source->isReadable()) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
    finishOutgoing(id, false, QStringLiteral("clipboard source is unavailable"));
    return;
  }
  if (outgoing.doneSent || outgoing.outstandingEnds.size() >= kClipboardWindow) return;

  const quint64 limit = outgoing.limit;
  const qint64 available = outgoing.source->bytesAvailable();
  if (available <= 0 && !outgoing.source->atEnd()) return;
  const quint64 remaining = limit > outgoing.sent ? limit - outgoing.sent : 0;
  const auto count = static_cast<qsizetype>(std::min<quint64>(
      {static_cast<quint64>(std::max<qint64>(available, 0)), kClipboardChunk,
       remaining}));
  QByteArray chunk;
  if (count > 0) chunk = outgoing.source->read(count);
  const bool done = outgoing.source->atEnd();
  if (done && outgoing.request.item.type == ClipboardItem::Type::File &&
      outgoing.sent + static_cast<quint64>(chunk.size()) != limit) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
    finishOutgoing(id, false, QStringLiteral("clipboard file changed during transfer"));
    return;
  }
  if (!done && outgoing.sent + static_cast<quint64>(chunk.size()) >= limit) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
    finishOutgoing(id, false, QStringLiteral("clipboard item exceeds its size limit"));
    return;
  }
  if (chunk.isEmpty() && !done) return;
  if (chunk.size() != count) {
    static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
    finishOutgoing(id, false, QStringLiteral("clipboard source read failed"));
    return;
  }

  const quint64 offset = outgoing.sent;
  const quint32 length = static_cast<quint32>(chunk.size());
  if (!send(makeClipboardDataMessage(m_outboundDirection, id, offset, length, done),
            length == 0 ? QList<QByteArray>{} : QList<QByteArray>{chunk})) {
    finishOutgoing(id, false, QStringLiteral("clipboard data could not be sent"));
    return;
  }
  outgoing.sent += length;
  if (length != 0) outgoing.outstandingEnds.push_back(outgoing.sent);
  outgoing.doneSent = done;
  if (done && outgoing.sent == outgoing.acknowledged) finishOutgoing(id, true);
}

void ClipboardTransfers::cancel(quint32 id) {
  static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
  if (m_incoming.contains(id)) {
    finishIncoming(id, false, QStringLiteral("clipboard transfer cancelled"));
  }
  if (m_outgoing.contains(id)) {
    finishOutgoing(id, false, QStringLiteral("clipboard transfer cancelled"));
  }
  m_peerRequests.erase(id);
}

void ClipboardTransfers::abortAll() {
  QList<quint32> ids;
  ids.reserve(static_cast<qsizetype>(m_incoming.size() + m_outgoing.size()));
  for (const auto& [id, _] : m_incoming) ids.append(id);
  for (const auto& [id, _] : m_outgoing) ids.append(id);
  for (const quint32 id : ids) cancel(id);
  m_peerRequests.clear();
  m_remoteOffer.reset();
  m_localOffer.reset();
}

bool ClipboardTransfers::send(const ProtocolMessage& message,
                              const QList<QByteArray>& payloads) {
  return m_sender && m_sender(message, payloads);
}

void ClipboardTransfers::finishIncoming(quint32 id, bool success, QString error) {
  const auto it = m_incoming.find(id);
  if (it == m_incoming.end()) return;
  if (it->second.sink && it->second.sink->isOpen()) it->second.sink->close();
  m_incoming.erase(it);
  emit transferFinished(id, success, std::move(error));
}

void ClipboardTransfers::finishOutgoing(quint32 id, bool success, QString error) {
  const auto it = m_outgoing.find(id);
  if (it == m_outgoing.end()) return;
  if (it->second.source && it->second.source->isOpen()) it->second.source->close();
  m_outgoing.erase(it);
  emit transferFinished(id, success, std::move(error));
}

void ClipboardTransfers::protocolFailure(quint32 id, QString error) {
  static_cast<void>(send(makeClipboardAbortMessage(m_outboundDirection, id)));
  if (m_incoming.contains(id)) finishIncoming(id, false, std::move(error));
  if (m_outgoing.contains(id)) finishOutgoing(id, false, std::move(error));
  m_peerRequests.erase(id);
  if (m_pendingData && m_pendingData->id == id) {
    m_pendingData.reset();
    m_pendingPayload.clear();
  }
}

}  // namespace gliff
