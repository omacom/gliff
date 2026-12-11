#include "hypripc.h"

#include <QDir>
#include <QElapsedTimer>
#include <QEventLoop>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QLocalSocket>
#include <QRegularExpression>
#include <QStandardPaths>
#include <QThread>
#include <QTimer>

#include <algorithm>
#include <cmath>
#include <limits>
#include <stdexcept>
#include <type_traits>
#include <unistd.h>

namespace gliff {
namespace {

constexpr int kIpcTimeoutMs = 5000;
constexpr qsizetype kMaxResponseBytes = 8 * 1024 * 1024;
constexpr qsizetype kMaxEventLineBytes = 64 * 1024;

QString runtimeDirectory() {
  const QString configured = qEnvironmentVariable("XDG_RUNTIME_DIR");
  if (!configured.isEmpty()) {
    return configured;
  }
  const QString fallback = QStringLiteral("/run/user/%1").arg(static_cast<quint32>(getuid()));
  if (QFileInfo(fallback).isDir()) {
    return fallback;
  }
  throw std::runtime_error("XDG_RUNTIME_DIR is not set and /run/user/<uid> does not exist");
}

bool validIdentifier(const QString& value) {
  static const QRegularExpression allowed(QStringLiteral("^[A-Za-z0-9_.-]+$"));
  return allowed.match(value).hasMatch();
}

bool validOptionName(const QString& value) {
  static const QRegularExpression allowed(QStringLiteral("^[A-Za-z0-9_.:-]+$"));
  return allowed.match(value).hasMatch();
}

void requireIdentifier(const QString& value, const char* label) {
  if (!validIdentifier(value)) {
    throw std::invalid_argument(std::string("invalid Hyprland ") + label);
  }
}

bool waitForConnection(HyprEventWatcher& watcher, int timeoutMs,
                       QString& errorMessage) {
  if (watcher.isConnected()) {
    return true;
  }
  QEventLoop loop;
  QTimer timeout;
  timeout.setSingleShot(true);
  QObject::connect(&watcher, &HyprEventWatcher::connected, &loop,
                   [&loop, &errorMessage] {
                     errorMessage.clear();
                     loop.quit();
                   });
  QObject::connect(&watcher, &HyprEventWatcher::errorOccurred, &loop,
                   [&errorMessage](const QString& message) {
                     errorMessage = message;
                   });
  QObject::connect(&timeout, &QTimer::timeout, &loop, &QEventLoop::quit);
  watcher.start();
  timeout.start(timeoutMs);
  if (!watcher.isConnected() && errorMessage.isEmpty()) {
    loop.exec();
  }
  return watcher.isConnected();
}

bool waitForHeadlessOutput(HyprEventWatcher& watcher, const QString& name,
                           int timeoutMs, QString& errorMessage,
                           const std::function<void()>& trigger) {
  QEventLoop loop;
  QTimer timeout;
  timeout.setSingleShot(true);
  bool found = false;
  const auto eventConnection = QObject::connect(
      &watcher, &HyprEventWatcher::eventReceived, &loop,
      [&loop, &found, &name](const QString& eventName, const QString& payload) {
        if (eventName == QStringLiteral("monitoradded") && payload == name) {
          found = true;
        } else if (eventName == QStringLiteral("monitoraddedv2") &&
                   payload.section(QLatin1Char(','), 1, 1) == name) {
          found = true;
        }
        if (found) {
          loop.quit();
        }
      });
  QObject::connect(&watcher, &HyprEventWatcher::errorOccurred, &loop,
                   [&errorMessage](const QString& message) {
                     errorMessage = message;
                   });
  QObject::connect(&timeout, &QTimer::timeout, &loop, &QEventLoop::quit);
  timeout.start(timeoutMs);
  QTimer::singleShot(0, &loop, [&loop, &errorMessage, &trigger] {
    try {
      trigger();
    } catch (const std::exception& error) {
      errorMessage = QString::fromUtf8(error.what());
      loop.quit();
    }
  });
  loop.exec();
  QObject::disconnect(eventConnection);
  return found;
}

template <typename T>
std::optional<T> optionalNumber(const QJsonObject& object, const QString& key) {
  const auto value = object.value(key);
  if constexpr (std::is_same_v<T, qint64>) {
    if (value.isDouble()) {
      const auto integer = value.toInteger(std::numeric_limits<qint64>::min());
      if (integer != std::numeric_limits<qint64>::min() ||
          value.toDouble() == static_cast<double>(std::numeric_limits<qint64>::min())) {
        return integer;
      }
    }
  } else if (value.isDouble()) {
    return static_cast<T>(value.toDouble());
  }
  return std::nullopt;
}

HyprMonitor parseMonitor(const QJsonValue& value) {
  if (!value.isObject()) {
    throw std::invalid_argument("Hyprland returned a non-object monitor entry");
  }
  const auto object = value.toObject();
  HyprMonitor monitor;
  monitor.id = object.value(QStringLiteral("id")).toInteger();
  monitor.name = object.value(QStringLiteral("name")).toString();
  monitor.description = object.value(QStringLiteral("description")).toString();
  monitor.width = static_cast<quint32>(object.value(QStringLiteral("width")).toInteger());
  monitor.height = static_cast<quint32>(object.value(QStringLiteral("height")).toInteger());
  monitor.refreshRate = object.value(QStringLiteral("refreshRate")).toDouble();
  monitor.x = static_cast<qint32>(object.value(QStringLiteral("x")).toInteger());
  monitor.y = static_cast<qint32>(object.value(QStringLiteral("y")).toInteger());
  monitor.scale = static_cast<float>(object.value(QStringLiteral("scale")).toDouble(1));
  monitor.transform = static_cast<qint32>(object.value(QStringLiteral("transform")).toInteger());
  monitor.focused = object.value(QStringLiteral("focused")).toBool();
  monitor.disabled = object.value(QStringLiteral("disabled")).toBool();
  monitor.dpmsStatus = object.value(QStringLiteral("dpmsStatus")).toBool(true);
  return monitor;
}

}  // namespace

std::optional<bool> HyprOptionValue::asBool() const {
  if (boolean) {
    return boolean;
  }
  if (integer) {
    return *integer != 0;
  }
  return std::nullopt;
}

HyprInstance::HyprInstance(QString signature, QString directory)
    : m_signature(std::move(signature)), m_directory(std::move(directory)) {}

HyprInstance HyprInstance::discover(std::optional<QString> explicitSignature) {
  if (!explicitSignature) {
    const QString environmentSignature = qEnvironmentVariable("HYPRLAND_INSTANCE_SIGNATURE");
    if (!environmentSignature.isEmpty()) {
      explicitSignature = environmentSignature;
    }
  }
  return discoverIn(runtimeDirectory(), std::move(explicitSignature));
}

HyprInstance HyprInstance::discoverIn(const QString& runtimeDirectory,
                                      std::optional<QString> explicitSignature) {
  const QString hyprDirectory = QDir(runtimeDirectory).filePath(QStringLiteral("hypr"));
  if (explicitSignature) {
    if (!validIdentifier(*explicitSignature)) {
      throw std::invalid_argument("invalid Hyprland instance signature");
    }
    const QString directory = QDir(hyprDirectory).filePath(*explicitSignature);
    const QString socket = QDir(directory).filePath(QStringLiteral(".socket.sock"));
    if (!QFileInfo::exists(socket)) {
      throw std::runtime_error(("Hyprland instance " + explicitSignature->toStdString() +
                                " does not exist"));
    }
    return HyprInstance(*explicitSignature, directory);
  }

  QDir dir(hyprDirectory);
  const auto entries = dir.entryInfoList(QDir::Dirs | QDir::NoDotAndDotDot,
                                         QDir::Time | QDir::Reversed);
  for (auto it = entries.crbegin(); it != entries.crend(); ++it) {
    const QString socketPath = QDir(it->absoluteFilePath()).filePath(QStringLiteral(".socket.sock"));
    if (!QFileInfo::exists(socketPath)) {
      continue;
    }
    QLocalSocket socket;
    socket.connectToServer(socketPath);
    if (socket.waitForConnected(50)) {
      socket.disconnectFromServer();
      return HyprInstance(it->fileName(), it->absoluteFilePath());
    }
  }
  throw std::runtime_error(("no Hyprland instance found under " + hyprDirectory.toStdString()));
}

QString HyprInstance::signature() const { return m_signature; }

QString HyprInstance::socketPath() const {
  return QDir(m_directory).filePath(QStringLiteral(".socket.sock"));
}

QString HyprInstance::eventSocketPath() const {
  return QDir(m_directory).filePath(QStringLiteral(".socket2.sock"));
}

QString HyprInstance::waylandDisplay() const {
  const QString lockPath = QDir(m_directory).filePath(QStringLiteral("hyprland.lock"));
  QFile file(lockPath);
  if (!file.open(QIODevice::ReadOnly | QIODevice::Text)) {
    throw std::runtime_error(("cannot read Hyprland lock file " + lockPath.toStdString()));
  }
  const auto lines = QString::fromUtf8(file.readAll()).split(QLatin1Char('\n'));
  if (lines.size() < 2 || lines[1].trimmed().isEmpty()) {
    throw std::runtime_error(("Hyprland lock file has no Wayland socket name: " + lockPath.toStdString()));
  }
  return lines[1].trimmed();
}

QString HyprInstance::request(const QString& command) const {
  QLocalSocket socket;
  socket.connectToServer(socketPath());
  if (!socket.waitForConnected(kIpcTimeoutMs)) {
    throw std::runtime_error(("cannot connect to Hyprland IPC socket " + socketPath().toStdString()));
  }
  const QByteArray requestBytes = command.toUtf8();
  if (socket.write(requestBytes) != requestBytes.size() || !socket.waitForBytesWritten(kIpcTimeoutMs)) {
    throw std::runtime_error("failed to write Hyprland IPC request");
  }
  QByteArray response;
  const auto appendResponse = [&socket, &response] {
    const auto remaining = kMaxResponseBytes + 1 - response.size();
    response += socket.read(remaining);
    if (response.size() > kMaxResponseBytes) {
      throw std::length_error("Hyprland IPC response exceeds 8 MiB");
    }
  };
  QElapsedTimer timer;
  timer.start();
  while (socket.state() != QLocalSocket::UnconnectedState) {
    if (socket.bytesAvailable() > 0) {
      appendResponse();
    }
    if (socket.state() == QLocalSocket::UnconnectedState) {
      break;
    }
    const int remaining = kIpcTimeoutMs - static_cast<int>(timer.elapsed());
    if (remaining <= 0 || !socket.waitForReadyRead(remaining)) {
      if (socket.state() == QLocalSocket::UnconnectedState) {
        break;
      }
      throw std::runtime_error("timed out waiting for Hyprland IPC response");
    }
  }
  if (socket.bytesAvailable() > 0) {
    appendResponse();
  }
  return QString::fromUtf8(response);
}

void HyprInstance::dispatch(const QString& command) const {
  const QString response = request(command).trimmed();
  if (response != QStringLiteral("ok")) {
    throw std::runtime_error(("Hyprland command `" + command.toStdString() +
                              "` failed: " + response.toStdString()));
  }
}

QJsonValue HyprInstance::requestJson(const QString& command) const {
  QJsonParseError error;
  const auto document = QJsonDocument::fromJson(request(QStringLiteral("j/") + command).toUtf8(), &error);
  if (error.error != QJsonParseError::NoError) {
    throw std::runtime_error(("invalid JSON from Hyprland: " + error.errorString().toStdString()));
  }
  return document.isArray() ? QJsonValue(document.array()) : QJsonValue(document.object());
}

QList<HyprMonitor> HyprInstance::monitors() const {
  const auto value = requestJson(QStringLiteral("monitors all"));
  if (!value.isArray()) {
    throw std::invalid_argument("Hyprland monitor response is not an array");
  }
  QList<HyprMonitor> result;
  for (const auto& monitor : value.toArray()) {
    result.push_back(parseMonitor(monitor));
  }
  return result;
}

HyprOptionValue HyprInstance::getOption(const QString& name) const {
  if (!validOptionName(name)) {
    throw std::invalid_argument("invalid Hyprland option name");
  }
  const auto value = requestJson(QStringLiteral("getoption ") + name);
  if (!value.isObject()) {
    throw std::invalid_argument("Hyprland option response is not an object");
  }
  const auto object = value.toObject();
  HyprOptionValue result;
  result.option = object.value(QStringLiteral("option")).toString();
  result.set = object.value(QStringLiteral("set")).toBool();
  result.integer = optionalNumber<qint64>(object, QStringLiteral("int"));
  result.real = optionalNumber<double>(object, QStringLiteral("float"));
  if (object.value(QStringLiteral("str")).isString()) {
    result.string = object.value(QStringLiteral("str")).toString();
  }
  if (object.value(QStringLiteral("bool")).isBool()) {
    result.boolean = object.value(QStringLiteral("bool")).toBool();
  }
  return result;
}

void HyprInstance::createHeadlessOutput(const QString& name) const {
  requireIdentifier(name, "output name");
  dispatch(QStringLiteral("output create headless ") + name);
}

void HyprInstance::removeOutput(const QString& name) const {
  requireIdentifier(name, "output name");
  dispatch(QStringLiteral("output remove ") + name);
}

void HyprInstance::setDpms(const QString& monitor, bool on) const {
  setDpmsIf(monitor, on, [] { return true; });
}

void HyprInstance::setDpmsIf(const QString& monitor, bool on,
                             const std::function<bool()>& allowed) const {
  requireIdentifier(monitor, "monitor name");
  const QString action = on ? QStringLiteral("on") : QStringLiteral("off");
  dispatchWithLuaFallback(QStringLiteral("dpms ") + action + QLatin1Char(' ') + monitor,
                          QStringLiteral("hl.dsp.dpms({ action = \"") + action +
                              QStringLiteral("\", monitor = \"") + monitor + QStringLiteral("\" })"),
                          allowed);
}

void HyprInstance::setMonitorMode(const QString& name, quint32 width, quint32 height,
                                 quint32 refreshHz, float scale) const {
  requireIdentifier(name, "monitor name");
  if (width == 0 || height == 0 || refreshHz == 0 || !std::isfinite(scale) || scale <= 0 || scale > 8) {
    throw std::invalid_argument("invalid monitor mode or scale");
  }
  const QString mode = QStringLiteral("%1x%2@%3").arg(width).arg(height).arg(refreshHz);
  const QString keyword = QStringLiteral("keyword monitor %1,%2,auto,%3").arg(name, mode, QString::number(scale));
  try {
    dispatch(keyword);
  } catch (const std::runtime_error& error) {
    if (!QString::fromUtf8(error.what()).contains(QStringLiteral("non-legacy"))) {
      throw;
    }
    dispatch(QStringLiteral("eval hl.monitor({ output = \"%1\", mode = \"%2\", position = \"auto\", scale = %3 })")
                 .arg(name, mode, QString::number(scale)));
  }
}

void HyprInstance::dispatchWithLuaFallback(const QString& legacy, const QString& lua,
                                           const std::function<bool()>& allowed) const {
  if (!allowed()) {
    return;
  }
  try {
    dispatch(QStringLiteral("dispatch ") + legacy);
  } catch (const std::runtime_error& error) {
    if (!QString::fromUtf8(error.what()).contains(QStringLiteral("lua"))) {
      throw;
    }
    if (allowed()) {
      dispatch(QStringLiteral("dispatch ") + lua);
    }
  }
}

HyprEventWatcher::HyprEventWatcher(const HyprInstance& instance, QObject* parent)
    : QObject(parent), m_socketPath(instance.eventSocketPath()),
      m_socket(new QLocalSocket(this)) {
  connect(m_socket, &QLocalSocket::readyRead, this, &HyprEventWatcher::readEvents);
  connect(m_socket, &QLocalSocket::connected, this, [this] {
    m_pending.clear();
    emit connected();
  });
  connect(m_socket, &QLocalSocket::disconnected, this, [this] {
    emit disconnected();
    scheduleReconnect();
  });
  connect(m_socket, &QLocalSocket::errorOccurred, this, [this](QLocalSocket::LocalSocketError) {
    emit errorOccurred(m_socket->errorString());
    scheduleReconnect();
  });
}

void HyprEventWatcher::start() {
  if (m_started) {
    return;
  }
  m_started = true;
  connectToEvents();
}

void HyprEventWatcher::stop() {
  m_started = false;
  m_pending.clear();
  m_socket->abort();
}

bool HyprEventWatcher::isConnected() const {
  return m_socket->state() == QLocalSocket::ConnectedState;
}

void HyprEventWatcher::readEvents() {
  m_pending += m_socket->readAll();
  while (true) {
    const qsizetype newline = m_pending.indexOf('\n');
    if (newline < 0) {
      if (m_pending.size() > kMaxEventLineBytes) {
        m_pending.clear();
        emit errorOccurred(QStringLiteral("Hyprland event line exceeds 64 KiB"));
        m_socket->abort();
      }
      return;
    }
    if (newline > kMaxEventLineBytes) {
      m_pending.remove(0, newline + 1);
      emit errorOccurred(QStringLiteral("Hyprland event line exceeds 64 KiB"));
      continue;
    }
    const QByteArray line = m_pending.left(newline).trimmed();
    m_pending.remove(0, newline + 1);
    const qsizetype separator = line.indexOf(">>");
    if (separator <= 0) {
      emit errorOccurred(QStringLiteral("Malformed Hyprland event line"));
      continue;
    }
    emit eventReceived(QString::fromUtf8(line.first(separator)),
                       QString::fromUtf8(line.mid(separator + 2)));
  }
}

void HyprEventWatcher::scheduleReconnect() {
  if (!m_started || m_reconnectScheduled ||
      m_socket->state() != QLocalSocket::UnconnectedState) {
    return;
  }
  m_reconnectScheduled = true;
  QTimer::singleShot(1000, this, [this] {
    m_reconnectScheduled = false;
    connectToEvents();
  });
}

void HyprEventWatcher::connectToEvents() {
  if (!m_started || m_socket->state() != QLocalSocket::UnconnectedState) {
    return;
  }
  m_socket->connectToServer(m_socketPath);
}

HeadlessOutput::HeadlessOutput(const HyprInstance& instance, QString name,
                               quint32 width, quint32 height, float scale,
                               int timeoutMs)
    : m_instance(instance), m_name(std::move(name)) {
  requireIdentifier(m_name, "output name");
  if (timeoutMs <= 0) {
    throw std::invalid_argument("headless output timeout must be positive");
  }

  HyprEventWatcher watcher(m_instance);
  QString errorMessage;
  if (!waitForConnection(watcher, timeoutMs, errorMessage)) {
    const QString reason = errorMessage.isEmpty()
                               ? QStringLiteral("timed out connecting to Hyprland events")
                               : errorMessage;
    throw std::runtime_error(reason.toStdString());
  }

  try {
    const bool outputAdded = waitForHeadlessOutput(
        watcher, m_name, timeoutMs, errorMessage, [this] {
          m_instance.createHeadlessOutput(m_name);
          m_created = true;
        });
    if (!outputAdded) {
      const QString reason = errorMessage.isEmpty()
                                 ? QStringLiteral("timed out waiting for headless output %1")
                                       .arg(m_name)
                                 : errorMessage;
      throw std::runtime_error(reason.toStdString());
    }
    const auto target = headlessTarget(width, height, scale);
    m_instance.setMonitorMode(m_name, target.first, target.second, 60, scale);
    m_monitor = waitForMode(target.first, target.second);
  } catch (...) {
    try {
      if (m_created) {
        m_instance.removeOutput(m_name);
      }
    } catch (...) {
    }
    m_created = false;
    throw;
  }
}

HeadlessOutput::~HeadlessOutput() {
  if (!m_created) {
    return;
  }
  try {
    m_instance.removeOutput(m_name);
  } catch (...) {
  }
}

QString HeadlessOutput::name() const { return m_name; }

HyprMonitor HeadlessOutput::monitor() const { return m_monitor; }

HyprMonitor HeadlessOutput::resize(quint32 width, quint32 height, float scale) {
  const auto target = headlessTarget(width, height, scale);
  m_instance.setMonitorMode(m_name, target.first, target.second, 60, scale);
  m_monitor = waitForMode(target.first, target.second);
  return m_monitor;
}

HyprMonitor HeadlessOutput::readMonitor() const {
  const auto allMonitors = m_instance.monitors();
  const auto found = std::find_if(allMonitors.cbegin(), allMonitors.cend(),
                                  [this](const HyprMonitor& monitor) {
                                    return monitor.name == m_name;
                                  });
  if (found == allMonitors.cend()) {
    throw std::runtime_error(("Hyprland has not reported output " +
                              m_name.toStdString()));
  }
  return *found;
}

HyprMonitor HeadlessOutput::waitForMode(quint32 width, quint32 height) {
  // Hyprland's event socket reports monitor additions and removals, but no
  // mode-applied event. Bound this fallback to the compositor's async apply.
  std::optional<HyprMonitor> latest;
  for (int attempt = 0; attempt < 10; ++attempt) {
    QThread::msleep(50);
    latest = readMonitor();
    if (latest->width == width && latest->height == height) {
      return *latest;
    }
  }
  if (!latest || latest->disabled) {
    throw std::runtime_error("Hyprland did not apply a usable headless output mode");
  }
  return *latest;
}

std::pair<quint32, quint32> cleanMode(quint32 width, quint32 height, float scale) {
  if (width == 0 || height == 0 || !std::isfinite(scale) || scale <= 0 || scale > 8) {
    throw std::invalid_argument("invalid dimensions or scale");
  }
  const double value = static_cast<double>(scale);
  quint32 denominator = 0;
  for (quint32 candidate = 1; candidate <= 8; ++candidate) {
    const double numerator = value * static_cast<double>(candidate);
    if (std::abs(numerator - std::round(numerator)) < 1e-4) {
      denominator = candidate;
      break;
    }
  }
  if (denominator == 0) {
    return {width, height};
  }
  const double scaledNumerator = value * denominator;
  if (scaledNumerator > std::numeric_limits<quint32>::max()) {
    throw std::invalid_argument("monitor scale numerator is too large");
  }
  const auto numerator = static_cast<quint32>(std::round(scaledNumerator));
  if (numerator == 0) {
    return {width, height};
  }
  const quint32 step = numerator % 2 == 0 ? numerator : 2 * numerator;
  const auto fit = [step](quint32 dimension) {
    return std::max(dimension - dimension % step, step);
  };
  return {fit(width), fit(height)};
}

std::pair<quint32, quint32> headlessTarget(quint32 width, quint32 height,
                                           float scale) {
  if (width == 0 || height == 0) {
    throw std::invalid_argument("headless output dimensions must be nonzero");
  }
  // Fit the output to the software encoder's hard limits so a large resize
  // cannot start a capture worker that immediately fails.
  constexpr double maxWidth = 3840.0;
  constexpr double maxHeight = 2160.0;
  constexpr double maxPixels = maxWidth * maxHeight;
  const double w = width;
  const double h = height;
  const double fit = std::min({maxWidth / w, maxHeight / h,
                               std::sqrt(maxPixels / (w * h)), 1.0});
  const auto cappedWidth = std::clamp(static_cast<quint32>(w * fit), 320U,
                                      static_cast<quint32>(maxWidth)) & ~1U;
  const auto cappedHeight = std::clamp(static_cast<quint32>(h * fit), 240U,
                                       static_cast<quint32>(maxHeight)) & ~1U;
  return cleanMode(cappedWidth, cappedHeight, scale);
}

}  // namespace gliff
