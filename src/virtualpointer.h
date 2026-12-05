#pragma once

#include <QString>
#include <QtGlobal>

#include <memory>
#include <optional>

namespace gliff {

enum class PointerAxis { Vertical, Horizontal };

// Sends absolute pointer, button, and scroll input through wlr virtual pointer.
class VirtualPointer final {
 public:
  explicit VirtualPointer(const QString& output, quint32 width = 1,
                          quint32 height = 1);
  ~VirtualPointer();

  VirtualPointer(const VirtualPointer&) = delete;
  VirtualPointer& operator=(const VirtualPointer&) = delete;

  void setExtent(quint32 width, quint32 height);
  void motion(double x, double y);
  void button(quint32 code, bool pressed);
  void releaseAll();
  void axis(PointerAxis axis, double value,
            std::optional<qint32> discrete = std::nullopt, bool stop = false);

 private:
  struct Impl;
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff
