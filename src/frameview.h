#pragma once

#include <QImage>
#include <QPoint>
#include <QPointF>
#include <QQuickPaintedItem>

class QPainter;

namespace gliff {

class FrameView : public QQuickPaintedItem {
  Q_OBJECT
  Q_PROPERTY(QImage frame READ frame WRITE setFrame NOTIFY frameChanged)
  Q_PROPERTY(QImage cursorImage READ cursorImage WRITE setCursorImage NOTIFY cursorChanged)
  Q_PROPERTY(QPoint cursorHotspot READ cursorHotspot WRITE setCursorHotspot NOTIFY cursorChanged)
  Q_PROPERTY(QPointF cursorPosition READ cursorPosition WRITE setCursorPosition NOTIFY cursorChanged)
  Q_PROPERTY(bool cursorVisible READ cursorVisible WRITE setCursorVisible NOTIFY cursorChanged)

 public:
  explicit FrameView(QQuickItem* parent = nullptr);
  [[nodiscard]] QImage frame() const;
  void setFrame(const QImage& frame);
  [[nodiscard]] QImage cursorImage() const;
  void setCursorImage(const QImage& image);
  [[nodiscard]] QPoint cursorHotspot() const;
  void setCursorHotspot(QPoint hotspot);
  [[nodiscard]] QPointF cursorPosition() const;
  void setCursorPosition(QPointF position);
  [[nodiscard]] bool cursorVisible() const;
  void setCursorVisible(bool visible);
  void paint(QPainter* painter) override;

 signals:
  void frameChanged();
  void cursorChanged();

 private:
  QImage m_frame;
  QImage m_cursorImage;
  QPoint m_cursorHotspot;
  QPointF m_cursorPosition;
  bool m_cursorVisible = false;
};

}  // namespace gliff
