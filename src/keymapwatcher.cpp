#include "keymapwatcher.h"

#include "hypripc.h"
#include "keymap.h"

#include <QDebug>
#include <QFileInfo>

#include <wayland-client.h>

#include <algorithm>
#include <array>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <poll.h>
#include <stdexcept>
#include <sys/eventfd.h>
#include <unistd.h>

namespace gliff {
namespace {

constexpr quint32 kMaxKeymapBytes = 16U * 1024U * 1024U;

struct WaylandState {
  std::function<void(const QString&)> callback;
  wl_display* display = nullptr;
  wl_registry* registry = nullptr;
  wl_seat* seat = nullptr;
  wl_keyboard* keyboard = nullptr;
  QString lastKeymap;
};

QString resolveDisplay() {
  const QString configured = qEnvironmentVariable("WAYLAND_DISPLAY");
  if (!configured.isEmpty()) {
    return configured;
  }
  return HyprInstance::discover().waylandDisplay();
}

void readKeymap(WaylandState* state, int fd, quint32 size) {
  if (size == 0 || size > kMaxKeymapBytes) {
    qWarning() << "Ignoring XKB keymap with invalid size" << size;
    close(fd);
    return;
  }
  QByteArray bytes(static_cast<qsizetype>(size), Qt::Uninitialized);
  qsizetype offset = 0;
  while (offset < bytes.size()) {
    const auto count = pread(fd, bytes.data() + offset,
                             static_cast<size_t>(bytes.size() - offset), offset);
    if (count < 0 && errno == EINTR) {
      continue;
    }
    if (count <= 0) {
      qWarning() << "Cannot read XKB keymap:" << strerror(errno);
      close(fd);
      return;
    }
    offset += count;
  }
  close(fd);
  while (bytes.endsWith('\0')) {
    bytes.chop(1);
  }
  const QString text = QString::fromUtf8(bytes);
  try {
    (void)KeyState::fromText(text);
  } catch (const std::exception& error) {
    qWarning() << "Ignoring invalid XKB keymap:" << error.what();
    return;
  }
  if (text == state->lastKeymap) {
    return;
  }
  state->lastKeymap = text;
  state->callback(text);
}

void keyboardKeymap(void* data, wl_keyboard*, uint32_t format, int fd,
                    uint32_t size) {
  auto* state = static_cast<WaylandState*>(data);
  if (format != WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1) {
    close(fd);
    return;
  }
  readKeymap(state, fd, size);
}

const wl_keyboard_listener kKeyboardListener{
    .keymap = keyboardKeymap,
    .enter = [](void*, wl_keyboard*, uint32_t, wl_surface*, wl_array*) {},
    .leave = [](void*, wl_keyboard*, uint32_t, wl_surface*) {},
    .key = [](void*, wl_keyboard*, uint32_t, uint32_t, uint32_t, uint32_t) {},
    .modifiers = [](void*, wl_keyboard*, uint32_t, uint32_t, uint32_t, uint32_t,
                    uint32_t) {},
    .repeat_info = [](void*, wl_keyboard*, int32_t, int32_t) {},
};

void seatCapabilities(void* data, wl_seat* seat, uint32_t capabilities) {
  auto* state = static_cast<WaylandState*>(data);
  const bool hasKeyboard = capabilities & WL_SEAT_CAPABILITY_KEYBOARD;
  if (!hasKeyboard && state->keyboard) {
    if (wl_keyboard_get_version(state->keyboard) >= WL_KEYBOARD_RELEASE_SINCE_VERSION) {
      wl_keyboard_release(state->keyboard);
    } else {
      wl_keyboard_destroy(state->keyboard);
    }
    state->keyboard = nullptr;
  } else if (hasKeyboard && !state->keyboard) {
    state->keyboard = wl_seat_get_keyboard(seat);
    if (!state->keyboard || wl_keyboard_add_listener(state->keyboard,
                                                     &kKeyboardListener,
                                                     state) < 0) {
      qWarning() << "Cannot subscribe to Wayland keyboard keymaps";
      if (state->keyboard) {
        wl_keyboard_destroy(state->keyboard);
        state->keyboard = nullptr;
      }
    }
  }
}

const wl_seat_listener kSeatListener{
    .capabilities = seatCapabilities,
    .name = [](void*, wl_seat*, const char*) {},
};

void registryGlobal(void* data, wl_registry* registry, uint32_t name,
                    const char* interface, uint32_t version) {
  auto* state = static_cast<WaylandState*>(data);
  if (std::strcmp(interface, wl_seat_interface.name) != 0 || state->seat) {
    return;
  }
  state->seat = static_cast<wl_seat*>(wl_registry_bind(
      registry, name, &wl_seat_interface,
      std::min(version, static_cast<uint32_t>(7))));
  if (!state->seat || wl_seat_add_listener(state->seat, &kSeatListener, state) < 0) {
    qWarning() << "Cannot subscribe to Wayland seat capabilities";
  }
}

const wl_registry_listener kRegistryListener{
    .global = registryGlobal,
    .global_remove = [](void*, wl_registry*, uint32_t) {},
};

void cleanupWayland(WaylandState* state) {
  if (state->keyboard) {
    if (wl_keyboard_get_version(state->keyboard) >= WL_KEYBOARD_RELEASE_SINCE_VERSION) {
      wl_keyboard_release(state->keyboard);
    } else {
      wl_keyboard_destroy(state->keyboard);
    }
  }
  if (state->seat) {
    if (wl_seat_get_version(state->seat) >= WL_SEAT_RELEASE_SINCE_VERSION) {
      wl_seat_release(state->seat);
    } else {
      wl_seat_destroy(state->seat);
    }
  }
  if (state->registry) wl_registry_destroy(state->registry);
  if (state->display) wl_display_disconnect(state->display);
}

}  // namespace

struct KeymapWatcher::State {
  explicit State(Callback callback) : callback(std::move(callback)) {
    wakeFd = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    if (wakeFd < 0) {
      throw std::runtime_error(std::string("cannot create keymap watcher eventfd: ") +
                               strerror(errno));
    }
  }

