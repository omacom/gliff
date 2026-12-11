#include "gliffcontroller.h"

#include "clientconnection.h"
#include "keymapwatcher.h"

#include <QMetaObject>
#include <QClipboard>
#include <QDir>
#include <QGuiApplication>
#include <QMimeData>
#include <QSettings>

namespace gliff {

class GliffWorker final : public QObject {
  Q_OBJECT

 public slots:
  void connectToHost(QString host, bool headless, QString output,
                     QString serverBinary, QStringList serverArguments) {
    if (!m_keymapWatcher) {
      m_keymapWatcher = std::make_unique<KeymapWatcher>([this](const QString& keymap) {
        QMetaObject::invokeMethod(this, [this, keymap] {
          m_keymap = keymap;
          if (m_connection) static_cast<void>(m_connection->updateKeymap(keymap));
        }, Qt::QueuedConnection);
      });
    }
    if (!m_connection) {
      m_connection = new ClientConnection(this);
      connect(m_connection, &ClientConnection::statusChanged, this,
              &GliffWorker::statusChanged);
      connect(m_connection, &ClientConnection::failed, this,
              [this](const QString& error) { emit statusChanged(error); });
      connect(m_connection, &ClientConnection::disconnected, this, [this] {
        emit statusChanged(QStringLiteral("Disconnected"));
      });
      connect(m_connection, &ClientConnection::frameReady, this,
              [this](const DecodedVideoFrame& frame, const VideoFrameInfo&) {
                emit frameReady(frame.width, frame.height, frame.bgra);
              });
      connect(m_connection, &ClientConnection::cursorShapeReady, this,
              &GliffWorker::cursorShapeReady);
      connect(m_connection, &ClientConnection::cursorPositionChanged, this,
              &GliffWorker::cursorPositionChanged);
      connect(m_connection, &ClientConnection::clipboardMessageReceived, this,
              &GliffWorker::clipboardMessageReceived);
      connect(m_connection, &ClientConnection::clipboardPayloadReceived, this,
              &GliffWorker::clipboardPayloadReceived);
      connect(m_connection, &ClientConnection::clipboardTextReceived, this,
              &GliffWorker::clipboardTextReceived);
      connect(m_connection, &ClientConnection::clipboardFilesReceived, this,
              &GliffWorker::clipboardFilesReceived);
    }
    ClientConnectionOptions options;
    options.host = std::move(host);
    options.serverBinary = std::move(serverBinary);
    options.serverArguments = std::move(serverArguments);
    options.keymap = m_keymap;
    options.headless = headless;
    options.output = std::move(output);
    if (!m_connection->connectToHost(std::move(options))) {
      emit statusChanged(QStringLiteral("Could not start the SSH connection"));
    } else {
      m_connection->setClipboardContent(m_clipboardText, m_clipboardUrls);
    }
  }

  void disconnectFromHost() {
    if (m_connection) m_connection->close();
  }

  void setClipboardText(QString text) {
    m_clipboardText = text;
    m_clipboardUrls.clear();
    if (m_connection) m_connection->setClipboardContent(std::move(text), {});
  }

  void setClipboardContent(QString text, QList<QUrl> urls) {
    m_clipboardText = urls.isEmpty() ? text : QString();
    m_clipboardUrls = urls;
    if (m_connection) {
      m_connection->setClipboardContent(std::move(text), std::move(urls));
    }
  }

  void rememberClipboardContent(QString text, QList<QUrl> urls) {
    m_clipboardText = urls.isEmpty() ? std::move(text) : QString();
    m_clipboardUrls = std::move(urls);
  }

  void resizeRemote(int width, int height) {
    if (m_connection && width > 0 && height > 0) {
      static_cast<void>(m_connection->resize(static_cast<quint32>(width),
                                            static_cast<quint32>(height), 1.0));
    }
  }

  void sendKey(quint32 code, bool pressed) {
    if (m_connection) static_cast<void>(m_connection->sendKey(code, pressed));
  }

