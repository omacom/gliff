#pragma once

#include "message.h"
#include "clipboardtransfers.h"

#include <QObject>
#include <QPointer>

#include <cstdint>
#include <memory>

namespace gliff {

class ClientInput;
struct EncodedVideoFrame;
class FramedConnection;
class ServerHandshake;

// Connects protocol controls to Wayland input and reports session-level work
// that belongs to the capture, encoder, or clipboard coordinator.
class ServerSession final : public QObject {
  Q_OBJECT

 public:
  ServerSession(ServerHandshake* handshake, FramedConnection* connection,
                ClientInput& input, const ClientCaps& clientCaps,
                bool headlessOutput,
                QObject* parent = nullptr);
  ~ServerSession() override;

  [[nodiscard]] bool sendVideoFrame(quint64 frameId, quint64 presentationTimeUs,
                                    const EncodedVideoFrame& frame,
                                    const QList<Rect>& damage = {});
  [[nodiscard]] bool sendClipboardMessage(
      const ProtocolMessage& message,
      const QList<QByteArray>& payloads = {});
  [[nodiscard]] bool offerClipboard(const ClipboardOfferInfo& offer);
  [[nodiscard]] quint32 fetchClipboard(const ClipboardItem& item, QIODevice* sink);
  [[nodiscard]] bool serveClipboard(quint32 id, QIODevice* source);
  void cancelClipboard(quint32 id);

 signals:
  void resizeRequested(quint32 width, quint32 height, double scale);
  void frameAcknowledged(quint64 frameId, quint64 decodedAtMs);
  void keyframeRequested();
  void roundTripMeasured(quint64 milliseconds);
  void clipboardMessageReceived(gliff::ClipboardMessage message);
  void clipboardPayloadReceived(QByteArray bytes, quint32 payloadBytesRemaining);
  void clipboardOfferChanged(gliff::ClipboardOfferInfo offer);
  void clipboardRequestReceived(gliff::ClipboardRequestInfo request);
  void clipboardTransferFinished(quint32 id, bool success, QString error);
  void messageSkipped(quint32 payloadLength);
  void finished();
  void failed(QString message);

 private slots:
  void handleControl(gliff::ClientControl control);
  void handleClipboard(gliff::ClipboardMessage message);
  void handlePayload(QByteArray bytes, quint32 payloadBytesRemaining);
  void handleSkipped(quint32 payloadLength);

 private:
  void releaseInput() noexcept;

  QPointer<FramedConnection> m_connection;
  std::unique_ptr<ClipboardTransfers> m_clipboardTransfers;
  ClientInput& m_input;
  quint32 m_maxWidth = 0;
  quint32 m_maxHeight = 0;
  bool m_headlessOutput = false;
  bool m_finished = false;
  bool m_inputReleased = false;
};

}  // namespace gliff
