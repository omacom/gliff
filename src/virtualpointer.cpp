#include "virtualpointer.h"

#include "hypripc.h"

#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"
#include <wayland-client.h>

#include <algorithm>
#include <cerrno>
#include <cmath>
#include <cstring>
#include <poll.h>
#include <set>
#include <stdexcept>
#include <string>
#include <time.h>
#include <tuple>
#include <vector>

namespace gliff {
namespace {

uint32_t monotonicMilliseconds() {
  timespec now{};
  if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
    throw std::runtime_error(std::string("clock_gettime failed: ") + strerror(errno));
  }
  return static_cast<uint32_t>(static_cast<uint64_t>(now.tv_sec) * 1000U +
                               static_cast<uint64_t>(now.tv_nsec) / 1'000'000U);
}

}  // namespace

struct VirtualPointer::Impl {
  struct Output {
    Impl* owner = nullptr;
    wl_output* proxy = nullptr;
    uint32_t globalName = 0;
    QString name;
    int32_t width = 0;
    int32_t height = 0;
    int32_t scale = 1;
    int32_t transform = 0;
  };

  wl_display* display = nullptr;
  wl_registry* registry = nullptr;
  wl_seat* seat = nullptr;
  zwlr_virtual_pointer_manager_v1* manager = nullptr;
  zwlr_virtual_pointer_v1* pointer = nullptr;
  std::vector<std::unique_ptr<Output>> outputs;
  Output* boundOutput = nullptr;
  std::set<quint32> pressedButtons;
  quint32 extentWidth = 1;
  quint32 extentHeight = 1;

  Impl(const QString& requestedOutput, quint32 width, quint32 height,
       const QString& waylandDisplay)
      : extentWidth(std::max(width, 1U)), extentHeight(std::max(height, 1U)) {
    try {
      const auto name = waylandDisplay.toUtf8();
      if (name.isEmpty()) {
        throw std::invalid_argument("Wayland display name must not be empty");
      }
      display = wl_display_connect(name.constData());
      if (!display) {
        throw std::runtime_error("cannot connect to the Wayland display");
      }
      registry = wl_display_get_registry(display);
      // The first roundtrip delivers the globals and triggers the wl_output
      // binds; a second one is needed for the wl_output.name events to arrive.
      if (!registry || wl_registry_add_listener(registry, &kRegistryListener, this) < 0 ||
          wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0) {
        throw std::runtime_error("cannot read Wayland globals and outputs");
      }
      if (!seat || !manager || zwlr_virtual_pointer_manager_v1_get_version(manager) < 2) {
        throw std::runtime_error("compositor lacks a seat or wlr virtual pointer v2");
      }
      QString outputName = requestedOutput;
      if (outputName.isEmpty() || outputName == QStringLiteral("auto")) {
        const auto monitors = HyprInstance::discover().monitors();
        const auto focused = std::find_if(monitors.cbegin(), monitors.cend(),
                                          [](const HyprMonitor& monitor) {
                                            return monitor.focused && !monitor.disabled;
                                          });
        if (focused != monitors.cend()) {
          outputName = focused->name;
        } else if (!monitors.isEmpty()) {
          outputName = monitors.front().name;
        }
      }
      const auto output = std::find_if(outputs.begin(), outputs.end(),
                                       [&outputName](const auto& candidate) {
                                         return candidate->name == outputName;
                                       });
      if (output == outputs.end()) {
        throw std::runtime_error("no Wayland output named " + outputName.toStdString());
      }
      boundOutput = output->get();
      lastBoundMode = std::tuple(boundOutput->width, boundOutput->height,
                                 boundOutput->scale, boundOutput->transform);
      pointer = createPointer(boundOutput);
      if (!pointer) {
        throw std::runtime_error("cannot create a Wayland virtual pointer");
      }
      flush();
    } catch (...) {
      cleanup();
      throw;
    }
  }

  ~Impl() { cleanup(); }

  static void registryGlobal(void* data, wl_registry* registry, uint32_t name,
                             const char* interface, uint32_t version) {
    auto* self = static_cast<Impl*>(data);
    if (std::strcmp(interface, wl_seat_interface.name) == 0 && !self->seat) {
      self->seat = static_cast<wl_seat*>(wl_registry_bind(
          registry, name, &wl_seat_interface, std::min(version, uint32_t{7})));
    } else if (std::strcmp(interface,
                           zwlr_virtual_pointer_manager_v1_interface.name) == 0 &&
               !self->manager) {
      self->manager = static_cast<zwlr_virtual_pointer_manager_v1*>(
          wl_registry_bind(registry, name,
                           &zwlr_virtual_pointer_manager_v1_interface,
                           std::min(version, uint32_t{2})));
    } else if (std::strcmp(interface, wl_output_interface.name) == 0) {
      auto output = std::make_unique<Output>();
      output->owner = self;
      output->globalName = name;
      output->proxy = static_cast<wl_output*>(wl_registry_bind(
          registry, name, &wl_output_interface, std::min(version, uint32_t{4})));
      if (!output->proxy || wl_output_add_listener(output->proxy, &kOutputListener,
                                                   output.get()) < 0) {
        if (output->proxy) wl_output_destroy(output->proxy);
        return;
      }
      self->outputs.push_back(std::move(output));
    }
  }

