#pragma once

#include <QJsonArray>
#include <QJsonObject>
#include <QLocalSocket>
#include <QObject>
#include <QString>
#include <QStringList>

#include <functional>
#include <optional>
#include <tuple>
#include <vector>

namespace gliff {

struct HyprMonitor {
  qint64 id = 0;
  QString name;
  QString description;
  quint32 width = 0;
  quint32 height = 0;
  double refreshRate = 0;
  qint32 x = 0;
  qint32 y = 0;
  float scale = 1;
  qint32 transform = 0;
  bool focused = false;
  bool disabled = false;
  bool dpmsStatus = true;
};

struct HyprOptionValue {
  QString option;
  bool set = false;
  std::optional<qint64> integer;
  std::optional<double> real;
  std::optional<QString> string;
  std::optional<bool> boolean;

  [[nodiscard]] std::optional<bool> asBool() const;
};

class HyprInstance final {
 public:
  static HyprInstance discover(std::optional<QString> explicitSignature = std::nullopt);
  static HyprInstance discoverIn(const QString& runtimeDirectory,
                                 std::optional<QString> explicitSignature = std::nullopt);

  [[nodiscard]] QString signature() const;
  [[nodiscard]] QString socketPath() const;
  [[nodiscard]] QString eventSocketPath() const;
  [[nodiscard]] QString waylandDisplay() const;
  [[nodiscard]] QString request(const QString& command) const;
  void dispatch(const QString& command) const;
  [[nodiscard]] QJsonValue requestJson(const QString& command) const;
  [[nodiscard]] QList<HyprMonitor> monitors() const;
  [[nodiscard]] HyprOptionValue getOption(const QString& name) const;
  void createHeadlessOutput(const QString& name) const;
  void removeOutput(const QString& name) const;
  void setDpms(const QString& monitor, bool on) const;
  void setDpmsIf(const QString& monitor, bool on,
                 const std::function<bool()>& allowed) const;
  void setMonitorMode(const QString& name, quint32 width, quint32 height,
                      quint32 refreshHz, float scale) const;

 private:
  HyprInstance(QString signature, QString directory);
  void dispatchWithLuaFallback(const QString& legacy, const QString& lua,
                               const std::function<bool()>& allowed) const;

  QString m_signature;
  QString m_directory;
};

class HyprEventWatcher final : public QObject {
  Q_OBJECT

 public:
  explicit HyprEventWatcher(const HyprInstance& instance, QObject* parent = nullptr);
  void start();
  void stop();
  [[nodiscard]] bool isConnected() const;

 signals:
  void eventReceived(QString name, QString payload);
  void connected();
  void disconnected();
  void errorOccurred(QString message);

 private slots:
  void readEvents();
  void scheduleReconnect();

 private:
  void connectToEvents();

  QString m_socketPath;
  QLocalSocket* m_socket = nullptr;
  QByteArray m_pending;
  bool m_started = false;
  bool m_reconnectScheduled = false;
};

// Owns a Hyprland headless output for the lifetime of a Gliff session.
// Construct and resize it from a worker thread; these operations wait for IPC.
class HeadlessOutput final {
 public:
  HeadlessOutput(const HyprInstance& instance, QString name, quint32 width,
                 quint32 height, float scale = 1.0F,
                 int timeoutMs = 10000);
  ~HeadlessOutput();

  HeadlessOutput(const HeadlessOutput&) = delete;
  HeadlessOutput& operator=(const HeadlessOutput&) = delete;

  [[nodiscard]] QString name() const;
  [[nodiscard]] HyprMonitor monitor() const;
  HyprMonitor resize(quint32 width, quint32 height, float scale);

 private:
  HyprMonitor readMonitor() const;
  HyprMonitor waitForMode(quint32 width, quint32 height);

  HyprInstance m_instance;
  QString m_name;
  HyprMonitor m_monitor;
  bool m_created = false;
};

[[nodiscard]] std::pair<quint32, quint32> cleanMode(quint32 width, quint32 height,
                                                    float scale);
[[nodiscard]] std::pair<quint32, quint32> headlessTarget(quint32 width,
                                                         quint32 height,
                                                         float scale);

}  // namespace gliff
