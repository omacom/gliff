#include "clientinput.h"

#include "keymap.h"

#include <exception>

namespace gliff {

ClientInput::ClientInput(const QString& output, const QString& keymap,
                         quint32 width, quint32 height,
                         const QString& waylandDisplay)
    : m_keyboard(keymap.isEmpty() ? KeyState::defaultUs().text() : keymap,
                 waylandDisplay),
      m_pointer(output, width, height, waylandDisplay) {}

void ClientInput::setExtent(quint32 width, quint32 height) {
  m_pointer.setExtent(width, height);
}

bool ClientInput::handle(const ClientControl& control) {
  if (const auto* key = std::get_if<KeyInput>(&control)) {
    m_keyboard.key(key->keycode, key->pressed);
  } else if (const auto* motion = std::get_if<PointerMotionInput>(&control)) {
    m_pointer.motion(motion->x, motion->y);
  } else if (const auto* button = std::get_if<PointerButtonInput>(&control)) {
    m_pointer.button(button->button, button->pressed);
  } else if (const auto* axis = std::get_if<PointerAxisInput>(&control)) {
    const auto pointerAxis = axis->axis == Axis::Vertical
                                 ? PointerAxis::Vertical
                                 : PointerAxis::Horizontal;
    m_pointer.axis(pointerAxis, axis->value, axis->discrete, axis->stop);
  } else if (const auto* keymap = std::get_if<KeymapInput>(&control)) {
    if (!keymap->keymap.isEmpty()) m_keyboard.setKeymap(keymap->keymap);
  } else {
    return false;
  }
  return true;
}

void ClientInput::releaseAll() {
  std::exception_ptr failure;
  try {
    m_keyboard.releaseAll();
  } catch (...) {
    failure = std::current_exception();
  }
  try {
    m_pointer.releaseAll();
  } catch (...) {
    if (!failure) failure = std::current_exception();
  }
  if (failure) std::rethrow_exception(failure);
}

}  // namespace gliff
