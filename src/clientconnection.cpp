#include "clientconnection.h"

#include "framedconnection.h"
#include "keymap.h"

#include <QDir>
#include <QFileInfo>
#include <QSet>
#include <QUrl>
#include <QTimer>
#include <QTemporaryDir>

#include <algorithm>
#include <cmath>
#include <exception>
#include <limits>
#include <stdexcept>
#include <utility>

namespace gliff {

ClientConnection::ClientConnection(QObject* parent) : QObject(parent) {
  qRegisterMetaType<DecodedVideoFrame>();
  qRegisterMetaType<ServerHelloAck>();
  qRegisterMetaType<StreamConfig>();
  qRegisterMetaType<VideoFrameInfo>();
  qRegisterMetaType<ClipboardMessage>();
}

ClientConnection::~ClientConnection() {
  close();
  if (!m_clipboardFileSinkPaths.empty()) discardRemoteClipboardFiles();
}

bool ClientConnection::connectToHost(ClientConnectionOptions options) {
  if (m_process && m_process->state() != QProcess::NotRunning) return false;
  if (options.headless && !options.output.isEmpty()) return false;
  if (options.maxWidth < 320 || options.maxHeight < 240) return false;
  if (m_clipboardTransfers) m_clipboardTransfers->abortAll();
  discardRemoteClipboardFiles();
  m_clipboardSources.clear();
  m_clipboardSinks.clear();
  m_clipboardFileSinkPaths.clear();
  options.maxWidth = std::min(options.maxWidth, 1920U) & ~1U;
  options.maxHeight = std::min(options.maxHeight, 1080U) & ~1U;
  if (options.keymap.isEmpty()) options.keymap = KeyState::defaultUs().text();
  m_keymap = std::move(options.keymap);
  m_clock.start();
  m_gotHello = false;
  m_headless = false;
  m_pendingClipboardPayload = false;
  m_closing = false;
  m_failed = false;
  m_stream.reset();
  m_decoder.reset();
  m_pendingFrame.reset();
  m_pendingCursorShape.reset();
  m_pendingPayload.clear();

  SshTarget target;
  target.host = std::move(options.host);
  target.serverBinary = std::move(options.serverBinary);
  target.serverArguments = std::move(options.serverArguments);
  if (options.headless) target.serverArguments.append(QStringLiteral("--headless"));
  if (!options.output.isEmpty()) {
    target.serverArguments << QStringLiteral("--output") << options.output;
  }
  target.sshArguments = std::move(options.sshArguments);

  m_process = std::make_unique<SshProcess>();
  m_transport = std::make_unique<FramedConnection>(
      m_process.get(), MessageDirection::Server, MessageDirection::Client);
  m_clipboardTransfers = std::make_unique<ClipboardTransfers>(
      MessageDirection::Client,
      [this](const ProtocolMessage& message, const QList<QByteArray>& payloads) {
        return sendClipboardMessage(message, payloads);
      }, this);
  connect(this, &ClientConnection::clipboardMessageReceived, this,
          [this](ClipboardMessage message) {
            const quint32 payloadLength = std::holds_alternative<ClipboardDataInfo>(message)
                                              ? std::get<ClipboardDataInfo>(message).dataLength
                                              : 0U;
            if (m_clipboardTransfers) {
              m_clipboardTransfers->receive(std::move(message), payloadLength);
            }
          });
  connect(this, &ClientConnection::clipboardPayloadReceived, this,
          [this](QByteArray bytes, quint32 remaining) {
            if (m_clipboardTransfers) {
              m_clipboardTransfers->receivePayload(std::move(bytes), remaining);
            }
          });
  connect(m_clipboardTransfers.get(), &ClipboardTransfers::requestReceived, this,
          [this](const ClipboardRequestInfo& request) {
            std::unique_ptr<QIODevice> source;
            if (request.item.type == ClipboardItem::Type::Mime &&
                (request.item.mime == QStringLiteral("text/plain;charset=utf-8") ||
                 request.item.mime == QStringLiteral("text/plain"))) {
              auto textSource = std::make_unique<QBuffer>();
              textSource->setData(m_clipboardText.toUtf8());
              source = std::move(textSource);
            } else if (request.item.type == ClipboardItem::Type::File &&
                       request.item.fileIndex <
                           static_cast<quint32>(m_localClipboardFiles.sourcePaths.size())) {
              const QString path = m_localClipboardFiles.sourcePaths.at(
                  static_cast<qsizetype>(request.item.fileIndex));
              if (!path.isEmpty()) {
                const QFileInfo info(path);
                if (info.exists() && info.isFile() && !info.isSymLink()) {
                  source = std::make_unique<QFile>(path);
                }
              }
            }
            if (!source || !source->open(QIODevice::ReadOnly)) {
              m_clipboardTransfers->cancel(request.id);
              return;
            }
            auto* sourceDevice = source.get();
            m_clipboardSources.emplace(request.id, std::move(source));
            if (!m_clipboardTransfers->serve(request.id, sourceDevice)) {
              m_clipboardSources.erase(request.id);
            }
          });
  connect(m_clipboardTransfers.get(), &ClipboardTransfers::remoteOfferChanged,
          this, [this](const ClipboardOfferInfo& offer) {
            if (offer.files.isEmpty()) discardRemoteClipboardFiles();
            if (offer.mimeTypes.contains(QStringLiteral("text/plain;charset=utf-8")) ||
                offer.mimeTypes.contains(QStringLiteral("text/plain"))) {
              auto sink = std::make_unique<QBuffer>();
              if (sink->open(QIODevice::ReadWrite)) {
                auto* sinkDevice = sink.get();
                const QString mime = offer.mimeTypes.contains(
                                         QStringLiteral("text/plain;charset=utf-8"))
                                         ? QStringLiteral("text/plain;charset=utf-8")
                                         : QStringLiteral("text/plain");
                const quint32 id = m_clipboardTransfers->fetch(
                    ClipboardItem{ClipboardItem::Type::Mime, mime, 0}, sinkDevice);
                if (id != 0) m_clipboardSinks.emplace(id, std::move(sink));
              }
            }
            if (!offer.files.isEmpty()) fetchClipboardFiles(offer);
          });
  connect(this, &ClientConnection::connected, this,
          [this](const ServerHelloAck&) {
            if (!m_localClipboardFiles.files.isEmpty()) {
              publishClipboardFiles(m_localClipboardUrls);
            } else {
              publishClipboardText();
            }
          });
  connect(m_clipboardTransfers.get(), &ClipboardTransfers::transferFinished,
          this, [this](quint32 id, bool success, const QString&) {
            m_clipboardSources.erase(id);
            const auto sink = m_clipboardSinks.find(id);
            if (sink == m_clipboardSinks.end()) return;
            if (m_clipboardFileSinkPaths.contains(id)) {
              const QString filePath = m_clipboardFileSinkPaths.at(id);
              m_clipboardSinks.erase(sink);
              m_clipboardFileSinkPaths.erase(id);
              if (!success || !m_remoteClipboardDirectory ||
                  !QFile::setPermissions(filePath,
                      QFile::ReadOwner | QFile::WriteOwner)) {
                discardRemoteClipboardFiles();
                return;
              }
              if (m_remoteClipboardFilesRemaining > 0) --m_remoteClipboardFilesRemaining;
              if (m_remoteClipboardFilesRemaining == 0) {
                emit clipboardFilesReceived(m_remoteClipboardDirectory->path(),
                                            m_remoteClipboardRoots);
                m_remoteClipboardDirectory->setAutoRemove(false);
                m_remoteClipboardDirectory.reset();
                m_remoteClipboardRoots.clear();
              }
              return;
            }
            if (success) {
              if (auto* buffer = qobject_cast<QBuffer*>(sink->second.get())) {
                emit clipboardTextReceived(QString::fromUtf8(buffer->data()));
              }
            }
            m_clipboardSinks.erase(sink);
          });
  connect(m_process.get(), &QProcess::started, this, &ClientConnection::sendHello);
  connect(m_process.get(), &QProcess::errorOccurred, this,
          [this](QProcess::ProcessError error) {
            if (error == QProcess::FailedToStart) {
              fail(m_process ? m_process->errorString()
                             : QStringLiteral("SSH could not be started"));
            }
          });
  connect(m_process.get(), &QProcess::finished, this,
          [this](int exitCode, QProcess::ExitStatus exitStatus) {
            if (m_clipboardTransfers) m_clipboardTransfers->abortAll();
            discardRemoteClipboardFiles();
            m_transport.reset();
            m_decoder.reset();
            m_pendingFrame.reset();
            m_pendingCursorShape.reset();
            m_pendingPayload.clear();
            m_stream.reset();
            if (m_failed) return;
            if (!m_closing && (exitStatus != QProcess::NormalExit || exitCode != 0)) {
              emit failed(QStringLiteral("SSH session ended with exit code %1").arg(exitCode));
            }
            emit disconnected();
          });
  connect(m_transport.get(), &FramedConnection::messageReceived, this,
          &ClientConnection::receiveMessage);
  connect(m_transport.get(), &FramedConnection::payloadChunk, this,
          &ClientConnection::receivePayload);
  connect(m_transport.get(), &FramedConnection::transportError, this,
          &ClientConnection::fail);

  if (!m_process->startTarget(target)) {
    fail(m_process->errorString());
    return false;
  }
  emit statusChanged(QStringLiteral("Connecting over SSH"));
  return true;
}

void ClientConnection::close() {
  if (!m_process || m_process->state() == QProcess::NotRunning) return;
  m_closing = true;
  if (m_transport && m_transport->isOpen()) {
    static_cast<void>(send(makeByeMessage()));
  }
  auto* process = m_process.get();
  QTimer::singleShot(100, process, [process] {
    if (process->state() != QProcess::NotRunning) process->terminate();
  });
  QTimer::singleShot(1100, process, [process] {
    if (process->state() != QProcess::NotRunning) process->kill();
  });
}

bool ClientConnection::updateKeymap(QString keymap) {
  if (keymap.isEmpty() || keymap == m_keymap) return false;
  m_keymap = std::move(keymap);
  return send(makeKeymapMessage(m_keymap));
}

bool ClientConnection::resize(quint32 width, quint32 height, double scale) {
  if (!m_stream || !m_headless) return false;
  if (width < 320 || height < 240 || width > 4096 || height > 4096 ||
      !std::isfinite(scale) || scale < 0.25 || scale > 4.0) return false;
  return send(makeResizeMessage(width, height, static_cast<float>(scale)));
}

bool ClientConnection::sendKey(quint32 evdevCode, bool pressed) {
  return send(makeKeyMessage(evdevCode, pressed));
}

bool ClientConnection::movePointer(double x, double y) {
  return send(makePointerMotionMessage(x, y));
}

bool ClientConnection::sendPointerButton(quint32 button, bool pressed) {
  return send(makePointerButtonMessage(button, pressed));
}

bool ClientConnection::sendPointerAxis(Axis axis, double value,
                                       std::optional<qint32> discrete,
                                       bool stop) {
  return send(makePointerAxisMessage(axis, value, discrete, stop));
}

bool ClientConnection::requestKeyframe() {
  return send(makeRequestKeyframeMessage());
}

bool ClientConnection::sendClipboardMessage(
    const ProtocolMessage& message, const QList<QByteArray>& payloads) {
  if (!m_transport || !m_transport->isOpen() || m_failed) return false;
  try {
    return m_transport->sendMessage(message, payloads);
  } catch (const std::exception& error) {
    fail(QString::fromUtf8(error.what()));
    return false;
  }
}

bool ClientConnection::offerClipboard(const ClipboardOfferInfo& offer) {
  return m_clipboardTransfers && m_clipboardTransfers->offer(offer);
}

quint32 ClientConnection::fetchClipboard(const ClipboardItem& item, QIODevice* sink) {
  return m_clipboardTransfers ? m_clipboardTransfers->fetch(item, sink) : 0;
}

bool ClientConnection::serveClipboard(quint32 id, QIODevice* source) {
  return m_clipboardTransfers && m_clipboardTransfers->serve(id, source);
}

void ClientConnection::cancelClipboard(quint32 id) {
  if (m_clipboardTransfers) m_clipboardTransfers->cancel(id);
}

void ClientConnection::setClipboardText(QString text) {
  setClipboardContent(std::move(text), {});
}

void ClientConnection::setClipboardContent(QString text, QList<QUrl> urls) {
  const ClipboardFileManifest files = buildClipboardFileManifest(urls);
  if (!urls.isEmpty() && !files.isValid()) {
    emit statusChanged(QStringLiteral("Clipboard files not shared: %1").arg(files.error));
  }
  const bool sameFiles = files.isValid() && files.files.size() == m_localClipboardFiles.files.size() &&
      files.sourcePaths == m_localClipboardFiles.sourcePaths &&
      files.roots == m_localClipboardFiles.roots &&
      std::equal(files.files.cbegin(), files.files.cend(),
                 m_localClipboardFiles.files.cbegin(),
                 [](const ClipboardFile& left, const ClipboardFile& right) {
                   return left.path == right.path && left.size == right.size &&
                          left.directory == right.directory;
                 });
  if (text == m_clipboardText && sameFiles) return;
  discardRemoteClipboardFiles();
  m_localClipboardUrls = urls;
  m_clipboardText = urls.isEmpty() ? std::move(text) : QString();
  m_localClipboardFiles = files.isValid() ? files : ClipboardFileManifest{};
  if (m_gotHello) {
    if (!m_localClipboardFiles.files.isEmpty()) publishClipboardFiles(urls);
    else publishClipboardText();
  }
}

void ClientConnection::publishClipboardText() {
  if (!m_gotHello || !m_clipboardTransfers) return;
  ClipboardOfferInfo offer;
  offer.serial = ++m_clipboardSerial;
  if (offer.serial == 0) offer.serial = ++m_clipboardSerial;
  offer.mimeTypes = {QStringLiteral("text/plain;charset=utf-8"),
                     QStringLiteral("text/plain")};
  static_cast<void>(m_clipboardTransfers->offer(offer));
}

void ClientConnection::publishClipboardFiles(const QList<QUrl>& urls) {
  if (!m_gotHello || !m_clipboardTransfers) return;
  m_localClipboardFiles = buildClipboardFileManifest(urls);
  if (!m_localClipboardFiles.isValid()) {
    m_localClipboardFiles = {};
    publishClipboardText();
    return;
  }
  ClipboardOfferInfo offer;
  offer.serial = ++m_clipboardSerial;
  if (offer.serial == 0) offer.serial = ++m_clipboardSerial;
  offer.mimeTypes = {QStringLiteral("text/uri-list")};
  offer.files = m_localClipboardFiles.files;
  static_cast<void>(m_clipboardTransfers->offer(offer));
}

void ClientConnection::fetchClipboardFiles(const ClipboardOfferInfo& offer) {
  if (!m_clipboardTransfers) return;
  discardRemoteClipboardFiles();
  m_remoteClipboardRoots.clear();
  m_remoteClipboardDirectory = std::make_unique<QTemporaryDir>(
      QDir::temp().filePath(QStringLiteral("gliff-clipboard-XXXXXX")));
  if (!m_remoteClipboardDirectory->isValid()) {
    m_remoteClipboardDirectory.reset();
    return;
  }
  m_remoteClipboardDirectory->setAutoRemove(false);

  QSet<QString> rootNames;
  for (const auto& file : offer.files) {
    const QString destination = clipboardFilePath(m_remoteClipboardDirectory->path(), file.path);
    if (destination.isEmpty()) {
      discardRemoteClipboardFiles();
      return;
    }
    const QString rootName = file.path.section(QLatin1Char('/'), 0, 0);
    if (!rootNames.contains(rootName)) {
      rootNames.insert(rootName);
      m_remoteClipboardRoots.append(rootName);
    }
    if (file.directory) {
      if (!QDir().mkpath(destination)) {
        discardRemoteClipboardFiles();
        return;
      }
    } else {
      ++m_remoteClipboardFilesRemaining;
    }
  }

  if (m_remoteClipboardFilesRemaining == 0) {
    emit clipboardFilesReceived(m_remoteClipboardDirectory->path(), m_remoteClipboardRoots);
    m_remoteClipboardDirectory->setAutoRemove(false);
    m_remoteClipboardDirectory.reset();
    m_remoteClipboardRoots.clear();
    return;
  }
  for (qsizetype index = 0; index < offer.files.size(); ++index) {
    const auto& file = offer.files.at(index);
    if (file.directory) continue;
    const QString destination = clipboardFilePath(m_remoteClipboardDirectory->path(), file.path);
    if (!QDir().mkpath(QFileInfo(destination).absolutePath())) {
      discardRemoteClipboardFiles();
      return;
    }
    auto sink = std::make_unique<QFile>(destination);
    if (!sink->open(QIODevice::WriteOnly)) {
      discardRemoteClipboardFiles();
      return;
    }
    auto* sinkDevice = sink.get();
    const quint32 id = m_clipboardTransfers->fetch(
        ClipboardItem{ClipboardItem::Type::File, {}, static_cast<quint32>(index)},
        sinkDevice);
    if (id == 0) {
      discardRemoteClipboardFiles();
      return;
    }
    m_clipboardSinks.emplace(id, std::move(sink));
    m_clipboardFileSinkPaths.emplace(id, destination);
  }
}

void ClientConnection::discardRemoteClipboardFiles() {
  QList<quint32> ids;
  ids.reserve(static_cast<qsizetype>(m_clipboardFileSinkPaths.size()));
  for (const auto& [id, _] : m_clipboardFileSinkPaths) ids.append(id);
  for (const quint32 id : ids) m_clipboardSinks.erase(id);
  m_clipboardFileSinkPaths.clear();
  if (m_remoteClipboardDirectory) {
    static_cast<void>(QDir(m_remoteClipboardDirectory->path()).removeRecursively());
    m_remoteClipboardDirectory.reset();
  }
  m_remoteClipboardRoots.clear();
  m_remoteClipboardFilesRemaining = 0;
  for (const quint32 id : ids) {
    if (m_clipboardTransfers) m_clipboardTransfers->cancel(id);
  }
}

void ClientConnection::sendHello() {
  ClientHello hello;
  hello.version = kProtocolVersion;
  hello.keymap = m_keymap;
  hello.caps.codecs = {Codec::H264};
  hello.caps.maxWidth = 1920;
  hello.caps.maxHeight = 1080;
  hello.caps.chroma = {ChromaMode::Dual420, ChromaMode::Single420};
  if (!send(makeClientHello(hello))) {
    fail(QStringLiteral("could not start the Gliff protocol handshake"));
  }
}

void ClientConnection::receiveMessage(ProtocolMessage message,
                                      quint32 payloadLength) {
  try {
    if (!m_gotHello) {
      const auto ack = parseServerHelloAck(message);
      if (!ack) {
        if (const auto control = parseServerControl(message)) {
          if (const auto* error = std::get_if<ServerErrorInput>(&*control)) {
            throw std::runtime_error(error->text.toStdString());
          }
          if (const auto* ping = std::get_if<ServerPingInput>(&*control)) {
            if (!send(makeClientPongMessage(ping->timestamp))) {
              throw std::runtime_error("could not answer the server ping");
            }
            return;
          }
        }
        throw std::runtime_error("expected a Gliff server hello acknowledgement");
      }
      if (ack->version != kProtocolVersion) {
        throw std::runtime_error(versionMismatch(kProtocolVersion, ack->version).toStdString());
      }
      m_headless = ack->session.headless;
      m_gotHello = true;
      emit connected(*ack);
      emit statusChanged(QStringLiteral("Connected; waiting for video"));
      return;
    }

    if (const auto control = parseServerControl(message)) {
      if (const auto* ping = std::get_if<ServerPingInput>(&*control)) {
        if (!send(makeClientPongMessage(ping->timestamp))) {
          throw std::runtime_error("could not answer the server ping");
        }
      } else if (const auto* error = std::get_if<ServerErrorInput>(&*control)) {
        throw std::runtime_error(error->text.toStdString());
      }
      return;
    }

    if (const auto clipboard =
            parseClipboardMessage(MessageDirection::Server, message)) {
      if (payloadLength != 0 &&
          !std::holds_alternative<ClipboardDataInfo>(*clipboard)) {
        throw std::runtime_error("unexpected Gliff clipboard payload");
      }
      m_pendingClipboardPayload = payloadLength != 0;
      emit clipboardMessageReceived(*clipboard);
      return;
    }

    if (const auto config = parseServerStreamConfig(message)) {
      if (payloadLength != 0 || config->codec != Codec::H264 ||
          (config->chroma != ChromaMode::Dual420 &&
           config->chroma != ChromaMode::Single420)) {
        throw std::runtime_error("server selected an unsupported video stream");
      }
      const bool decoderChanged = !m_stream || m_stream->codec != config->codec ||
          m_stream->chroma != config->chroma || m_stream->width != config->width ||
          m_stream->height != config->height;
      if (decoderChanged) {
        m_decoder = std::make_unique<SoftwareDecoder>(config->width, config->height,
                                                       config->chroma);
      }
      m_stream = *config;
      emit streamConfigured(*config);
      emit statusChanged(QStringLiteral("Receiving video"));
      return;
    }

    if (const auto frame = parseServerVideoFrame(message)) {
      if (!m_decoder || m_pendingFrame || m_pendingCursorShape ||
          static_cast<quint64>(payloadLength) !=
              static_cast<quint64>(frame->dataLength) + frame->auxiliaryLength ||
          frame->dataLength == 0) {
        throw std::runtime_error("invalid or unexpected Gliff video payload");
      }
      m_pendingFrame = *frame;
      m_pendingPayload.clear();
      m_pendingPayload.reserve(static_cast<qsizetype>(payloadLength));
      if (payloadLength == 0) decodePendingFrame();
      return;
    }

    if (const auto shape = parseServerCursorShape(message)) {
      const quint64 expectedBytes = static_cast<quint64>(shape->width) *
                                    shape->height * 4U;
      if (m_pendingFrame || m_pendingCursorShape || shape->width == 0 ||
          shape->height == 0 || shape->width > 1024 || shape->height > 1024 ||
          expectedBytes > 4U * 1024U * 1024U ||
          expectedBytes != shape->argbLength || payloadLength != shape->argbLength ||
          shape->hotX < 0 || shape->hotY < 0 ||
          static_cast<quint32>(shape->hotX) >= shape->width ||
          static_cast<quint32>(shape->hotY) >= shape->height) {
        throw std::runtime_error("invalid or unexpected Gliff cursor image");
      }
      m_pendingCursorShape = *shape;
      m_pendingPayload.clear();
      m_pendingPayload.reserve(static_cast<qsizetype>(shape->argbLength));
      return;
    }

    if (const auto position = parseServerCursorPosition(message)) {
      if (payloadLength != 0) {
        throw std::runtime_error("Gliff cursor position includes an unexpected payload");
      }
      emit cursorPositionChanged(position->x, position->y, position->shapeId,
                                 position->visible);
    }
  } catch (const std::exception& error) {
    fail(QString::fromUtf8(error.what()));
  }
}

void ClientConnection::receivePayload(QByteArray bytes,
                                      quint32 payloadBytesRemaining) {
  if (m_pendingClipboardPayload) {
    emit clipboardPayloadReceived(std::move(bytes), payloadBytesRemaining);
    if (payloadBytesRemaining == 0) m_pendingClipboardPayload = false;
    return;
  }
  if (!m_pendingFrame && !m_pendingCursorShape) return;
  if (bytes.size() > std::numeric_limits<qsizetype>::max() - m_pendingPayload.size()) {
    fail(QStringLiteral("Gliff video payload exceeds the client size limit"));
    return;
  }
  m_pendingPayload.append(bytes);
  if (payloadBytesRemaining == 0) {
    if (m_pendingCursorShape) {
      const auto shape = *m_pendingCursorShape;
      if (m_pendingPayload.size() != static_cast<qsizetype>(shape.argbLength)) {
        fail(QStringLiteral("Gliff cursor image ended at an unexpected size"));
        return;
      }
      emit cursorShapeReady(shape.id, shape.width, shape.height, shape.hotX,
                            shape.hotY, m_pendingPayload);
      m_pendingCursorShape.reset();
      m_pendingPayload.clear();
    } else {
      decodePendingFrame();
    }
  }
}

void ClientConnection::decodePendingFrame() {
  if (!m_pendingFrame || !m_decoder) return;
  const VideoFrameInfo info = *m_pendingFrame;
  if (m_pendingPayload.size() !=
      static_cast<qsizetype>(info.dataLength) + info.auxiliaryLength) {
    fail(QStringLiteral("Gliff video payload ended at an unexpected size"));
    return;
  }
  const QByteArrayView bytes(m_pendingPayload);
  const auto main = bytes.first(static_cast<qsizetype>(info.dataLength));
  const auto auxiliary = bytes.sliced(static_cast<qsizetype>(info.dataLength),
                                      static_cast<qsizetype>(info.auxiliaryLength));
  try {
    const auto decoded = m_decoder->decode(main, auxiliary);
    if (!send(makeFrameAckMessage(info.frameId,
                                  static_cast<quint64>(m_clock.elapsed())))) {
      fail(QStringLiteral("could not acknowledge the decoded Gliff frame"));
      return;
    }
    if (decoded) emit frameReady(*decoded, info);
  } catch (const std::exception& error) {
    emit statusChanged(QStringLiteral("Video decode failed; requesting a keyframe"));
    if (!send(makeRequestKeyframeMessage())) {
      fail(QString::fromUtf8(error.what()));
      return;
    }
  }
  m_pendingFrame.reset();
  m_pendingPayload.clear();
}

bool ClientConnection::send(const ProtocolMessage& message) {
  if (!m_transport || !m_transport->isOpen() || m_failed) return false;
  try {
    return m_transport->sendMessage(message);
  } catch (const std::exception& error) {
    fail(QString::fromUtf8(error.what()));
    return false;
  }
}

void ClientConnection::fail(QString message) {
  if (m_failed) return;
  m_failed = true;
  emit failed(message);
  if (m_process && m_process->state() != QProcess::NotRunning) {
    m_process->terminate();
  }
}

}  // namespace gliff