  void movePointer(double x, double y) {
    if (m_connection) static_cast<void>(m_connection->movePointer(x, y));
  }

  void sendPointerButton(quint32 button, bool pressed) {
    if (m_connection) {
      static_cast<void>(m_connection->sendPointerButton(button, pressed));
    }
  }

  void sendPointerAxis(int axis, double value) {
    if (m_connection) {
      const auto direction = axis == 0 ? Axis::Vertical : Axis::Horizontal;
      static_cast<void>(m_connection->sendPointerAxis(direction, value, {}, false));
      static_cast<void>(m_connection->sendPointerAxis(direction, 0.0, {}, true));
    }
  }

  void sendClipboardMessage(ProtocolMessage message,
                            QList<QByteArray> payloads) {
    if (m_connection) {
      static_cast<void>(m_connection->sendClipboardMessage(message, payloads));
    }
  }

 signals:
  void statusChanged(QString status);
  void frameReady(quint32 width, quint32 height, QByteArray bgra);
  void cursorShapeReady(quint32 id, quint32 width, quint32 height, qint32 hotX,
                        qint32 hotY, QByteArray argb);
  void cursorPositionChanged(double x, double y, quint32 shapeId, bool visible);
  void clipboardMessageReceived(gliff::ClipboardMessage message);
  void clipboardPayloadReceived(QByteArray bytes, quint32 payloadBytesRemaining);
  void clipboardTextReceived(QString text);
  void clipboardFilesReceived(QString root, QStringList roots);

