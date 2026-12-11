#pragma once

#include <QString>
#include <QtGlobal>

#include <memory>
#include <vector>

namespace gliff {

// Sends remote key events through zwp_virtual_keyboard_v1.
class VirtualKeyboard final {
 public:
  VirtualKeyboard(const QString& keymap, const QString& waylandDisplay);
  ~VirtualKeyboard();

  VirtualKeyboard(const VirtualKeyboard&) = delete;
  VirtualKeyboard& operator=(const VirtualKeyboard&) = delete;

  void key(quint32 evdevCode, bool pressed);
  void setKeymap(const QString& keymap);
  void releaseAll();

 private:
  struct Impl;
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff
