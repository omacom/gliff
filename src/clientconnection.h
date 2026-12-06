#pragma once

#include "message.h"
#include "softwaredecoder.h"
#include "sshprocess.h"
#include "clipboardtransfers.h"
#include "clipboardfiles.h"

#include <QObject>
#include <QElapsedTimer>
#include <QBuffer>
#include <QFile>
#include <QPointer>
#include <QTemporaryDir>

#include <memory>
#include <optional>
#include <unordered_map>

namespace gliff {

class FramedConnection;

struct ClientConnectionOptions {
  QString host;
  QString serverBinary = QStringLiteral("gliff-server");
  QStringList serverArguments;
  QStringList sshArguments;
  QString keymap;
  QString output;
  quint32 maxWidth = 1920;
  quint32 maxHeight = 1080;
  bool headless = false;
};

// Owns one SSH-backed Gliff session and emits decoded frames for a UI thread.
// Run this object on a worker thread; SSH startup and CPU frame decoding are
// synchronous with its event loop.
class ClientConnection final : public QObject {
  Q_OBJECT

 public:
  explicit ClientConnection(QObject* parent = nullptr);
  ~ClientConnection() override;

  [[nodiscard]] bool connectToHost(ClientConnectionOptions options);
  void close();
  [[nodiscard]] bool updateKeymap(QString keymap);
  [[nodiscard]] bool resize(quint32 width, quint32 height, double scale);
  [[nodiscard]] bool sendKey(quint32 evdevCode, bool pressed);
  [[nodiscard]] bool movePointer(double x, double y);
  [[nodiscard]] bool sendPointerButton(quint32 button, bool pressed);
  [[nodiscard]] bool sendPointerAxis(Axis axis, double value,
                                     std::optional<qint32> discrete,
                                     bool stop);
  [[nodiscard]] bool requestKeyframe();
  [[nodiscard]] bool sendClipboardMessage(
      const ProtocolMessage& message,
      const QList<QByteArray>& payloads = {});
  [[nodiscard]] bool offerClipboard(const ClipboardOfferInfo& offer);
  [[nodiscard]] quint32 fetchClipboard(const ClipboardItem& item, QIODevice* sink);
  [[nodiscard]] bool serveClipboard(quint32 id, QIODevice* source);
  void cancelClipboard(quint32 id);
  void setClipboardText(QString text);
  void setClipboardContent(QString text, QList<QUrl> urls);

 signals:
  void connected(gliff::ServerHelloAck session);
  void streamConfigured(gliff::StreamConfig config);
  void frameReady(gliff::DecodedVideoFrame frame, gliff::VideoFrameInfo info);
  void cursorShapeReady(quint32 id, quint32 width, quint32 height, qint32 hotX,
                        qint32 hotY, QByteArray argb);
  void cursorPositionChanged(double x, double y, quint32 shapeId, bool visible);
  void clipboardMessageReceived(gliff::ClipboardMessage message);
  void clipboardPayloadReceived(QByteArray bytes, quint32 payloadBytesRemaining);
  void clipboardTextReceived(QString text);
  void clipboardFilesReceived(QString root, QStringList roots);
  void statusChanged(QString status);
  void failed(QString message);
  void disconnected();

 private:
  void sendHello();
  void receiveMessage(ProtocolMessage message, quint32 payloadLength);
  void receivePayload(QByteArray bytes, quint32 payloadBytesRemaining);
  void decodePendingFrame();
  void publishClipboardText();
  void publishClipboardFiles(const QList<QUrl>& urls);
  void fetchClipboardFiles(const ClipboardOfferInfo& offer);
  void discardRemoteClipboardFiles();
  [[nodiscard]] bool send(const ProtocolMessage& message);
  void fail(QString message);

  std::unique_ptr<SshProcess> m_process;
  std::unique_ptr<FramedConnection> m_transport;
  std::unique_ptr<SoftwareDecoder> m_decoder;
  std::unique_ptr<ClipboardTransfers> m_clipboardTransfers;
  std::unordered_map<quint32, std::unique_ptr<QIODevice>> m_clipboardSources;
  std::unordered_map<quint32, std::unique_ptr<QIODevice>> m_clipboardSinks;
  std::unordered_map<quint32, QString> m_clipboardFileSinkPaths;
  std::unique_ptr<QTemporaryDir> m_remoteClipboardDirectory;
  QStringList m_remoteClipboardRoots;
  ClipboardFileManifest m_localClipboardFiles;
  quint32 m_remoteClipboardFilesRemaining = 0;
  std::optional<StreamConfig> m_stream;
  std::optional<VideoFrameInfo> m_pendingFrame;
  std::optional<CursorShapeInfo> m_pendingCursorShape;
  QByteArray m_pendingPayload;
  QElapsedTimer m_clock;
  QString m_keymap;
  QString m_clipboardText;
  QList<QUrl> m_localClipboardUrls;
  quint32 m_clipboardSerial = 0;
  bool m_gotHello = false;
  bool m_headless = false;
  bool m_pendingClipboardPayload = false;
  bool m_closing = false;
  bool m_failed = false;
};

}  // namespace gliff