 private:
  ClientConnection* m_connection = nullptr;
  std::unique_ptr<KeymapWatcher> m_keymapWatcher;
  QString m_keymap;
  QString m_clipboardText;
  QList<QUrl> m_clipboardUrls;
};

GliffController::GliffController(QObject* parent)
    : QObject(parent), m_worker(new GliffWorker) {
  QSettings settings;
  const QStringList storedHosts = settings.value(QStringLiteral("recentHosts")).toStringList();
  for (const QString& host : storedHosts) {
    const QString cleanHost = host.trimmed();
    if (!cleanHost.isEmpty() && cleanHost.size() <= 1024 &&
        !cleanHost.contains(QLatin1Char('\n')) &&
        !cleanHost.contains(QLatin1Char('\r')) &&
        !cleanHost.contains(QChar::Null) &&
        !m_recentHosts.contains(cleanHost)) {
      m_recentHosts.append(cleanHost);
      if (m_recentHosts.size() == 20) break;
    }
  }
  m_worker->moveToThread(&m_thread);
  connect(&m_thread, &QThread::finished, m_worker, &QObject::deleteLater);
  connect(m_worker, &GliffWorker::statusChanged, this,
          &GliffController::setStatus, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::frameReady, this,
          &GliffController::receiveFrame, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::cursorShapeReady, this,
          &GliffController::receiveCursorShape, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::cursorPositionChanged, this,
          &GliffController::receiveCursorPosition, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::clipboardMessageReceived, this,
          &GliffController::clipboardMessageReceived, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::clipboardPayloadReceived, this,
          &GliffController::clipboardPayloadReceived, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::clipboardTextReceived, this,
          &GliffController::receiveClipboardText, Qt::QueuedConnection);
  connect(m_worker, &GliffWorker::clipboardFilesReceived, this,
          &GliffController::receiveClipboardFiles, Qt::QueuedConnection);
  if (auto* clipboard = QGuiApplication::clipboard()) {
    connect(clipboard, &QClipboard::dataChanged, this,
            &GliffController::updateClipboardFromSystem);
    m_clipboardText = clipboard->text();
    m_clipboardUrls = clipboard->mimeData()
                          ? clipboard->mimeData()->urls()
                          : QList<QUrl>{};
  }
  m_thread.setObjectName(QStringLiteral("gliff-connection"));
  m_thread.start();
}

GliffController::~GliffController() {
  if (m_worker) {
    QMetaObject::invokeMethod(m_worker, &GliffWorker::disconnectFromHost,
                              Qt::QueuedConnection);
  }
  m_thread.quit();
  m_thread.wait();
}

QString GliffController::status() const { return m_status; }
QStringList GliffController::recentHosts() const { return m_recentHosts; }
QImage GliffController::frame() const { return m_frame; }
int GliffController::frameWidth() const { return m_frame.width(); }
int GliffController::frameHeight() const { return m_frame.height(); }
QImage GliffController::cursorImage() const { return m_cursorImage; }
QPoint GliffController::cursorHotspot() const { return m_cursorHotspot; }
QPointF GliffController::cursorPosition() const { return m_cursorPosition; }
bool GliffController::cursorVisible() const { return m_cursorVisible; }

void GliffController::connectToHost(const QString& host, bool headless,
                                    const QString& output,
                                    const QString& serverBinary,
                                    const QStringList& serverArguments) {
  const QString cleanHost = host.trimmed();
  if (cleanHost.isEmpty()) {
    setStatus(QStringLiteral("Enter a remote user@host"));
    return;
  }
  if (!rememberHost(cleanHost)) return;
  m_frame = {};
  m_cursorImage = {};
  m_cursorVisible = false;
  emit frameChanged();
  emit cursorChanged();
  setStatus(QStringLiteral("Starting SSH connection"));
  QMetaObject::invokeMethod(m_worker,
                            [worker = m_worker, cleanHost, headless, output,
                             serverBinary, serverArguments] {
    worker->connectToHost(cleanHost, headless, output, serverBinary,
                          serverArguments);
  }, Qt::QueuedConnection);
}

bool GliffController::rememberHost(const QString& host) {
  if (host.size() > 1024 || host.contains(QLatin1Char('\n')) ||
      host.contains(QLatin1Char('\r')) || host.contains(QChar::Null)) {
    setStatus(QStringLiteral("SSH destination is too long or contains a control character"));
    return false;
  }
  m_recentHosts.removeAll(host);
  m_recentHosts.prepend(host);
  while (m_recentHosts.size() > 20) m_recentHosts.removeLast();
  QSettings settings;
  settings.setValue(QStringLiteral("recentHosts"), m_recentHosts);
  emit recentHostsChanged();
  return true;
}

void GliffController::disconnectFromHost() {
  QMetaObject::invokeMethod(m_worker, &GliffWorker::disconnectFromHost,
                            Qt::QueuedConnection);
}

void GliffController::resizeRemote(int width, int height) {
  QMetaObject::invokeMethod(m_worker, [worker = m_worker, width, height] {
    worker->resizeRemote(width, height);
  }, Qt::QueuedConnection);
}

void GliffController::sendKey(quint32 evdevCode, bool pressed) {
  QMetaObject::invokeMethod(m_worker, [worker = m_worker, evdevCode, pressed] {
    worker->sendKey(evdevCode, pressed);
  }, Qt::QueuedConnection);
}

void GliffController::movePointer(double x, double y) {
  QMetaObject::invokeMethod(m_worker, [worker = m_worker, x, y] {
    worker->movePointer(x, y);
  }, Qt::QueuedConnection);
}

void GliffController::sendPointerButton(quint32 button, bool pressed) {
  QMetaObject::invokeMethod(m_worker, [worker = m_worker, button, pressed] {
    worker->sendPointerButton(button, pressed);
  }, Qt::QueuedConnection);
}

void GliffController::sendPointerAxis(int axis, double value) {
  QMetaObject::invokeMethod(m_worker, [worker = m_worker, axis, value] {
    worker->sendPointerAxis(axis, value);
  }, Qt::QueuedConnection);
}

void GliffController::sendClipboardMessage(
    const ProtocolMessage& message, const QList<QByteArray>& payloads) {
  QMetaObject::invokeMethod(m_worker,
                            [worker = m_worker, message, payloads] {
    worker->sendClipboardMessage(message, payloads);
  }, Qt::QueuedConnection);
}

void GliffController::setClipboardText(QString text) {
  setClipboardContent(std::move(text), {});
}

void GliffController::setClipboardContent(QString text, QList<QUrl> urls) {
  m_clipboardText = urls.isEmpty() ? text : QString();
  m_clipboardUrls = urls;
  QMetaObject::invokeMethod(m_worker,
                            [worker = m_worker, text = std::move(text),
                             urls = std::move(urls)]() mutable {
    worker->setClipboardContent(std::move(text), std::move(urls));
  }, Qt::QueuedConnection);
}

void GliffController::receiveClipboardText(QString text) {
  auto* clipboard = QGuiApplication::clipboard();
  if (!clipboard) return;
  setClipboardText(text);
  if (clipboard->text() == text) return;
  clipboard->setText(text, QClipboard::Clipboard);
}

void GliffController::receiveClipboardFiles(QString root, QStringList roots) {
  auto* clipboard = QGuiApplication::clipboard();
  if (!clipboard) return;
  QList<QUrl> urls;
  urls.reserve(roots.size());
  for (const QString& name : roots) {
    urls.append(QUrl::fromLocalFile(QDir(root).filePath(name)));
  }
  m_clipboardText.clear();
  m_clipboardUrls = urls;
  QMetaObject::invokeMethod(m_worker,
                            [worker = m_worker, urls] {
    worker->rememberClipboardContent({}, urls);
  }, Qt::QueuedConnection);
  auto* data = new QMimeData;
  data->setUrls(urls);
  clipboard->setMimeData(data, QClipboard::Clipboard);
}

void GliffController::updateClipboardFromSystem() {
  auto* clipboard = QGuiApplication::clipboard();
  if (!clipboard) return;
  const QString text = clipboard->text();
  const QList<QUrl> urls = clipboard->mimeData()
                               ? clipboard->mimeData()->urls()
                               : QList<QUrl>{};
  if ((!urls.isEmpty() && urls == m_clipboardUrls) ||
      (urls.isEmpty() && text == m_clipboardText)) {
    return;
  }
  setClipboardContent(text, urls);
}

void GliffController::setStatus(QString status) {
  if (m_status == status) return;
  m_status = std::move(status);
  emit statusChanged();
}

void GliffController::receiveFrame(quint32 width, quint32 height, QByteArray bgra) {
  if (width == 0 || height == 0 ||
      static_cast<quint64>(width) * height * 4U !=
          static_cast<quint64>(bgra.size())) {
    setStatus(QStringLiteral("Received an invalid video frame"));
    return;
  }
  m_frame = QImage(reinterpret_cast<const uchar*>(bgra.constData()),
                   static_cast<int>(width), static_cast<int>(height),
                   static_cast<qsizetype>(width) * 4,
                   QImage::Format_ARGB32).copy();
  emit frameChanged();
}

void GliffController::receiveCursorShape(quint32 id, quint32 width, quint32 height,
                                         qint32 hotX, qint32 hotY,
                                         QByteArray argb) {
  if (width == 0 || height == 0 || width > 1024 || height > 1024 ||
      static_cast<quint64>(width) * height * 4U !=
          static_cast<quint64>(argb.size())) {
    setStatus(QStringLiteral("Received an invalid cursor image"));
    return;
  }
  m_cursorImage = QImage(reinterpret_cast<const uchar*>(argb.constData()),
                         static_cast<int>(width), static_cast<int>(height),
                         static_cast<qsizetype>(width) * 4,
                         QImage::Format_ARGB32).copy();
  m_cursorHotspot = QPoint(hotX, hotY);
  m_cursorShapeId = id;
  m_cursorVisible = m_cursorPositionShapeId == id;
  emit cursorChanged();
}

void GliffController::receiveCursorPosition(double x, double y, quint32 shapeId,
                                            bool visible) {
  m_cursorPosition = QPointF(x, y);
  m_cursorPositionShapeId = shapeId;
  m_cursorVisible = visible && m_cursorShapeId == shapeId;
  emit cursorChanged();
}

}  // namespace gliff

#include "gliffcontroller.moc"
