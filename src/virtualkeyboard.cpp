#include "virtualkeyboard.h"

#include "keymap.h"

#include "virtual-keyboard-unstable-v1-client-protocol.h"

#include <wayland-client.h>

#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cstring>
#include <set>
#include <stdexcept>
#include <string>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#include <linux/memfd.h>
#include <fcntl.h>

namespace gliff {
namespace {

uint32_t monotonicMilliseconds() {
  timespec now{};
  if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
    throw std::runtime_error(std::string("clock_gettime failed: ") + strerror(errno));
  }
  const auto milliseconds = static_cast<uint64_t>(now.tv_sec) * 1000U +
                            static_cast<uint64_t>(now.tv_nsec) / 1'000'000U;
  return static_cast<uint32_t>(milliseconds);
}

int createKeymapFd(const QByteArray& keymap) {
  constexpr qsizetype maxBytes = 16 * 1024 * 1024;
  if (keymap.isEmpty() || keymap.size() >= maxBytes) {
    throw std::invalid_argument("XKB keymap is empty or exceeds 16 MiB");
  }
  const int fd = static_cast<int>(syscall(SYS_memfd_create, "gliff-keymap",
                                          MFD_CLOEXEC | MFD_ALLOW_SEALING));
  if (fd < 0) {
    throw std::runtime_error(std::string("memfd_create failed: ") + strerror(errno));
  }
  const QByteArray bytes = keymap + QByteArray(1, '\0');
  qsizetype offset = 0;
  while (offset < bytes.size()) {
    const auto count = write(fd, bytes.constData() + offset,
                             static_cast<size_t>(bytes.size() - offset));
    if (count < 0 && errno == EINTR) {
      continue;
    }
    if (count <= 0) {
      const auto error = errno;
      close(fd);
      throw std::runtime_error(std::string("cannot write XKB keymap: ") + strerror(error));
    }
    offset += count;
  }
  if (fcntl(fd, F_ADD_SEALS,
            F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL) < 0) {
    const auto error = errno;
    close(fd);
    throw std::runtime_error(std::string("cannot seal XKB keymap: ") + strerror(error));
  }
  return fd;
}

}  // namespace

struct VirtualKeyboard::Impl {
  struct Retired {
    zwp_virtual_keyboard_v1* keyboard = nullptr;
    std::chrono::steady_clock::time_point since;
  };

  QString keymapText;
  KeyState keys;
  wl_display* display = nullptr;
  wl_registry* registry = nullptr;
  wl_seat* seat = nullptr;
  zwp_virtual_keyboard_manager_v1* manager = nullptr;
  zwp_virtual_keyboard_v1* keyboard = nullptr;
  std::vector<Retired> retired;
  std::set<quint32> pressed;

  Impl(const QString& text, const QString& waylandDisplay)
      : keymapText(text), keys(KeyState::fromText(text)) {
    try {
      const auto displayBytes = waylandDisplay.toUtf8();
      if (displayBytes.isEmpty()) {
        throw std::invalid_argument("Wayland display name must not be empty");
      }
      display = wl_display_connect(displayBytes.constData());
      if (!display) {
        throw std::runtime_error("cannot connect to the Wayland display");
      }
      registry = wl_display_get_registry(display);
      if (!registry || wl_registry_add_listener(registry, &kRegistryListener, this) < 0 ||
          wl_display_roundtrip(display) < 0) {
        throw std::runtime_error("cannot read Wayland globals");
      }
      if (!seat || !manager) {
        throw std::runtime_error("compositor lacks a seat or virtual keyboard manager");
      }
      keyboard = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(manager, seat);
      if (!keyboard) {
        throw std::runtime_error("cannot create a Wayland virtual keyboard");
      }
      uploadKeymap(keyboard, keymapText);
      flush();
    } catch (...) {
      cleanup();
      throw;
    }
  }

  ~Impl() {
    if (keyboard && display) {
      try {
        releaseAll();
      } catch (...) {
      }
    }
    cleanup();
  }

  static void global(void* data, wl_registry* registry, uint32_t name,
                     const char* interface, uint32_t version) {
    auto* self = static_cast<Impl*>(data);
    if (std::strcmp(interface, wl_seat_interface.name) == 0 && !self->seat) {
      self->seat = static_cast<wl_seat*>(wl_registry_bind(
          registry, name, &wl_seat_interface, std::min(version, uint32_t{7})));
    } else if (std::strcmp(interface,
                           zwp_virtual_keyboard_manager_v1_interface.name) == 0 &&
               !self->manager) {
      self->manager = static_cast<zwp_virtual_keyboard_manager_v1*>(
          wl_registry_bind(registry, name,
                           &zwp_virtual_keyboard_manager_v1_interface,
                           std::min(version, uint32_t{1})));
    }
  }

  static const wl_registry_listener kRegistryListener;