  ~State() {
    if (wakeFd >= 0) close(wakeFd);
  }

  Callback callback;
  std::atomic_bool running{true};
  int wakeFd = -1;
};

KeymapWatcher::KeymapWatcher(Callback callback)
    : m_state(std::make_shared<State>(std::move(callback))),
      m_thread(&KeymapWatcher::run, m_state) {}

KeymapWatcher::~KeymapWatcher() {
  stop();
  if (m_thread.joinable()) {
    if (m_thread.get_id() == std::this_thread::get_id()) {
      m_thread.detach();
    } else {
      m_thread.join();
    }
  }
}

void KeymapWatcher::stop() {
  if (!m_state || !m_state->running.exchange(false)) {
    return;
  }
  const uint64_t wake = 1;
  (void)write(m_state->wakeFd, &wake, sizeof(wake));
}

void KeymapWatcher::run(const std::shared_ptr<State>& watcher) {
  WaylandState state;
  state.callback = watcher->callback;
  try {
    const auto displayName = resolveDisplay().toUtf8();
    state.display = wl_display_connect(displayName.constData());
    if (!state.display) {
      throw std::runtime_error("cannot connect to the Wayland display");
    }
    state.registry = wl_display_get_registry(state.display);
    if (!state.registry ||
        wl_registry_add_listener(state.registry, &kRegistryListener, &state) < 0 ||
        wl_display_roundtrip(state.display) < 0) {
      throw std::runtime_error("cannot read Wayland globals");
    }
    if (!state.seat) {
      throw std::runtime_error("compositor does not offer a Wayland seat");
    }

    const int displayFd = wl_display_get_fd(state.display);
    while (watcher->running.load()) {
      while (wl_display_prepare_read(state.display) != 0) {
        if (wl_display_dispatch_pending(state.display) < 0) {
          throw std::runtime_error("Wayland dispatch failed");
        }
      }
      int flushResult = wl_display_flush(state.display);
      if (flushResult < 0 && errno != EAGAIN) {
        wl_display_cancel_read(state.display);
        throw std::runtime_error("Wayland request flush failed");
      }
      std::array<pollfd, 2> fds{{
          {displayFd, static_cast<short>(POLLIN | (flushResult < 0 ? POLLOUT : 0)), 0},
          {watcher->wakeFd, POLLIN, 0},
      }};
      const int ready = poll(fds.data(), fds.size(), -1);
      if (ready < 0 && errno == EINTR) {
        wl_display_cancel_read(state.display);
        continue;
      }
      if (ready < 0) {
        wl_display_cancel_read(state.display);
        throw std::runtime_error("poll failed in Wayland keymap watcher");
      }
      if (fds[1].revents & POLLIN) {
        wl_display_cancel_read(state.display);
        break;
      }
      if (fds[0].revents & POLLIN) {
        if (wl_display_read_events(state.display) < 0) {
          throw std::runtime_error("Wayland read failed");
        }
      } else {
        wl_display_cancel_read(state.display);
      }
      if (fds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) {
        throw std::runtime_error("Wayland display disconnected");
      }
      if (wl_display_dispatch_pending(state.display) < 0) {
        throw std::runtime_error("Wayland dispatch failed");
      }
    }
  } catch (const std::exception& error) {
    if (watcher->running.load()) {
      qWarning() << "Keymap watcher stopped:" << error.what();
    }
  }
  cleanupWayland(&state);
}

}  // namespace gliff
