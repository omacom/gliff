#pragma once

#include <QColor>
#include <QFileSystemWatcher>
#include <QHash>
#include <QObject>
#include <QTimer>
#include <QVariantMap>

class GliffTheme final : public QObject {
  Q_OBJECT
  Q_PROPERTY(QVariantMap colors READ colors NOTIFY changed)
  Q_PROPERTY(bool light READ light NOTIFY changed)

 public:
  explicit GliffTheme(QObject* parent = nullptr);
  [[nodiscard]] QVariantMap colors() const;
  [[nodiscard]] bool light() const { return m_light; }

 signals:
  void changed();

 private:
  void reload();

  QString m_directory;
  QHash<QString, QColor> m_colors;
  bool m_light = false;
  QFileSystemWatcher m_watcher;
  QTimer m_debounce;
};
