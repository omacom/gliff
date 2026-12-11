#pragma once

#include "message.h"
#include "virtualkeyboard.h"
#include "virtualpointer.h"

#include <QString>
#include <QtGlobal>

namespace gliff {

// Applies remote keyboard and pointer controls to Wayland virtual devices.
// Session controls such as resize, ping, and frame acknowledgements are left
// to the session coordinator.
class ClientInput final {
 public:
  ClientInput(const QString& output, const QString& keymap, quint32 width,
              quint32 height, const QString& waylandDisplay);

  void setExtent(quint32 width, quint32 height);
  [[nodiscard]] bool handle(const ClientControl& control);
  void releaseAll();

 private:
  VirtualKeyboard m_keyboard;
  VirtualPointer m_pointer;
};

}  // namespace gliff
