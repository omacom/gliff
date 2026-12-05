#pragma once

#include <QString>

#include <atomic>
#include <functional>
#include <memory>
#include <thread>

namespace gliff {

// Monitors wl_keyboard.keymap events on a dedicated Wayland connection.
// The callback runs on the watcher thread.
class KeymapWatcher final {
 public:
  using Callback = std::function<void(const QString&)>;

  explicit KeymapWatcher(Callback callback);
  ~KeymapWatcher();

  KeymapWatcher(const KeymapWatcher&) = delete;
  KeymapWatcher& operator=(const KeymapWatcher&) = delete;

  void stop();

 private:
  struct State;
  static void run(const std::shared_ptr<State>& state);

  std::shared_ptr<State> m_state;
  std::thread m_thread;
};

}  // namespace gliff
