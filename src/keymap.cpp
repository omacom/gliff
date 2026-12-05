#include "keymap.h"

#include <xkbcommon/xkbcommon.h>

#include <array>
#include <cstdlib>
#include <limits>
#include <stdexcept>
#include <string>
#include <utility>

namespace gliff {
namespace {

std::string asUtf8(const QString& value) {
  return value.toUtf8().toStdString();
}

xkb_keycode_t xkbKeycode(quint32 evdevCode) {
  constexpr quint32 offset = 8;
  return evdevCode > std::numeric_limits<xkb_keycode_t>::max() - offset
             ? std::numeric_limits<xkb_keycode_t>::max()
             : static_cast<xkb_keycode_t>(evdevCode + offset);
}

}  // namespace

struct KeyState::Impl {
  explicit Impl(QString keymapText) : text(std::move(keymapText)) {
    context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    if (!context) {
      throw std::runtime_error("cannot create xkb context");
    }
    const QByteArray utf8 = text.toUtf8();
    keymap = xkb_keymap_new_from_string(context, utf8.constData(),
                                        XKB_KEYMAP_FORMAT_TEXT_V1,
                                        XKB_KEYMAP_COMPILE_NO_FLAGS);
    if (!keymap) {
      xkb_context_unref(context);
      context = nullptr;
      throw std::invalid_argument("cannot compile XKB keymap text");
    }
    state = xkb_state_new(keymap);
    if (!state) {
      xkb_keymap_unref(keymap);
      xkb_context_unref(context);
      keymap = nullptr;
      context = nullptr;
      throw std::runtime_error("cannot create XKB keyboard state");
    }
  }

  ~Impl() {
    if (state) xkb_state_unref(state);
    if (keymap) xkb_keymap_unref(keymap);
    if (context) xkb_context_unref(context);
  }

  [[nodiscard]] ModifierState modifiers() const {
    return {xkb_state_serialize_mods(state, XKB_STATE_MODS_DEPRESSED),
            xkb_state_serialize_mods(state, XKB_STATE_MODS_LATCHED),
            xkb_state_serialize_mods(state, XKB_STATE_MODS_LOCKED),
            xkb_state_serialize_layout(state, XKB_STATE_LAYOUT_EFFECTIVE)};
  }

