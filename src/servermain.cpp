#include "captureworker.h"
#include "clipboardfiles.h"
#include "clientinput.h"
#include "framedconnection.h"
#include "hypripc.h"
#include "serverhandshake.h"
#include "serversession.h"
#include "stdioiodevice.h"

#include <QCommandLineParser>
#include <QBuffer>
#include <QDir>
#include <QClipboard>
#include <QDateTime>
#include <QFile>
#include <QFileInfo>
#include <QGuiApplication>
#include <QMimeData>
#include <QSet>
#include <QTemporaryDir>
#include <QThread>
#include <QUuid>

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <memory>
#include <optional>
#include <stdexcept>
#include <tuple>
#include <unordered_map>
#include <unistd.h>

namespace {

using namespace gliff;

// Queued video bytes beyond which the encoder pauses instead of queueing
// without bound on a slow link (well below StdioDevice's 256 MiB limit).
constexpr qint64 kMaxInflightVideoBytes = 64 * 1024 * 1024;

class StdioServer final : public QObject {
  Q_OBJECT

 public:
  explicit StdioServer(bool lowBandwidth, bool fullChroma,
                       bool headlessOutput, QString requestedOutput,
                       QObject* parent = nullptr)
      : QObject(parent),
        m_lowBandwidth(lowBandwidth),
        m_fullChroma(fullChroma),
        m_headlessOutput(headlessOutput),
        m_requestedOutput(std::move(requestedOutput)),
        m_connection(&m_device, MessageDirection::Client, MessageDirection::Server),
        m_handshake(&m_connection) {
    connect(&m_captureThread, &QThread::finished, this, [this] {
      m_worker = nullptr;
      if (m_pendingResize && !m_disconnecting) {
        const auto [width, height, scale] = *m_pendingResize;
        m_pendingResize.reset();
        try {
          const auto monitor = m_output->resize(width, height, scale);
          m_input->setExtent(logicalDimension(monitor.width, monitor.scale),
                              logicalDimension(monitor.height, monitor.scale));
          sendStreamConfig(monitor.width, monitor.height,
                           static_cast<quint32>(scale * 1000));
          startCapture(monitor.width, monitor.height);
          return;
        } catch (const std::exception& error) {
          std::fprintf(stderr, "gliff-server: resize failed: %s\n", error.what());
        }
      }
      // Never restart capture once shutdown begins (e.g. stdin reached EOF).
      m_pendingResize.reset();
      drainAndQuit();
    });
    connect(&m_handshake, &ServerHandshake::helloReceived, this,
            &StdioServer::prepareSession);
    connect(&m_handshake, &ServerHandshake::failed, this,
            [this](const QString& message) {
              std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
              m_disconnecting = true;
              stopCapture();
            });
    connect(&m_device, &StdioDevice::inputClosed, this, [this] {
      m_disconnecting = true;
      stopCapture();
    });
    connect(&m_device, &StdioDevice::failed, this,
            [this](const QString& message) {
              std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
              m_disconnecting = true;
              stopCapture();
            });
  }

  ~StdioServer() override {
    stopCapture();
    m_captureThread.wait();
    if (!m_clipboardFileSinkPaths.empty()) discardRemoteClipboardFiles();
  }

