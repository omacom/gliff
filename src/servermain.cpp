#include "captureworker.h"
#include "clientinput.h"
#include "framedconnection.h"
#include "hypripc.h"
#include "serverhandshake.h"
#include "serversession.h"
#include "stdioiodevice.h"

#include <QCommandLineParser>
#include <QCoreApplication>
#include <QDateTime>
#include <QThread>
#include <QUuid>

#include <algorithm>
#include <cstdio>
#include <memory>
#include <optional>
#include <stdexcept>
#include <tuple>
#include <unistd.h>

namespace {

using namespace gliff;

// Encoded frames are dropped while the SSH pipe holds more than this, so a
// slow link sheds load instead of queueing without bound.
constexpr qint64 kBackpressureBytes = 32 * 1024 * 1024;

class StdioServer final : public QObject {
  Q_OBJECT

 public:
  explicit StdioServer(QObject* parent = nullptr)
      : QObject(parent),
        m_connection(&m_device, MessageDirection::Client, MessageDirection::Server),
        m_handshake(&m_connection) {
    connect(&m_captureThread, &QThread::finished, this, [this] {
      m_worker = nullptr;
      if (m_pendingResize) {
        const auto [width, height, scale] = *m_pendingResize;
        m_pendingResize.reset();
        try {
          const auto monitor = m_output->resize(width, height, scale);
          m_input->setExtent(monitor.width, monitor.height);
          sendStreamConfig(monitor.width, monitor.height,
                           static_cast<quint32>(scale * 1000));
          startCapture(monitor.width, monitor.height);
          return;
        } catch (const std::exception& error) {
          std::fprintf(stderr, "gliff-server: resize failed: %s\n", error.what());
        }
      }
      quitAfterDrain();
    });
    connect(&m_handshake, &ServerHandshake::helloReceived, this,
            &StdioServer::prepareSession);
    connect(&m_handshake, &ServerHandshake::failed, this,
            [this](const QString& message) {
              std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
              stopCapture();
              if (!m_captureThread.isRunning()) quitAfterDrain();
            });
    connect(&m_device, &StdioDevice::inputClosed, this, [this] {
      stopCapture();
      if (!m_captureThread.isRunning()) quitAfterDrain();
    });
    connect(&m_device, &StdioDevice::failed, this,
            [this](const QString& message) {
              std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
              stopCapture();
              if (!m_captureThread.isRunning()) QCoreApplication::quit();
            });
  }

  ~StdioServer() override {
    stopCapture();
    m_captureThread.wait();
  }

 private:
  // The stdio transport writes asynchronously, so quitting the event loop
  // straight away would discard queued responses, most visibly a handshake
  // error. Drain first, then quit.
  void quitAfterDrain() {
    if (m_quitScheduled || m_device.hasFailed()) {
      QCoreApplication::quit();
      return;
    }
    if (m_device.bytesToWrite() == 0) {
      QCoreApplication::quit();
      return;
    }
    m_quitScheduled = true;
    connect(&m_device, &QIODevice::bytesWritten, this, [this](qint64) {
      if (m_device.bytesToWrite() == 0) QCoreApplication::quit();
    });
    m_device.flushNow();
  }