  static void registryRemove(void* data, wl_registry*, uint32_t name) {
    auto* self = static_cast<Impl*>(data);
    for (auto it = self->outputs.begin(); it != self->outputs.end(); ++it) {
      if ((*it)->globalName != name) continue;
      if (self->boundOutput == it->get()) {
        if (self->pointer) zwlr_virtual_pointer_v1_destroy(self->pointer);
        self->pointer = nullptr;
        self->boundOutput = nullptr;
      }
      wl_output_destroy((*it)->proxy);
      self->outputs.erase(it);
      return;
    }
  }

  static const wl_registry_listener kRegistryListener;

  static void outputGeometry(void* data, wl_output*, int32_t, int32_t, int32_t,
                             int32_t, int32_t, const char*, const char*,
                             int32_t transform) {
    static_cast<Output*>(data)->transform = transform;
  }

  static void outputMode(void* data, wl_output*, uint32_t flags, int32_t width,
                         int32_t height, int32_t) {
    if (flags & WL_OUTPUT_MODE_CURRENT) {
      auto* output = static_cast<Output*>(data);
      output->width = width;
      output->height = height;
    }
  }

  static void outputDone(void* data, wl_output*) {
    auto* output = static_cast<Output*>(data);
    output->owner->onOutputDone(output);
  }

  static void outputScale(void* data, wl_output*, int32_t scale) {
    static_cast<Output*>(data)->scale = std::max(scale, 1);
  }

  static void outputName(void* data, wl_output*, const char* name) {
    static_cast<Output*>(data)->name = QString::fromUtf8(name);
  }

  static void outputDescription(void*, wl_output*, const char*) {}

  static const wl_output_listener kOutputListener;

  zwlr_virtual_pointer_v1* createPointer(Output* output) {
    return zwlr_virtual_pointer_manager_v1_create_virtual_pointer_with_output(
        manager, seat, output->proxy);
  }

  void onOutputDone(Output* output) {
    if (output != boundOutput || !pointer) return;
    if (output->width <= 0 || output->height <= 0) return;
    const auto current = std::tuple(output->width, output->height, output->scale,
                                    output->transform);
    if (current == lastBoundMode) return;
    lastBoundMode = current;
    auto* next = createPointer(output);
    if (!next) {
      qWarning("Gliff could not rebind the virtual pointer after an output mode change");
      return;
    }
    auto* old = pointer;
    pointer = next;
    const auto time = monotonicMilliseconds();
    for (const auto code : pressedButtons) {
      zwlr_virtual_pointer_v1_button(pointer, time, code,
                                     WL_POINTER_BUTTON_STATE_PRESSED);
    }
    zwlr_virtual_pointer_v1_frame(pointer);
    zwlr_virtual_pointer_v1_destroy(old);
  }

  std::tuple<int32_t, int32_t, int32_t, int32_t> lastBoundMode{-1, -1, -1, -1};

  void processAvailableEvents() {
    while (wl_display_prepare_read(display) != 0) {
      if (wl_display_dispatch_pending(display) < 0) {
        throw std::runtime_error("Wayland output dispatch failed");
      }
    }
    pollfd event{wl_display_get_fd(display), POLLIN, 0};
    const int ready = poll(&event, 1, 0);
    if (ready < 0 && errno == EINTR) {
      wl_display_cancel_read(display);
      return;
    }
    if (ready < 0) {
      wl_display_cancel_read(display);
      throw std::runtime_error("poll failed while reading Wayland outputs");
    }
    if (ready > 0 && (event.revents & POLLIN)) {
      if (wl_display_read_events(display) < 0) {
        throw std::runtime_error("Wayland output read failed");
      }
    } else {
      wl_display_cancel_read(display);
    }
    if (ready > 0 && (event.revents & (POLLERR | POLLHUP | POLLNVAL))) {
      throw std::runtime_error("Wayland display disconnected");
    }
    if (wl_display_dispatch_pending(display) < 0) {
      throw std::runtime_error("Wayland output dispatch failed");
    }
  }

  void flush() {
    if (wl_display_flush(display) < 0 && errno != EAGAIN) {
      throw std::runtime_error(std::string("Wayland pointer flush failed: ") +
                               strerror(errno));
    }
  }

  void motion(double x, double y) {
    processAvailableEvents();
    if (!pointer) throw std::runtime_error("virtual pointer output is no longer available");
    if (!std::isfinite(x) || !std::isfinite(y)) {
      throw std::invalid_argument("pointer coordinates must be finite");
    }
    const auto px = static_cast<uint32_t>(std::llround(
        std::clamp(x, 0.0, static_cast<double>(extentWidth - 1))));
    const auto py = static_cast<uint32_t>(std::llround(
        std::clamp(y, 0.0, static_cast<double>(extentHeight - 1))));
    zwlr_virtual_pointer_v1_motion_absolute(pointer, monotonicMilliseconds(), px, py,
                                             extentWidth, extentHeight);
    zwlr_virtual_pointer_v1_frame(pointer);
    flush();
  }