 private slots:
  void prepareSession() {
    try {
      const auto& hello = *m_handshake.clientHello();
      if (!hello.caps.codecs.contains(Codec::H264)) {
        m_handshake.reportSetupFailure(QStringLiteral("client does not support H.264"));
        return;
      }
      ChromaMode chroma;
      if (m_lowBandwidth && hello.caps.chroma.contains(ChromaMode::Single420)) {
        chroma = ChromaMode::Single420;
      } else if (m_lowBandwidth) {
        m_handshake.reportSetupFailure(
            QStringLiteral("low-bandwidth mode requires client 4:2:0 support"));
        return;
      } else if (m_fullChroma && hello.caps.chroma.contains(ChromaMode::Dual420)) {
        chroma = ChromaMode::Dual420;
      } else if (m_fullChroma) {
        m_handshake.reportSetupFailure(
            QStringLiteral("full-chroma mode requires client dual 4:2:0 support"));
        return;
      } else if (hello.caps.chroma.contains(ChromaMode::Dual420)) {
        chroma = ChromaMode::Dual420;
      } else if (hello.caps.chroma.contains(ChromaMode::Single420)) {
        chroma = ChromaMode::Single420;
      } else {
        m_handshake.reportSetupFailure(QStringLiteral("client has no supported H.264 chroma mode"));
        return;
      }

      const quint32 width = evenDimension(std::clamp(hello.caps.maxWidth, 320U, 1920U));
      const quint32 height = evenDimension(std::clamp(hello.caps.maxHeight, 240U, 1080U));
      m_instance = HyprInstance::discover();
      m_waylandDisplay = m_instance->waylandDisplay();
      HyprMonitor monitor;
      if (m_headlessOutput) {
        const QString outputName = QStringLiteral("gliff-%1-%2")
                                       .arg(QCoreApplication::applicationPid())
                                       .arg(QUuid::createUuid().toString(QUuid::Id128).first(8));
        m_output = std::make_unique<HeadlessOutput>(*m_instance, outputName,
                                                    width, height);
        monitor = m_output->monitor();
      } else {
        const auto monitors = m_instance->monitors();
        auto selected = monitors.cend();
        for (auto it = monitors.cbegin(); it != monitors.cend(); ++it) {
          if (it->disabled || it->width == 0 || it->height == 0) continue;
          if (!m_requestedOutput.isEmpty() && it->name == m_requestedOutput) {
            selected = it;
            break;
          }
          if (m_requestedOutput.isEmpty() && it->focused) selected = it;
        }
        if (selected == monitors.cend()) {
          throw std::runtime_error(
              m_requestedOutput.isEmpty()
                  ? "Hyprland has no focused enabled monitor"
                  : "requested Hyprland monitor does not exist or is disabled");
        }
        monitor = *selected;
      }
      const QString outputName = monitor.name;
      m_input = std::make_unique<ClientInput>(
          outputName, hello.keymap, logicalDimension(monitor.width, monitor.scale),
          logicalDimension(monitor.height, monitor.scale), m_waylandDisplay);
      m_session = std::make_unique<ServerSession>(
          &m_handshake, &m_connection, *m_input, hello.caps, m_headlessOutput);
      connect(m_session.get(), &ServerSession::clipboardOfferChanged, this,
              [this](const ClipboardOfferInfo& offer) { fetchClipboardContents(offer); });
      connect(m_session.get(), &ServerSession::clipboardRequestReceived, this,
              [this](const ClipboardRequestInfo& request) { serveClipboardContent(request); });
      connect(m_session.get(), &ServerSession::clipboardTransferFinished, this,
              [this](quint32 id, bool success, const QString&) {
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
                    setClipboardFiles(m_remoteClipboardDirectory->path(),
                                      m_remoteClipboardRoots);
                    m_remoteClipboardDirectory->setAutoRemove(false);
                    m_remoteClipboardDirectory.reset();
                    m_remoteClipboardRoots.clear();
                  }
                  return;
                }
                if (success) {
                  if (auto* buffer = qobject_cast<QBuffer*>(sink->second.get())) {
                    setClipboardText(QString::fromUtf8(buffer->data()));
                  }
                }
                m_clipboardSinks.erase(sink);
              });
      if (auto* clipboard = QGuiApplication::clipboard()) {
        connect(clipboard, &QClipboard::dataChanged, this,
                &StdioServer::offerClipboardContents);
        offerClipboardContents();
      }
      connect(m_session.get(), &ServerSession::finished, this,
              [this] {
                m_disconnecting = true;
                stopCapture();
              });
      connect(m_session.get(), &ServerSession::failed, this,
              [this](const QString& message) {
                std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
                m_disconnecting = true;
                stopCapture();
              });
      connect(m_session.get(), &ServerSession::resizeRequested, this,
              [this](quint32 width, quint32 height, double scale) {
                if (!m_headlessOutput || !m_output) return;
                m_pendingResize = std::tuple{width, height,
                                             static_cast<float>(scale)};
                stopCapture();
              });
      connect(m_session.get(), &ServerSession::keyframeRequested, this,
              [this] {
                if (m_worker) m_worker->requestKeyframe();
              });