  void requestKeyframeIfPossible() {
    if (m_worker) m_worker->requestKeyframe();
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
      if (hello.caps.chroma.contains(ChromaMode::Dual420)) {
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
      const QString outputName = QStringLiteral("gliff-%1-%2")
                                     .arg(QCoreApplication::applicationPid())
                                     .arg(QUuid::createUuid().toString(QUuid::Id128).first(8));
      m_output = std::make_unique<HeadlessOutput>(*m_instance, outputName,
                                                  width, height);
      const auto monitor = m_output->monitor();
      m_input = std::make_unique<ClientInput>(outputName, hello.keymap,
                                              monitor.width, monitor.height);
      m_session = std::make_unique<ServerSession>(
          &m_handshake, &m_connection, *m_input, hello.caps, true);
      connect(m_session.get(), &ServerSession::keyframeRequested, this,
              &StdioServer::requestKeyframeIfPossible, Qt::QueuedConnection);
      connect(m_session.get(), &ServerSession::finished, this,
              [this] { stopCapture(); });
      connect(m_session.get(), &ServerSession::failed, this,
              [this](const QString& message) {
                std::fprintf(stderr, "gliff-server: %s\n", qPrintable(message));
                stopCapture();
              });
      connect(m_session.get(), &ServerSession::resizeRequested, this,
              [this](quint32 width, quint32 height, double scale) {
                m_pendingResize = std::tuple{width, height,
                                             static_cast<float>(scale)};
                stopCapture();
              });

      const OutputInfo output{outputName, monitor.width, monitor.height, 1000};
      if (!m_handshake.acknowledge(SessionInfo{true, outputName}, {output})) return;

      m_outputName = outputName;
      m_chroma = chroma;
      sendStreamConfig(monitor.width, monitor.height, 1000);
      startCapture(monitor.width, monitor.height);
    } catch (const std::exception& error) {
      m_handshake.reportSetupFailure(QString::fromUtf8(error.what()));
    }
  }

 private:
  static quint32 evenDimension(quint32 value) { return value & ~quint32{1}; }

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
          m_outputName,
          SoftwareEncoderSettings{width, height, 8'000'000, 30}, m_chroma);
      worker->moveToThread(&m_captureThread);
      connect(&m_captureThread, &QThread::started, worker, &CaptureWorker::run);
      connect(worker, &CaptureWorker::frameEncoded, this,
              [this](quint64 frameId, quint64 pts, EncodedVideoFrame frame) {
                // Enqueueing is not delivery: while the transport is
                // saturated, shed load by dropping frames and resync with a
                // keyframe once the link recovers.
                if (m_device.bytesToWrite() > kBackpressureBytes) {
                  m_backpressured = true;
                  return;
                }
                if (m_backpressured) {
                  m_backpressured = false;
                  m_worker->requestKeyframe();
                }
                if (m_session && !m_session->sendVideoFrame(frameId, pts, frame)) {
                  stopCapture();
                }
              }, Qt::QueuedConnection);
      connect(&m_device, &QIODevice::bytesWritten, this, [this](qint64) {
        if (m_backpressured && m_device.bytesToWrite() < kBackpressureBytes / 2) {
          m_backpressured = false;
          requestKeyframeIfPossible();
        }
      });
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
    if (!m_captureThread.isRunning()) QCoreApplication::quit();
  }

  StdioDevice m_device;
  FramedConnection m_connection;
  ServerHandshake m_handshake;
  std::optional<HyprInstance> m_instance;
  std::unique_ptr<HeadlessOutput> m_output;
  std::unique_ptr<ClientInput> m_input;
  std::unique_ptr<ServerSession> m_session;
  QString m_outputName;
  ChromaMode m_chroma = ChromaMode::Single420;
  std::optional<std::tuple<quint32, quint32, float>> m_pendingResize;
  QThread m_captureThread;
  CaptureWorker* m_worker = nullptr;
  bool m_backpressured = false;
  bool m_quitScheduled = false;
};

}  // namespace

int main(int argc, char* argv[]) {
  QCoreApplication app(argc, argv);
  QCoreApplication::setApplicationName(QStringLiteral("gliff-server"));
  QCoreApplication::setApplicationVersion(QStringLiteral("0.1.0"));

  QCommandLineParser parser;
  parser.setApplicationDescription(QStringLiteral("Headless H.264 server for Gliff"));
  parser.addHelpOption();
  parser.addVersionOption();
  const QCommandLineOption stdioOption(QStringLiteral("stdio"),
                                       QStringLiteral("Use stdin/stdout for the protocol (SSH mode)"));
  parser.addOption(stdioOption);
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
    StdioServer server;
    return app.exec();
  } catch (const std::exception& error) {
    std::fprintf(stderr, "gliff-server: %s\n", error.what());
    return 1;
  }
}

#include "servermain.moc"