  static void uploadKeymap(zwp_virtual_keyboard_v1* target,
                           const QString& text) {
    const QByteArray utf8 = text.toUtf8();
    const int fd = createKeymapFd(utf8);
    zwp_virtual_keyboard_v1_keymap(target, 1, fd,
                                   static_cast<uint32_t>(utf8.size() + 1));
    close(fd);
  }

  void flush() {
    if (wl_display_flush(display) < 0 && errno != EAGAIN) {
      throw std::runtime_error(std::string("Wayland flush failed: ") + strerror(errno));
    }
  }

  void reapRetired() {
    const auto now = std::chrono::steady_clock::now();
    auto it = retired.begin();
    while (it != retired.end()) {
      if (now - it->since >= std::chrono::seconds(1)) {
        zwp_virtual_keyboard_v1_destroy(it->keyboard);
        it = retired.erase(it);
      } else {
        ++it;
      }
    }
  }

  void key(quint32 evdevCode, bool isPressed) {
    reapRetired();
    const auto time = monotonicMilliseconds();
    if (isPressed) {
      pressed.insert(evdevCode);
    } else {
      pressed.erase(evdevCode);
    }
    zwp_virtual_keyboard_v1_key(keyboard, time, evdevCode, isPressed ? 1 : 0);
    if (const auto modifiers = keys.update(evdevCode, isPressed)) {
      zwp_virtual_keyboard_v1_modifiers(keyboard, modifiers->depressed,
                                        modifiers->latched, modifiers->locked,
                                        modifiers->group);
    }
    flush();
  }

  void setKeymap(const QString& text) {
    if (text == keymapText) {
      return;
    }
    auto nextState = KeyState::fromText(text);
    std::vector<quint32> held(pressed.begin(), pressed.end());
    const auto modifiers = nextState.carryOver(keys, held);
    auto* nextKeyboard = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(manager, seat);
    if (!nextKeyboard) {
      throw std::runtime_error("cannot replace the Wayland virtual keyboard");
    }
    try {
      uploadKeymap(nextKeyboard, text);
    } catch (...) {
      zwp_virtual_keyboard_v1_destroy(nextKeyboard);
      throw;
    }

    const auto time = monotonicMilliseconds();
    for (const auto code : pressed) {
      zwp_virtual_keyboard_v1_key(keyboard, time, code, 0);
    }
    zwp_virtual_keyboard_v1_modifiers(keyboard, 0, 0, 0, 0);
    retired.push_back({keyboard, std::chrono::steady_clock::now()});
    keyboard = nextKeyboard;
    keys = std::move(nextState);
    keymapText = text;
    for (const auto code : pressed) {
      zwp_virtual_keyboard_v1_key(keyboard, time, code, 1);
    }
    zwp_virtual_keyboard_v1_modifiers(keyboard, modifiers.depressed,
                                      modifiers.latched, modifiers.locked,
                                      modifiers.group);
    reapRetired();
    flush();
  }

  void releaseAll() {
    const auto time = monotonicMilliseconds();
    for (const auto code : pressed) {
      zwp_virtual_keyboard_v1_key(keyboard, time, code, 0);
    }
    pressed.clear();
    keys.reset();
    zwp_virtual_keyboard_v1_modifiers(keyboard, 0, 0, 0, 0);
    flush();
  }

  void cleanup() {
    if (keyboard) zwp_virtual_keyboard_v1_destroy(keyboard);
    keyboard = nullptr;
    for (const auto& entry : retired) {
      if (entry.keyboard) zwp_virtual_keyboard_v1_destroy(entry.keyboard);
    }
    retired.clear();
    if (manager) zwp_virtual_keyboard_manager_v1_destroy(manager);
    if (seat) {
      if (wl_seat_get_version(seat) >= WL_SEAT_RELEASE_SINCE_VERSION) {
        wl_seat_release(seat);
      } else {
        wl_seat_destroy(seat);
      }
    }
    if (registry) wl_registry_destroy(registry);
    if (display) wl_display_disconnect(display);
    manager = nullptr;
    seat = nullptr;
    registry = nullptr;
    display = nullptr;
  }
};

const wl_registry_listener VirtualKeyboard::Impl::kRegistryListener{
    .global = Impl::global,
    .global_remove = [](void*, wl_registry*, uint32_t) {},
};

VirtualKeyboard::VirtualKeyboard(const QString& keymap,
                                 const QString& waylandDisplay)
    : m_impl(std::make_unique<Impl>(keymap, waylandDisplay)) {}
VirtualKeyboard::~VirtualKeyboard() = default;

void VirtualKeyboard::key(quint32 evdevCode, bool pressed) {
  m_impl->key(evdevCode, pressed);
}

void VirtualKeyboard::setKeymap(const QString& keymap) {
  m_impl->setKeymap(keymap);
}

void VirtualKeyboard::releaseAll() { m_impl->releaseAll(); }

}  // namespace gliff
