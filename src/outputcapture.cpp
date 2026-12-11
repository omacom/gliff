#include "outputcapture.h"

#include "ext-image-capture-source-v1-client-protocol.h"
#include "ext-image-copy-capture-v1-client-protocol.h"
#include <wayland-client.h>

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <cstring>
#include <limits>
#include <memory>
#include <optional>
#include <poll.h>
#include <stdexcept>
#include <string>
#include <vector>
#include <sys/mman.h>
#include <sys/eventfd.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace gliff {
namespace {

constexpr quint64 kMaxCaptureBytes = 512ULL * 1024 * 1024;

struct CaptureState {
  struct Output {
    wl_output* proxy = nullptr;
    QString name;
  };

  wl_display* display = nullptr;
  wl_registry* registry = nullptr;
  wl_shm* shm = nullptr;
  ext_output_image_capture_source_manager_v1* sourceManager = nullptr;
  ext_image_copy_capture_manager_v1* captureManager = nullptr;
  std::vector<std::unique_ptr<Output>> outputs;
  QString wantedOutput;
  quint32 width = 0;
  quint32 height = 0;
  quint32 shmFormat = 0;
  bool hasShmFormat = false;
  bool constraintsDone = false;
  bool frameReady = false;
  bool frameFailed = false;
  quint32 transform = 0;
  quint32 presentationHi = 0;
  quint32 presentationLo = 0;
  quint32 presentationNs = 0;
  int stopFd = -1;
  std::atomic_bool stopRequested = false;
};

extern const wl_output_listener kOutputListener;

void registryGlobal(void* data, wl_registry* registry, quint32 name,
                    const char* interface, quint32 version) {
  auto* state = static_cast<CaptureState*>(data);
  if (std::strcmp(interface, wl_shm_interface.name) == 0 && !state->shm) {
    state->shm = static_cast<wl_shm*>(wl_registry_bind(
        registry, name, &wl_shm_interface, 1));
  } else if (std::strcmp(interface,
                         ext_output_image_capture_source_manager_v1_interface.name) == 0 &&
             !state->sourceManager) {
    state->sourceManager = static_cast<ext_output_image_capture_source_manager_v1*>(
        wl_registry_bind(registry, name,
                         &ext_output_image_capture_source_manager_v1_interface, 1));
  } else if (std::strcmp(interface,
                         ext_image_copy_capture_manager_v1_interface.name) == 0 &&
             !state->captureManager) {
    state->captureManager = static_cast<ext_image_copy_capture_manager_v1*>(
        wl_registry_bind(registry, name,
                         &ext_image_copy_capture_manager_v1_interface, 1));
  } else if (std::strcmp(interface, wl_output_interface.name) == 0) {
    auto output = std::make_unique<CaptureState::Output>();
    output->proxy = static_cast<wl_output*>(wl_registry_bind(
        registry, name, &wl_output_interface, std::min(version, quint32{4})));
    if (output->proxy &&
        wl_output_add_listener(output->proxy, &kOutputListener, output.get()) < 0) {
      wl_output_destroy(output->proxy);
    } else if (output->proxy) {
      state->outputs.push_back(std::move(output));
    }
  }
}

void registryRemove(void*, wl_registry*, quint32) {}

void outputName(void* data, wl_output*, const char* name) {
  static_cast<CaptureState::Output*>(data)->name = QString::fromUtf8(name);
}

void outputDescription(void*, wl_output*, const char*) {}

void outputGeometry(void*, wl_output*, qint32, qint32, qint32, qint32, qint32,
                    const char*, const char*, qint32) {}

void outputMode(void*, wl_output*, quint32, qint32, qint32, qint32) {}

void outputDone(void*, wl_output*) {}

void outputScale(void*, wl_output*, qint32) {}

const wl_registry_listener kRegistryListener{
    .global = registryGlobal,
    .global_remove = registryRemove,
};

const wl_output_listener kOutputListener{
    .geometry = outputGeometry,
    .mode = outputMode,
    .done = outputDone,
    .scale = outputScale,
    .name = outputName,
    .description = outputDescription,
};

void sessionBufferSize(void* data, ext_image_copy_capture_session_v1*,
                       quint32 width, quint32 height) {
  auto* state = static_cast<CaptureState*>(data);
  state->width = width;
  state->height = height;
}

void sessionShmFormat(void* data, ext_image_copy_capture_session_v1*,
                      quint32 format) {
  auto* state = static_cast<CaptureState*>(data);
  if (format == WL_SHM_FORMAT_XRGB8888 || format == WL_SHM_FORMAT_ARGB8888) {
    state->shmFormat = format;
    state->hasShmFormat = true;
  }
}

void sessionDmabufDevice(void*, ext_image_copy_capture_session_v1*, wl_array*) {}
void sessionDmabufFormat(void*, ext_image_copy_capture_session_v1*, quint32,
                         wl_array*) {}

void sessionDone(void* data, ext_image_copy_capture_session_v1*) {
  static_cast<CaptureState*>(data)->constraintsDone = true;
}

void sessionStopped(void* data, ext_image_copy_capture_session_v1*) {
  static_cast<CaptureState*>(data)->frameFailed = true;
}

const ext_image_copy_capture_session_v1_listener kSessionListener{
    .buffer_size = sessionBufferSize,
    .shm_format = sessionShmFormat,
    .dmabuf_device = sessionDmabufDevice,
    .dmabuf_format = sessionDmabufFormat,
    .done = sessionDone,
    .stopped = sessionStopped,
};

void frameTransform(void* data, ext_image_copy_capture_frame_v1*, quint32 transform) {
  static_cast<CaptureState*>(data)->transform = transform;
}

void frameDamage(void*, ext_image_copy_capture_frame_v1*, qint32, qint32,
                 qint32, qint32) {}

void framePresentationTime(void* data, ext_image_copy_capture_frame_v1*,
                           quint32 hi, quint32 lo, quint32 ns) {
  auto* state = static_cast<CaptureState*>(data);
  state->presentationHi = hi;
  state->presentationLo = lo;
  state->presentationNs = ns;
}

void frameReady(void* data, ext_image_copy_capture_frame_v1*) {
  static_cast<CaptureState*>(data)->frameReady = true;
}

void frameFailed(void* data, ext_image_copy_capture_frame_v1*, quint32) {
  static_cast<CaptureState*>(data)->frameFailed = true;
}

const ext_image_copy_capture_frame_v1_listener kFrameListener{
    .transform = frameTransform,
    .damage = frameDamage,
    .presentation_time = framePresentationTime,
    .ready = frameReady,
    .failed = frameFailed,
};

void syncDone(void* data, wl_callback* callback, quint32) {
  *static_cast<bool*>(data) = true;
  wl_callback_destroy(callback);
}

const wl_callback_listener kSyncListener{.done = syncDone};

template <typename Ready>
void dispatchUntil(CaptureState& state, Ready ready, const char* operation,
                   std::optional<std::chrono::milliseconds> timeout =
                       std::chrono::seconds(5)) {
  const auto deadline = timeout
      ? std::optional(std::chrono::steady_clock::now() + *timeout)
      : std::nullopt;
  while (!ready()) {
    if (state.stopRequested.load(std::memory_order_acquire)) {
      throw std::runtime_error(std::string(operation) + ": capture stopped");
    }
    while (wl_display_prepare_read(state.display) != 0) {
      if (wl_display_dispatch_pending(state.display) < 0) {
        throw std::runtime_error(std::string(operation) + ": " + strerror(errno));
      }
      if (ready()) break;
    }
    if (ready()) break;
    if (wl_display_flush(state.display) < 0 && errno != EAGAIN) {
      const int error = errno;
      wl_display_cancel_read(state.display);
      throw std::runtime_error(std::string(operation) + ": " + strerror(error));
    }
    int timeoutMs = -1;
    if (deadline) {
      const auto remaining = std::chrono::duration_cast<std::chrono::milliseconds>(
          *deadline - std::chrono::steady_clock::now()).count();
      if (remaining <= 0) {
        wl_display_cancel_read(state.display);
        throw std::runtime_error(std::string(operation) + ": timed out");
      }
      timeoutMs = static_cast<int>(remaining);
    }
    pollfd fds[2]{{wl_display_get_fd(state.display), POLLIN, 0},
                  {state.stopFd, POLLIN, 0}};
    const int pollResult = poll(fds, 2, timeoutMs);
    if (pollResult < 0) {
      const int error = errno;
      wl_display_cancel_read(state.display);
      if (error == EINTR) continue;
      throw std::runtime_error(std::string(operation) + ": " + strerror(error));
    }
    if (pollResult == 0) {
      wl_display_cancel_read(state.display);
      throw std::runtime_error(std::string(operation) + ": timed out");
    }
    if (fds[1].revents & (POLLIN | POLLERR | POLLHUP | POLLNVAL)) {
      wl_display_cancel_read(state.display);
      throw std::runtime_error(std::string(operation) + ": capture stopped");
    }
    if (fds[0].revents & POLLIN) {
      if (wl_display_read_events(state.display) < 0) {
        throw std::runtime_error(std::string(operation) + ": " + strerror(errno));
      }
    } else {
      wl_display_cancel_read(state.display);
    }
    if (fds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) {
      throw std::runtime_error(std::string(operation) + ": Wayland display disconnected");
    }
    if (wl_display_dispatch_pending(state.display) < 0) {
      throw std::runtime_error(std::string(operation) + ": " + strerror(errno));
    }
  }
}

void requireRoundtrip(CaptureState& state, const char* operation) {
  bool done = false;
  wl_callback* callback = wl_display_sync(state.display);
  if (!callback || wl_callback_add_listener(callback, &kSyncListener, &done) < 0) {
    if (callback) wl_callback_destroy(callback);
    throw std::runtime_error(std::string(operation) + ": cannot synchronize Wayland requests");
  }
  try {
    dispatchUntil(state, [&done] { return done; }, operation);
  } catch (...) {
    if (!done) wl_callback_destroy(callback);
    throw;
  }
}

int createMemfd() {
  const int fd = static_cast<int>(syscall(SYS_memfd_create, "gliff-capture",
                                          MFD_CLOEXEC));
  if (fd < 0) {
    throw std::runtime_error(std::string("memfd_create failed: ") + strerror(errno));
  }
  return fd;
}

void cleanup(CaptureState& state, ext_image_copy_capture_frame_v1* frame,
             wl_buffer* buffer, ext_image_copy_capture_session_v1* session,
             ext_image_capture_source_v1* source) {
  if (frame) ext_image_copy_capture_frame_v1_destroy(frame);
  if (buffer) wl_buffer_destroy(buffer);
  if (session) ext_image_copy_capture_session_v1_destroy(session);
  if (source) ext_image_capture_source_v1_destroy(source);
  if (state.captureManager) ext_image_copy_capture_manager_v1_destroy(state.captureManager);
  if (state.sourceManager) ext_output_image_capture_source_manager_v1_destroy(state.sourceManager);
  for (const auto& output : state.outputs) {
    if (output->proxy) wl_output_destroy(output->proxy);
  }
  if (state.shm) wl_shm_destroy(state.shm);
  if (state.registry) wl_registry_destroy(state.registry);
  if (state.display) wl_display_disconnect(state.display);
  if (state.stopFd >= 0) close(state.stopFd);
  state.stopFd = -1;
}

}  // namespace

struct OutputCapture::Impl {
  CaptureState state;
  ext_image_capture_source_v1* source = nullptr;
  ext_image_copy_capture_session_v1* session = nullptr;
  ext_image_copy_capture_frame_v1* frame = nullptr;
  wl_buffer* buffer = nullptr;
  int fd = -1;
  void* mapping = MAP_FAILED;
  size_t mappingSize = 0;
  quint32 stride = 0;
  quint32 bufferWidth = 0;
  quint32 bufferHeight = 0;
  quint32 bufferFormat = 0;
  bool usable = true;
  bool firstFrame = true;

  Impl(const QString& outputName, const QString& waylandDisplay) {
    if (outputName.isEmpty()) {
      throw std::invalid_argument("output name must not be empty");
    }
    state.stopFd = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    if (state.stopFd < 0) {
      throw std::runtime_error(std::string("eventfd failed: ") + strerror(errno));
    }
    state.wantedOutput = outputName;
    const auto displayBytes = waylandDisplay.toUtf8();
    if (displayBytes.isEmpty()) {
      close(state.stopFd);
      state.stopFd = -1;
      throw std::invalid_argument("Wayland display name must not be empty");
    }
    state.display = wl_display_connect(displayBytes.constData());
    if (!state.display) {
      close(state.stopFd);
      state.stopFd = -1;
      throw std::runtime_error("cannot connect to the Wayland display");
    }
    try {
      initialize();
    } catch (...) {
      release();
      throw;
    }
  }