  void button(quint32 code, bool pressed) {
    processAvailableEvents();
    if (!pointer) throw std::runtime_error("virtual pointer output is no longer available");
    if (pressed) pressedButtons.insert(code);
    else pressedButtons.erase(code);
    zwlr_virtual_pointer_v1_button(pointer, monotonicMilliseconds(), code,
                                   pressed ? WL_POINTER_BUTTON_STATE_PRESSED
                                           : WL_POINTER_BUTTON_STATE_RELEASED);
    zwlr_virtual_pointer_v1_frame(pointer);
    flush();
  }

  void releaseAll() {
    processAvailableEvents();
    if (!pointer) throw std::runtime_error("virtual pointer output is no longer available");
    if (pressedButtons.empty()) return;
    const auto time = monotonicMilliseconds();
    for (const auto code : pressedButtons) {
      zwlr_virtual_pointer_v1_button(pointer, time, code,
                                     WL_POINTER_BUTTON_STATE_RELEASED);
    }
    pressedButtons.clear();
    zwlr_virtual_pointer_v1_frame(pointer);
    flush();
  }

  void axis(PointerAxis axis, double value, std::optional<qint32> discrete,
            bool stop) {
    processAvailableEvents();
    if (!pointer) throw std::runtime_error("virtual pointer output is no longer available");
    if (!std::isfinite(value)) {
      throw std::invalid_argument("pointer axis value must be finite");
    }
    const auto axisValue = axis == PointerAxis::Vertical
                               ? WL_POINTER_AXIS_VERTICAL_SCROLL
                               : WL_POINTER_AXIS_HORIZONTAL_SCROLL;
    const auto source = discrete ? WL_POINTER_AXIS_SOURCE_WHEEL
                                 : WL_POINTER_AXIS_SOURCE_FINGER;
    const auto time = monotonicMilliseconds();
    zwlr_virtual_pointer_v1_axis_source(pointer, source);
    if (stop) {
      zwlr_virtual_pointer_v1_axis_stop(pointer, time, axisValue);
    } else if (discrete) {
      zwlr_virtual_pointer_v1_axis_discrete(pointer, time, axisValue,
                                            wl_fixed_from_double(value), *discrete);
    } else {
      zwlr_virtual_pointer_v1_axis(pointer, time, axisValue,
                                   wl_fixed_from_double(value));
    }
    zwlr_virtual_pointer_v1_frame(pointer);
    flush();
  }

  void cleanup() {
    if (pointer) zwlr_virtual_pointer_v1_destroy(pointer);
    if (manager) zwlr_virtual_pointer_manager_v1_destroy(manager);
    for (auto& output : outputs) wl_output_destroy(output->proxy);
    if (seat) {
      if (wl_seat_get_version(seat) >= WL_SEAT_RELEASE_SINCE_VERSION) {
        wl_seat_release(seat);
      } else {
        wl_seat_destroy(seat);
      }
    }
    if (registry) wl_registry_destroy(registry);
    if (display) wl_display_disconnect(display);
    pointer = nullptr;
    manager = nullptr;
    seat = nullptr;
    registry = nullptr;
    display = nullptr;
    outputs.clear();
  }
};

const wl_registry_listener VirtualPointer::Impl::kRegistryListener{
    .global = Impl::registryGlobal,
    .global_remove = Impl::registryRemove,
};

const wl_output_listener VirtualPointer::Impl::kOutputListener{
    .geometry = Impl::outputGeometry,
    .mode = Impl::outputMode,
    .done = Impl::outputDone,
    .scale = Impl::outputScale,
    .name = Impl::outputName,
    .description = Impl::outputDescription,
};

VirtualPointer::VirtualPointer(const QString& output, quint32 width,
                               quint32 height, const QString& waylandDisplay)
    : m_impl(std::make_unique<Impl>(output, width, height, waylandDisplay)) {}
VirtualPointer::~VirtualPointer() = default;

void VirtualPointer::setExtent(quint32 width, quint32 height) {
  m_impl->extentWidth = std::max(width, 1U);
  m_impl->extentHeight = std::max(height, 1U);
}

void VirtualPointer::motion(double x, double y) { m_impl->motion(x, y); }

void VirtualPointer::button(quint32 code, bool pressed) {
  m_impl->button(code, pressed);
}

void VirtualPointer::releaseAll() { m_impl->releaseAll(); }

void VirtualPointer::axis(PointerAxis axis, double value,
                          std::optional<qint32> discrete, bool stop) {
  m_impl->axis(axis, value, discrete, stop);
}

}  // namespace gliff
