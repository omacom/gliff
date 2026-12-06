#pragma once

#include <QString>
#include <QtGlobal>

#include <memory>
#include <optional>
#include <vector>

namespace gliff {

struct KeymapNames {
  QString rules;
  QString model;
  QString layout;
  QString variant;
  std::optional<QString> options;
};

struct ModifierState {
  quint32 depressed = 0;
  quint32 latched = 0;
  quint32 locked = 0;
  quint32 group = 0;
  bool operator==(const ModifierState&) const = default;
};

[[nodiscard]] QString keymapFromNames(const KeymapNames& names);
[[nodiscard]] QString keyName(const QString& keymapText, quint32 evdevCode);

class KeyState final {
 public:
  static KeyState fromText(const QString& text);
  static KeyState defaultUs();

  KeyState(KeyState&&) noexcept;
  KeyState& operator=(KeyState&&) noexcept;
  ~KeyState();

  KeyState(const KeyState&) = delete;
  KeyState& operator=(const KeyState&) = delete;

  [[nodiscard]] const QString& text() const;
  [[nodiscard]] std::optional<ModifierState> update(quint32 evdevCode,
                                                    bool pressed);
  [[nodiscard]] ModifierState carryOver(const KeyState& old,
                                        const std::vector<quint32>& held);
  void reset();

 private:
  struct Impl;
  explicit KeyState(std::unique_ptr<Impl> impl);
  std::unique_ptr<Impl> m_impl;
};

}  // namespace gliff
