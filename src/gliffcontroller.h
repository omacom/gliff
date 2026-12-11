#pragma once

#include <QImage>
#include <QObject>
#include <QPoint>
#include <QPointF>
#include <QStringList>
#include <QThread>
#include <QUrl>

#include "message.h"

namespace gliff {

class GliffWorker;

class GliffController final : public QObject {
  Q_OBJECT
  Q_PROPERTY(QString status READ status NOTIFY statusChanged)
  Q_PROPERTY(QStringList recentHosts READ recentHosts NOTIFY recentHostsChanged)
  Q_PROPERTY(QImage frame READ frame NOTIFY frameChanged)
  Q_PROPERTY(int frameWidth READ frameWidth NOTIFY frameChanged)
  Q_PROPERTY(int frameHeight READ frameHeight NOTIFY frameChanged)
  Q_PROPERTY(QImage cursorImage READ cursorImage NOTIFY cursorChanged)
  Q_PROPERTY(QPoint cursorHotspot READ cursorHotspot NOTIFY cursorChanged)
  Q_PROPERTY(QPointF cursorPosition READ cursorPosition NOTIFY cursorChanged)
  Q_PROPERTY(bool cursorVisible READ cursorVisible NOTIFY cursorChanged)

 public:
  explicit GliffController(QObject* parent = nullptr);
  ~GliffController() override;

  [[nodiscard]] QString status() const;
  [[nodiscard]] QStringList recentHosts() const;
  [[nodiscard]] QImage frame() const;
  [[nodiscard]] int frameWidth() const;
  [[nodiscard]] int frameHeight() const;
  [[nodiscard]] QImage cursorImage() const;
  [[nodiscard]] QPoint cursorHotspot() const;
  [[nodiscard]] QPointF cursorPosition() const;
  [[nodiscard]] bool cursorVisible() const;

  Q_INVOKABLE void connectToHost(const QString& host, bool headless,
                                 const QString& output,
                                 const QString& serverBinary,
                                 const QStringList& serverArguments);
  Q_INVOKABLE void disconnectFromHost();
  Q_INVOKABLE void resizeRemote(int width, int height);
  Q_INVOKABLE void sendKey(quint32 evdevCode, bool pressed);
  Q_INVOKABLE void movePointer(double x, double y);
  Q_INVOKABLE void sendPointerButton(quint32 button, bool pressed);
  Q_INVOKABLE void sendPointerAxis(int axis, double value);
  void setClipboardText(QString text);
  void setClipboardContent(QString text, QList<QUrl> urls);
  void sendClipboardMessage(const ProtocolMessage& message,
                            const QList<QByteArray>& payloads = {});

 signals:
  void statusChanged();
  void recentHostsChanged();
  void frameChanged();
  void cursorChanged();
  void clipboardMessageReceived(gliff::ClipboardMessage message);
  void clipboardPayloadReceived(QByteArray bytes, quint32 payloadBytesRemaining);

 private:
  void setStatus(QString status);
  [[nodiscard]] bool rememberHost(const QString& host);
  void receiveFrame(quint32 width, quint32 height, QByteArray bgra);
  void receiveCursorShape(quint32 id, quint32 width, quint32 height, qint32 hotX,
                         qint32 hotY, QByteArray argb);
  void receiveCursorPosition(double x, double y, quint32 shapeId, bool visible);
  void receiveClipboardText(QString text);
  void receiveClipboardFiles(QString root, QStringList roots);
  void updateClipboardFromSystem();

  QThread m_thread;
  GliffWorker* m_worker = nullptr;
  QString m_status = QStringLiteral("Enter a remote user@host");
  QStringList m_recentHosts;
  QImage m_frame;
  QImage m_cursorImage;
  QPoint m_cursorHotspot;
  QPointF m_cursorPosition;
  quint32 m_cursorShapeId = 0;
  quint32 m_cursorPositionShapeId = 0;
  bool m_cursorVisible = false;
  QString m_clipboardText;
  QList<QUrl> m_clipboardUrls;
};

}  // namespace gliff