      const auto scaleMilli = static_cast<quint32>(monitor.scale * 1000.0F);
      const OutputInfo output{outputName, monitor.width, monitor.height, scaleMilli};
      if (!m_handshake.acknowledge(
              SessionInfo{m_headlessOutput, outputName}, {output})) return;

      m_outputName = outputName;
      m_chroma = chroma;
      sendStreamConfig(monitor.width, monitor.height, scaleMilli);
      startCapture(monitor.width, monitor.height);
    } catch (const std::exception& error) {
      m_handshake.reportSetupFailure(QString::fromUtf8(error.what()));
    }
  }

 private:
  void offerClipboardContents() {
    if (!m_session) return;
    auto* clipboard = QGuiApplication::clipboard();
    if (!clipboard) return;
    const QMimeData* mimeData = clipboard->mimeData();
    const QList<QUrl> urls = mimeData ? mimeData->urls() : QList<QUrl>{};
    if (!urls.isEmpty() && urls == m_localClipboardUrls) return;
    discardRemoteClipboardFiles();
    if (!urls.isEmpty()) {
      auto manifest = buildClipboardFileManifest(urls);
      if (manifest.isValid() && !manifest.files.isEmpty()) {
        m_localClipboardText.clear();
        m_localClipboardUrls = urls;
        m_localClipboardFiles = std::move(manifest);
        m_clipboardOfferInitialized = true;
        ClipboardOfferInfo offer;
        offer.serial = ++m_clipboardSerial;
        if (offer.serial == 0) offer.serial = ++m_clipboardSerial;
        offer.mimeTypes = {QStringLiteral("text/uri-list")};
        offer.files = m_localClipboardFiles.files;
        static_cast<void>(m_session->offerClipboard(offer));
        return;
      }
      if (!manifest.isValid()) {
        std::fprintf(stderr, "gliff-server: clipboard files not shared: %s\n",
                     qPrintable(manifest.error));
      }
    }
    const QString text = clipboard->text();
    if (m_clipboardOfferInitialized && text == m_localClipboardText && urls.isEmpty()) return;
    m_localClipboardText = text;
    m_localClipboardUrls.clear();
    m_localClipboardFiles = {};
    m_clipboardOfferInitialized = true;
    ClipboardOfferInfo offer;
    offer.serial = ++m_clipboardSerial;
    if (offer.serial == 0) offer.serial = ++m_clipboardSerial;
    offer.mimeTypes = {QStringLiteral("text/plain;charset=utf-8"),
                       QStringLiteral("text/plain")};
    static_cast<void>(m_session->offerClipboard(offer));
  }

  void setClipboardText(const QString& text) {
    m_localClipboardText = text;
    m_localClipboardUrls.clear();
    m_localClipboardFiles = {};
    discardRemoteClipboardFiles();
    if (auto* clipboard = QGuiApplication::clipboard();
        clipboard && clipboard->text() != text) {
      clipboard->setText(text, QClipboard::Clipboard);
    }
  }

  void setClipboardFiles(const QString& root, const QStringList& roots) {
    QList<QUrl> urls;
    urls.reserve(roots.size());
    for (const QString& name : roots) urls.append(QUrl::fromLocalFile(QDir(root).filePath(name)));
    m_localClipboardText.clear();
    m_localClipboardUrls = urls;
    m_clipboardOfferInitialized = true;
    auto* data = new QMimeData;
    data->setUrls(urls);
    if (auto* clipboard = QGuiApplication::clipboard()) {
      clipboard->setMimeData(data, QClipboard::Clipboard);
    } else {
      delete data;
    }
  }

  void serveClipboardContent(const ClipboardRequestInfo& request) {
    if (!m_session) return;
    std::unique_ptr<QIODevice> source;
    if (request.item.type == ClipboardItem::Type::Mime &&
        (request.item.mime == QStringLiteral("text/plain;charset=utf-8") ||
         request.item.mime == QStringLiteral("text/plain"))) {
      auto textSource = std::make_unique<QBuffer>();
      textSource->setData(m_localClipboardText.toUtf8());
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
      if (m_session) m_session->cancelClipboard(request.id);
      return;
    }
    auto* sourceDevice = source.get();
    m_clipboardSources.emplace(request.id, std::move(source));
    if (!m_session->serveClipboard(request.id, sourceDevice)) {
      m_clipboardSources.erase(request.id);
    }
  }

  void fetchClipboardContents(const ClipboardOfferInfo& offer) {
    if (!m_session) return;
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
        const quint32 id = m_session->fetchClipboard(
            ClipboardItem{ClipboardItem::Type::Mime, mime, 0}, sinkDevice);
        if (id != 0) m_clipboardSinks.emplace(id, std::move(sink));
      }
    }
    if (!offer.files.isEmpty()) fetchClipboardFiles(offer);
  }

  void fetchClipboardFiles(const ClipboardOfferInfo& offer) {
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
      setClipboardFiles(m_remoteClipboardDirectory->path(), m_remoteClipboardRoots);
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
      const quint32 id = m_session->fetchClipboard(
          ClipboardItem{ClipboardItem::Type::File, {}, static_cast<quint32>(index)}, sinkDevice);
      if (id == 0) {
        discardRemoteClipboardFiles();
        return;
      }
      m_clipboardSinks.emplace(id, std::move(sink));
      m_clipboardFileSinkPaths.emplace(id, destination);
    }
  }

  void discardRemoteClipboardFiles() {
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
      if (m_session) m_session->cancelClipboard(id);
    }
  }

  static quint32 evenDimension(quint32 value) { return value & ~quint32{1}; }

  static quint32 logicalDimension(quint32 physical, float scale) {
    if (!std::isfinite(scale) || scale <= 0.0F) {
      throw std::runtime_error("Hyprland returned an invalid output scale");
    }
    return std::max(1U, static_cast<quint32>(std::lround(physical / scale)));
  }

  void sendStreamConfig(quint32 width, quint32 height, quint32 scaleMilli) {
    StreamConfig config;
    config.codec = Codec::H264;
    config.chroma = m_chroma;
    config.pipeline = VideoPipeline::Cpu;
    config.width = width;
    config.height = height;
    config.scaleMilli = scaleMilli;
    config.viewWidth = width;
    config.viewHeight = height;
    config.fpsCap = 30;
    if (!m_connection.sendMessage(makeServerStreamConfigMessage(config))) {
      throw std::runtime_error("could not send Gliff stream configuration");
    }
  }

  void startCapture(quint32 width, quint32 height) {
      auto* worker = new CaptureWorker(
          m_outputName, m_waylandDisplay,
          SoftwareEncoderSettings{width, height,
                                  m_lowBandwidth ? 2'000'000U : 8'000'000U,
                                  30},
          m_chroma);
      worker->setOutputSpaceProbe([this] {
        return m_device.inflightBytes() <= kMaxInflightVideoBytes;
      });
      worker->moveToThread(&m_captureThread);
      connect(&m_captureThread, &QThread::started, worker, &CaptureWorker::run);
      connect(worker, &CaptureWorker::frameEncoded, this,
              [this](quint64 frameId, quint64 pts, EncodedVideoFrame frame) {
                if (m_session && !m_session->sendVideoFrame(frameId, pts, frame)) {
                  stopCapture();
                }
              }, Qt::BlockingQueuedConnection);
      connect(worker, &CaptureWorker::failed, this, [this](const QString& message) {
        std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
        stopCapture();
      }, Qt::QueuedConnection);
      connect(worker, &CaptureWorker::finished, &m_captureThread,
              &QThread::quit);
      connect(&m_captureThread, &QThread::finished, worker, &QObject::deleteLater);
      m_worker = worker;
      m_captureThread.start();
  }

  void stopCapture() {
    if (m_worker) m_worker->requestStop();
    if (!m_captureThread.isRunning()) drainAndQuit();
  }

  // Flush any queued protocol bytes (e.g. a handshake error) before the event
  // loop exits, so clients see the message instead of a bare connection close.
  void drainAndQuit() {
    static_cast<void>(m_device.waitForDrained(2000));
    QCoreApplication::quit();
  }

  StdioDevice m_device;
  bool m_lowBandwidth = false;
  bool m_fullChroma = false;
  bool m_headlessOutput = false;
  QString m_requestedOutput;
  FramedConnection m_connection;
  ServerHandshake m_handshake;
  std::optional<HyprInstance> m_instance;
  std::unique_ptr<HeadlessOutput> m_output;
  std::unique_ptr<ClientInput> m_input;
  std::unique_ptr<ServerSession> m_session;
  std::unordered_map<quint32, std::unique_ptr<QIODevice>> m_clipboardSources;
  std::unordered_map<quint32, std::unique_ptr<QIODevice>> m_clipboardSinks;
  std::unordered_map<quint32, QString> m_clipboardFileSinkPaths;
  std::unique_ptr<QTemporaryDir> m_remoteClipboardDirectory;
  QStringList m_remoteClipboardRoots;
  ClipboardFileManifest m_localClipboardFiles;
  QList<QUrl> m_localClipboardUrls;
  quint32 m_remoteClipboardFilesRemaining = 0;
  QString m_localClipboardText;
  quint32 m_clipboardSerial = 0;
  bool m_clipboardOfferInitialized = false;
  QString m_outputName;
  QString m_waylandDisplay;
  ChromaMode m_chroma = ChromaMode::Single420;
  std::optional<std::tuple<quint32, quint32, float>> m_pendingResize;
  bool m_disconnecting = false;
  QThread m_captureThread;
  CaptureWorker* m_worker = nullptr;
};

}  // namespace

