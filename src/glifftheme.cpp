#include "glifftheme.h"

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QRegularExpression>

#include <utility>

namespace {

const QHash<QString, QColor>& fallbackColors() {
  static const QHash<QString, QColor> colors{
      {"accent", QColor("#FFD60A")}, {"background", QColor("#0e0e10")},
      {"foreground", QColor("#e6e6e9")}, {"dark_background", QColor("#111114")},
      {"muted", QColor("#5c5c66")}, {"red", QColor("#f7768e")},
      {"green", QColor("#9ece6a")}, {"yellow", QColor("#e0af68")},
      {"orange", QColor("#ff9e64")}, {"blue", QColor("#7aa2f7")},
      {"magenta", QColor("#bb9af7")}, {"cyan", QColor("#7dcfff")}};
  return colors;
}

}  // namespace

GliffTheme::GliffTheme(QObject* parent)
    : QObject(parent),
      m_directory(QDir::homePath() + QStringLiteral("/.local/state/omarchy/current")) {
  m_debounce.setSingleShot(true);
  m_debounce.setInterval(80);
  connect(&m_watcher, &QFileSystemWatcher::directoryChanged, this,
          [this] { m_debounce.start(); });
  connect(&m_watcher, &QFileSystemWatcher::fileChanged, this,
          [this] { m_debounce.start(); });
  connect(&m_debounce, &QTimer::timeout, this, &GliffTheme::reload);
  reload();
}

QVariantMap GliffTheme::colors() const {
  QVariantMap result;
  for (auto it = fallbackColors().cbegin(); it != fallbackColors().cend(); ++it) {
    result.insert(it.key(), it.value());
  }
  for (auto it = m_colors.cbegin(); it != m_colors.cend(); ++it) {
    result.insert(it.key(), it.value());
  }
  return result;
}

void GliffTheme::reload() {
  const auto watched = m_watcher.files() + m_watcher.directories();
  if (!watched.isEmpty()) m_watcher.removePaths(watched);

  QString ancestor = m_directory;
  while (!QFileInfo::exists(ancestor) && ancestor != QStringLiteral("/")) {
    ancestor = QFileInfo(ancestor).absolutePath();
  }
  const QStringList candidates{
      ancestor, QFileInfo(ancestor).absolutePath(), m_directory,
      m_directory + QStringLiteral("/theme"),
      m_directory + QStringLiteral("/theme/colors.toml")};
  for (const auto& path : candidates) {
    if (QFileInfo::exists(path) && !m_watcher.files().contains(path) &&
        !m_watcher.directories().contains(path)) {
      m_watcher.addPath(path);
    }
  }

  QHash<QString, QColor> colors;
  QHash<QString, QString> modes;
  QFile file(m_directory + QStringLiteral("/theme/colors.toml"));
  static const QRegularExpression entry(
      R"re(^\s*([a-z0-9_]+)\s*=\s*(["']?)(#[0-9a-fA-F]{6}|light|dark)\2\s*(#.*)?$)re");
  if (file.open(QIODevice::ReadOnly)) {
    while (!file.atEnd()) {
      const auto match = entry.match(QString::fromUtf8(file.readLine()).trimmed());
      if (!match.hasMatch()) continue;
      const QString key = match.captured(1);
      const QString value = match.captured(3);
      if (value.startsWith(QLatin1Char('#'))) {
        colors.insert(key, QColor(value));
      } else {
        modes.insert(key, value);
      }
    }
  }

  const QList<QStringList> aliases{
      {"background", "bg", "color0"}, {"foreground", "fg", "color7"},
      {"red", "color1"}, {"green", "color2"}, {"yellow", "color3"},
      {"blue", "color4"}, {"magenta", "color5", "purple"},
      {"cyan", "color6"}, {"muted", "color8", "dark_foreground"},
      {"orange", "yellow"}};
  for (const auto& names : aliases) {
    for (qsizetype i = 1; i < names.size(); ++i) {
      if (!colors.contains(names.first()) && colors.contains(names.at(i))) {
        colors.insert(names.first(), colors.value(names.at(i)));
      }
    }
  }

  QString mode = modes.value(QStringLiteral("mode"),
                             modes.value(QStringLiteral("theme_type")));
  if (mode.isEmpty() && QFileInfo::exists(
                            QFileInfo(file.fileName()).absolutePath() +
                            QStringLiteral("/light.mode"))) {
    mode = QStringLiteral("light");
  }
  if (mode.isEmpty() && colors.contains(QStringLiteral("background"))) {
    const QColor bg = colors.value(QStringLiteral("background"));
    mode = bg.red() + bg.green() + bg.blue() > 382 ? QStringLiteral("light")
                                                   : QStringLiteral("dark");
  }
  const bool light = !colors.isEmpty() && mode == QStringLiteral("light");
  if (colors != m_colors || light != m_light) {
    m_colors = std::move(colors);
    m_light = light;
    emit changed();
  }
}