  xkb_context* context = nullptr;
  xkb_keymap* keymap = nullptr;
  xkb_state* state = nullptr;
  QString text;
  ModifierState lastModifiers;
};

QString keymapFromNames(const KeymapNames& names) {
  xkb_context* context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
  if (!context) {
    throw std::runtime_error("cannot create xkb context");
  }
  const auto rules = asUtf8(names.rules);
  const auto model = asUtf8(names.model);
  const auto layout = asUtf8(names.layout);
  const auto variant = asUtf8(names.variant);
  const auto options = names.options ? asUtf8(*names.options) : std::string{};
  const xkb_rule_names ruleNames{
      rules.c_str(), model.c_str(), layout.c_str(), variant.c_str(),
      names.options ? options.c_str() : nullptr};
  xkb_keymap* keymap = xkb_keymap_new_from_names(
      context, &ruleNames, XKB_KEYMAP_COMPILE_NO_FLAGS);
  if (!keymap) {
    xkb_context_unref(context);
    throw std::invalid_argument("cannot compile XKB keymap names");
  }
  char* text = xkb_keymap_get_as_string(keymap, XKB_KEYMAP_FORMAT_TEXT_V1);
  if (!text) {
    xkb_keymap_unref(keymap);
    xkb_context_unref(context);
    throw std::runtime_error("cannot serialize XKB keymap");
  }
  const QString result = QString::fromUtf8(text);
  free(text);
  xkb_keymap_unref(keymap);
  xkb_context_unref(context);
  return result;
}

QString keyName(const QString& keymapText, quint32 evdevCode) {
  const QByteArray utf8 = keymapText.toUtf8();
  xkb_context* context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
  if (!context) {
    throw std::runtime_error("cannot create xkb context");
  }
  xkb_keymap* keymap = xkb_keymap_new_from_string(
      context, utf8.constData(), XKB_KEYMAP_FORMAT_TEXT_V1,
      XKB_KEYMAP_COMPILE_NO_FLAGS);
  if (!keymap) {
    xkb_context_unref(context);
    throw std::invalid_argument("cannot compile XKB keymap text");
  }
  const xkb_keysym_t* symbols = nullptr;
  const int count = xkb_keymap_key_get_syms_by_level(
      keymap, xkbKeycode(evdevCode), 0, 0, &symbols);
  QString result;
  if (count > 0 && symbols) {
    std::array<char, 128> name{};
    const int length = xkb_keysym_get_name(symbols[0], name.data(), name.size());
    if (length < 0) {
      xkb_keymap_unref(keymap);
      xkb_context_unref(context);
      throw std::runtime_error("cannot name XKB keysym");
    }
    result = QString::fromUtf8(name.data(), length);
  }
  xkb_keymap_unref(keymap);
  xkb_context_unref(context);
  return result;
}

KeyState KeyState::fromText(const QString& text) {
  return KeyState(std::make_unique<Impl>(text));
}

KeyState KeyState::defaultUs() {
  KeymapNames names;
  names.layout = QStringLiteral("us");
  return fromText(keymapFromNames(names));
}

KeyState::KeyState(std::unique_ptr<Impl> impl) : m_impl(std::move(impl)) {}
KeyState::KeyState(KeyState&&) noexcept = default;
KeyState& KeyState::operator=(KeyState&&) noexcept = default;
KeyState::~KeyState() = default;

const QString& KeyState::text() const { return m_impl->text; }

std::optional<ModifierState> KeyState::update(quint32 evdevCode, bool pressed) {
  xkb_state_update_key(m_impl->state, xkbKeycode(evdevCode),
                       pressed ? XKB_KEY_DOWN : XKB_KEY_UP);
  const auto current = m_impl->modifiers();
  if (current == m_impl->lastModifiers) {
    return std::nullopt;
  }
  m_impl->lastModifiers = current;
  return current;
}

ModifierState KeyState::carryOver(const KeyState& old,
                                  const std::vector<quint32>& held) {
  auto layout = xkb_state_serialize_layout(old.m_impl->state,
                                          XKB_STATE_LAYOUT_LOCKED);
  if (layout >= xkb_keymap_num_layouts(m_impl->keymap)) {
    layout = 0;
  }
  xkb_state_update_mask(m_impl->state, 0, 0, 0, 0, 0, layout);
  for (const auto code : held) {
    xkb_state_update_key(m_impl->state, xkbKeycode(code), XKB_KEY_DOWN);
  }

  const auto oldLocked = xkb_state_serialize_mods(old.m_impl->state,
                                                 XKB_STATE_MODS_LOCKED);
  xkb_mod_mask_t locked = 0;
  const auto count = xkb_keymap_num_mods(old.m_impl->keymap);
  for (xkb_mod_index_t index = 0; index < count && index < 32; ++index) {
    const auto bit = static_cast<xkb_mod_mask_t>(1U << index);
    if ((oldLocked & bit) == 0) {
      continue;
    }
    const char* name = xkb_keymap_mod_get_name(old.m_impl->keymap, index);
    if (!name) {
      continue;
    }
    const auto newIndex = xkb_keymap_mod_get_index(m_impl->keymap, name);
    if (newIndex != XKB_MOD_INVALID && newIndex < 32) {
      locked |= static_cast<xkb_mod_mask_t>(1U << newIndex);
    }
  }
  xkb_state_update_mask(
      m_impl->state,
      xkb_state_serialize_mods(m_impl->state, XKB_STATE_MODS_DEPRESSED),
      xkb_state_serialize_mods(m_impl->state, XKB_STATE_MODS_LATCHED), locked,
      xkb_state_serialize_layout(m_impl->state, XKB_STATE_LAYOUT_DEPRESSED),
      xkb_state_serialize_layout(m_impl->state, XKB_STATE_LAYOUT_LATCHED),
      layout);
  m_impl->lastModifiers = m_impl->modifiers();
  return m_impl->lastModifiers;
}

void KeyState::reset() {
  xkb_state_unref(m_impl->state);
  m_impl->state = xkb_state_new(m_impl->keymap);
  if (!m_impl->state) {
    throw std::runtime_error("cannot reset XKB keyboard state");
  }
  m_impl->lastModifiers = {};
}

}  // namespace gliff