int main(int argc, char* argv[]) {
  qputenv("QT_QPA_PLATFORMTHEME", "generic");
  QGuiApplication app(argc, argv);
  QGuiApplication::setApplicationName(QStringLiteral("gliff-server"));
  QGuiApplication::setApplicationVersion(QStringLiteral("0.1.0"));

  QCommandLineParser parser;
  parser.setApplicationDescription(QStringLiteral("Headless H.264 server for Gliff"));
  parser.addHelpOption();
  parser.addVersionOption();
  const QCommandLineOption stdioOption(QStringLiteral("stdio"),
                                       QStringLiteral("Use stdin/stdout for the protocol (SSH mode)"));
  const QCommandLineOption lowBandwidthOption(
      QStringLiteral("low-bandwidth"),
      QStringLiteral("Use single-stream 4:2:0 with a reduced video bitrate"));
  const QCommandLineOption fullChromaOption(
      QStringLiteral("full-chroma"),
      QStringLiteral("Require dual-stream 4:2:0 for full-resolution color"));
  const QCommandLineOption headlessOption(
      QStringLiteral("headless"),
      QStringLiteral("Create a private output that follows the client's size"));
  const QCommandLineOption outputOption(
      QStringLiteral("output"),
      QStringLiteral("Mirror this Hyprland output (default: focused output)"),
      QStringLiteral("name"));
  parser.addOption(stdioOption);
  parser.addOption(lowBandwidthOption);
  parser.addOption(fullChromaOption);
  parser.addOption(headlessOption);
  parser.addOption(outputOption);
  parser.process(app);
  if (!parser.isSet(stdioOption)) {
    std::fprintf(stderr, "gliff-server: currently only --stdio mode is supported\n");
    return 2;
  }
  if (isatty(STDOUT_FILENO)) {
    std::fprintf(stderr, "gliff-server: protocol stdout must not be a terminal\n");
    return 2;
  }

  try {
    if (parser.isSet(lowBandwidthOption) && parser.isSet(fullChromaOption)) {
      std::fprintf(stderr,
                   "gliff-server: --low-bandwidth and --full-chroma are mutually exclusive\n");
      return 2;
    }
    if (parser.isSet(headlessOption) && parser.isSet(outputOption)) {
      std::fprintf(stderr,
                   "gliff-server: --headless and --output are mutually exclusive\n");
      return 2;
    }
    QString requestedOutput = parser.value(outputOption);
    if (requestedOutput.compare(QStringLiteral("auto"), Qt::CaseInsensitive) == 0) {
      requestedOutput.clear();
    }
    StdioServer server(parser.isSet(lowBandwidthOption),
                       parser.isSet(fullChromaOption),
                       parser.isSet(headlessOption), std::move(requestedOutput));
    return app.exec();
  } catch (const std::exception& error) {
    std::fprintf(stderr, "gliff-server: %s\n", error.what());
    return 1;
  }
}

#include "servermain.moc"