  ~Impl() { release(); }

  void initialize() {
    state.registry = wl_display_get_registry(state.display);
    if (!state.registry ||
        wl_registry_add_listener(state.registry, &kRegistryListener, &state) < 0) {
      throw std::runtime_error("cannot read Wayland globals");
    }
    requireRoundtrip(state, "reading Wayland globals");
    // wl_output.name events are sent in response to the binds made above,
    // which the first sync cannot cover; roundtrip again so names arrive.
    requireRoundtrip(state, "receiving Wayland output names");
    if (!state.shm || !state.sourceManager || !state.captureManager) {
      throw std::runtime_error("compositor lacks wl_shm or image-copy-capture");
    }

    const auto selected = std::find_if(state.outputs.begin(), state.outputs.end(),
        [&state = state](const std::unique_ptr<CaptureState::Output>& output) {
          return output->name == state.wantedOutput;
        });
    if (selected == state.outputs.end()) {
      throw std::runtime_error("requested Wayland output is unavailable");
    }

    source = ext_output_image_capture_source_manager_v1_create_source(
        state.sourceManager, (*selected)->proxy);
    if (!source) throw std::runtime_error("cannot create output capture source");
    session = ext_image_copy_capture_manager_v1_create_session(
        state.captureManager, source,
        EXT_IMAGE_COPY_CAPTURE_MANAGER_V1_OPTIONS_PAINT_CURSORS);
    if (!session) throw std::runtime_error("cannot create output capture session");
    if (ext_image_copy_capture_session_v1_add_listener(session, &kSessionListener,
                                                       &state) < 0) {
      throw std::runtime_error("cannot listen for capture constraints");
    }
    requireRoundtrip(state, "reading capture constraints");
    if (!state.constraintsDone || state.frameFailed) {
      throw std::runtime_error("output capture session stopped before setup");
    }
    if (!state.width || !state.height || !state.hasShmFormat) {
      throw std::runtime_error("compositor offers no supported wl_shm capture format");
    }

    const quint64 rowBytes = static_cast<quint64>(state.width) * 4;
    const quint64 bytes = rowBytes * state.height;
    if (rowBytes > std::numeric_limits<quint32>::max() || bytes > kMaxCaptureBytes ||
        bytes > std::numeric_limits<off_t>::max()) {
      throw std::runtime_error("captured output exceeds Gliff's 512 MiB limit");
    }
    stride = static_cast<quint32>(rowBytes);
    bufferWidth = state.width;
    bufferHeight = state.height;
    bufferFormat = state.shmFormat;
    mappingSize = static_cast<size_t>(bytes);
    fd = createMemfd();
    if (ftruncate(fd, static_cast<off_t>(bytes)) < 0) {
      throw std::runtime_error(std::string("sizing capture buffer failed: ") + strerror(errno));
    }
    wl_shm_pool* pool = wl_shm_create_pool(state.shm, fd, static_cast<int>(bytes));
    if (!pool) throw std::runtime_error("cannot create wl_shm pool");
    buffer = wl_shm_pool_create_buffer(pool, 0, static_cast<int>(state.width),
                                       static_cast<int>(state.height),
                                       static_cast<int>(stride), state.shmFormat);
    wl_shm_pool_destroy(pool);
    if (!buffer) throw std::runtime_error("cannot create capture buffer");
    mapping = mmap(nullptr, mappingSize, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (mapping == MAP_FAILED) {
      throw std::runtime_error(std::string("mapping capture buffer failed: ") + strerror(errno));
    }
  }

  void release() {
    if (mapping != MAP_FAILED) munmap(mapping, mappingSize);
    if (fd >= 0) close(fd);
    cleanup(state, frame, buffer, session, source);
    frame = nullptr;
    buffer = nullptr;
    session = nullptr;
    source = nullptr;
    state.display = nullptr;
  }

  CapturedOutputFrame captureNext() {
    if (state.stopRequested.load(std::memory_order_acquire)) {
      throw std::runtime_error("capture stopped");
    }
    if (!usable) throw std::logic_error("output capture session is no longer usable");
    if (frame) throw std::logic_error("a capture frame is already in flight");
    state.frameReady = false;
    state.frameFailed = false;
    state.transform = 0;
    state.presentationHi = 0;
    state.presentationLo = 0;
    state.presentationNs = 0;
    frame = ext_image_copy_capture_session_v1_create_frame(session);
    if (!frame || ext_image_copy_capture_frame_v1_add_listener(frame, &kFrameListener,
                                                                &state) < 0) {
      if (frame) ext_image_copy_capture_frame_v1_destroy(frame);
      frame = nullptr;
      throw std::runtime_error("cannot create capture frame");
    }
    try {
      ext_image_copy_capture_frame_v1_attach_buffer(frame, buffer);
      ext_image_copy_capture_frame_v1_damage_buffer(
          frame, 0, 0, static_cast<qint32>(state.width), static_cast<qint32>(state.height));
      ext_image_copy_capture_frame_v1_capture(frame);
      dispatchUntil(state, [this] { return state.frameReady || state.frameFailed; },
                    "waiting for captured frame",
                    firstFrame ? std::optional(std::chrono::milliseconds(5000))
                               : std::nullopt);
      if (!state.frameReady || state.frameFailed) {
        throw std::runtime_error("compositor failed to capture output");
      }
      if (state.width != bufferWidth || state.height != bufferHeight ||
          !state.hasShmFormat || state.shmFormat != bufferFormat) {
        throw std::runtime_error("output capture constraints changed; recreate the capture session");
      }

      CapturedOutputFrame result;
      result.width = state.width;
      result.height = state.height;
      result.stride = stride;
      result.transform = state.transform;
      result.presentationTimeNs =
          ((static_cast<quint64>(state.presentationHi) << 32) | state.presentationLo) *
              1'000'000'000ULL +
          state.presentationNs;
      result.pixels = QByteArray(static_cast<const char*>(mapping),
                                 static_cast<qsizetype>(mappingSize));
      firstFrame = false;
      ext_image_copy_capture_frame_v1_destroy(frame);
      frame = nullptr;
      return result;
    } catch (...) {
      usable = false;
      ext_image_copy_capture_frame_v1_destroy(frame);
      frame = nullptr;
      throw;
    }
  }

  void requestStop() noexcept {
    state.stopRequested.store(true, std::memory_order_release);
    if (state.stopFd < 0) return;
    const std::uint64_t signal = 1;
    ssize_t result;
    do {
      result = write(state.stopFd, &signal, sizeof(signal));
    } while (result < 0 && errno == EINTR);
  }
};

OutputCapture::OutputCapture(const QString& outputName,
                             const QString& waylandDisplay)
    : m_impl(std::make_unique<Impl>(outputName, waylandDisplay)) {}

OutputCapture::~OutputCapture() = default;

CapturedOutputFrame OutputCapture::captureNext() { return m_impl->captureNext(); }

void OutputCapture::requestStop() noexcept { m_impl->requestStop(); }

}  // namespace gliff
