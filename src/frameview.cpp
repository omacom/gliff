#include "frameview.h"

#include <QPainter>

namespace gliff {

FrameView::FrameView(QQuickItem* parent) : QQuickPaintedItem(parent) {
  setRenderTarget(QQuickPaintedItem::FramebufferObject);
  setAntialiasing(false);
}

QImage FrameView::frame() const { return m_frame; }

void FrameView::setFrame(const QImage& frame) {
  if (m_frame.cacheKey() == frame.cacheKey()) return;
  m_frame = frame;
  update();
  emit frameChanged();
}

QImage FrameView::cursorImage() const { return m_cursorImage; }
void FrameView::setCursorImage(const QImage& image) {
  if (m_cursorImage.cacheKey() == image.cacheKey()) return;
  m_cursorImage = image;
  update();
  emit cursorChanged();
}
QPoint FrameView::cursorHotspot() const { return m_cursorHotspot; }
void FrameView::setCursorHotspot(QPoint hotspot) {
  if (m_cursorHotspot == hotspot) return;
  m_cursorHotspot = hotspot;
  update();
  emit cursorChanged();
}
QPointF FrameView::cursorPosition() const { return m_cursorPosition; }
void FrameView::setCursorPosition(QPointF position) {
  if (m_cursorPosition == position) return;
  m_cursorPosition = position;
  update();
  emit cursorChanged();
}
bool FrameView::cursorVisible() const { return m_cursorVisible; }
void FrameView::setCursorVisible(bool visible) {
  if (m_cursorVisible == visible) return;
  m_cursorVisible = visible;
  update();
  emit cursorChanged();
}

void FrameView::paint(QPainter* painter) {
  painter->fillRect(boundingRect(), Qt::black);
  if (m_frame.isNull()) return;
  const qreal scale = qMin(width() / m_frame.width(), height() / m_frame.height());
  const QSizeF fitted(m_frame.width() * scale, m_frame.height() * scale);
  const QRectF target((width() - fitted.width()) / 2.0,
                      (height() - fitted.height()) / 2.0,
                      fitted.width(), fitted.height());
  painter->drawImage(target, m_frame);
  if (!m_cursorVisible || m_cursorImage.isNull()) return;
  const QPointF topLeft(target.left() + m_cursorPosition.x() * scale -
                            m_cursorHotspot.x() * scale,
                        target.top() + m_cursorPosition.y() * scale -
                            m_cursorHotspot.y() * scale);
  const QSizeF cursorSize(m_cursorImage.width() * scale,
                          m_cursorImage.height() * scale);
  painter->drawImage(QRectF(topLeft, cursorSize), m_cursorImage);
}

}  // namespace gliff
