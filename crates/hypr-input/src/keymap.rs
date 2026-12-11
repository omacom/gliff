//! xkb keymap construction and the per-session key state.

use std::collections::BTreeSet;

use xkbcommon::xkb;

use crate::{Error, Result};

#[derive(Debug, Clone, Default)]
pub struct KeymapNames {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
}

/// Compile a keymap from RMLVO names and return its text (format v1).
pub fn keymap_from_names(names: &KeymapNames) -> Result<String> {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(
        &ctx,
        &names.rules,
        &names.model,
        &names.layout,
        &names.variant,
        names.options.clone(),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| Error::Xkb(format!("cannot compile keymap {names:?}")))?;
    Ok(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
}

/// Name of the keysym `evdev_code` gives on its first level in the first
/// layout, e.g. `Control_L`.
pub fn key_name(text: &str, evdev_code: u32) -> Result<String> {
    let keymap = KeyState::from_text(text)?.keymap;
    let syms = keymap.key_get_syms_by_level(xkb::Keycode::new(evdev_code + 8), 0, 0);
    Ok(syms
        .first()
        .map_or_else(String::new, |s| xkb::keysym_get_name(*s)))
}

/// Tracks modifier state for the virtual keyboard from raw key events.
pub struct KeyState {
    pub keymap: xkb::Keymap,
    state: xkb::State,
    /// Keymap text uploaded to the virtual keyboard (with `repeat= No` on
    /// every key when remote repeat is disabled).
    pub text: String,
    /// Original keymap text before repeat stripping, for deduplicating
    /// unchanged `SetKeymap` updates.
    pub source_text: String,
    /// Evdev keycodes that repeated in the source keymap, used to ensure
    /// `InputCmd::KeyRepeat` never pulses modifiers or lock keys.
    repeatable: BTreeSet<u32>,
    last_mods: (u32, u32, u32, u32),
}

impl KeyState {
    pub fn from_text(text: &str) -> Result<Self> {
        Self::from_text_with_repeat(text, false)
    }

    pub fn from_text_with_repeat(text: &str, disable_repeat: bool) -> Result<Self> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let source = compile_keymap(&ctx, text)?;
        let repeatable = collect_repeatable(&source);
        let (keymap, upload_text) = if disable_repeat {
            strip_key_repeat(&ctx, &source)?
        } else {
            (source, text.to_owned())
        };
        let state = xkb::State::new(&keymap);
        Ok(Self {
            keymap,
            state,
            text: upload_text,
            source_text: text.to_owned(),
            repeatable,
            last_mods: (0, 0, 0, 0),
        })
    }

    #[cfg(test)]
    pub fn default_us() -> Result<Self> {
        Self::default_us_with_repeat(false)
    }

    pub fn default_us_with_repeat(disable_repeat: bool) -> Result<Self> {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })?;
        Self::from_text_with_repeat(&text, disable_repeat)
    }

    /// True when `evdev_code` repeated in the source keymap (false for
    /// modifiers, lock keys, and unknown codes).
    pub fn repeats(&self, evdev_code: u32) -> bool {
        self.repeatable.contains(&evdev_code)
    }

    /// Apply a key event. Returns the new `(depressed, latched, locked, group)`
    /// when it changed.
    pub fn update(&mut self, evdev_code: u32, pressed: bool) -> Option<(u32, u32, u32, u32)> {
        let dir = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        self.state
            .update_key(xkb::Keycode::new(evdev_code.saturating_add(8)), dir);
        let mods = self.mods();
        if mods != self.last_mods {
            self.last_mods = mods;
            Some(mods)
        } else {
            None
        }
    }

    /// Take over the state of `old`, a different keymap: its locked layout,
    /// the keys still `held`, then its locked modifiers (matched by name).
    /// Returns the resulting `(depressed, latched, locked, group)`.
    pub fn carry_over(
        &mut self,
        old: &KeyState,
        held: impl IntoIterator<Item = u32>,
    ) -> (u32, u32, u32, u32) {
        let layout = old.state.serialize_layout(xkb::STATE_LAYOUT_LOCKED);
        let layout = if layout < self.keymap.num_layouts() {
            layout
        } else {
            0
        };
        // Held keys are replayed in the carried layout, and before the
        // locked modifiers are set, so a held lock key does not count them
        // as its own and clear them on release.
        self.state.update_mask(0, 0, 0, 0, 0, layout);
        for code in held {
            self.state.update_key(
                xkb::Keycode::new(code.saturating_add(8)),
                xkb::KeyDirection::Down,
            );
        }
        let old_locked = old.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        let mut locked = 0;
        for i in 0..old.keymap.num_mods() {
            if old_locked & (1 << i) == 0 {
                continue;
            }
            let index = self.keymap.mod_get_index(old.keymap.mod_get_name(i));
            if index != xkb::MOD_INVALID {
                locked |= 1 << index;
            }
        }
        self.state.update_mask(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked,
            self.state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            layout,
        );
        self.last_mods = self.mods();
        self.last_mods
    }

    /// Lock or unlock Caps Lock and Num Lock, leaving the other modifiers
    /// and the layout alone. Returns the new `(depressed, latched, locked,
    /// group)`, to send even when unchanged here: Hyprland's
    /// `numlock_by_default` locks Num Lock on a new virtual keyboard.
    pub fn set_locks(&mut self, caps: bool, num: bool) -> (u32, u32, u32, u32) {
        let mut locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        for (name, on) in [(xkb::MOD_NAME_CAPS, caps), (xkb::MOD_NAME_NUM, num)] {
            let index = self.keymap.mod_get_index(name);
            if index == xkb::MOD_INVALID {
                continue;
            }
            if on {
                locked |= 1 << index;
            } else {
                locked &= !(1 << index);
            }
        }
        self.state.update_mask(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked,
            self.state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LOCKED),
        );
        self.last_mods = self.mods();
        self.last_mods
    }

    fn mods(&self) -> (u32, u32, u32, u32) {
        (
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        )
    }

    pub fn reset(&mut self) {
        self.state = xkb::State::new(&self.keymap);
        self.last_mods = (0, 0, 0, 0);
    }
}

fn compile_keymap(ctx: &xkb::Context, text: &str) -> Result<xkb::Keymap> {
    xkb::Keymap::new_from_string(
        ctx,
        text.to_owned(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| Error::Xkb("cannot compile keymap text".into()))
}

fn collect_repeatable(keymap: &xkb::Keymap) -> BTreeSet<u32> {
    let mut set = BTreeSet::new();
    keymap.key_for_each(|km, kc| {
        if km.key_repeats(kc) {
            let raw = kc.raw();
            if raw >= 8 {
                set.insert(raw - 8);
            }
        }
    });
    set
}

/// Produce a keymap identical to `source` except every key has `repeat= No`,
/// so Wayland clients on the remote start no repeat timer of their own for a
/// key the virtual keyboard holds. This does not reach every consumer:
/// Xwayland can keep the repeat settings it already had, and Hyprland
/// repeats `binde` binds from its own timer whatever the keymap says.
fn strip_key_repeat(ctx: &xkb::Context, source: &xkb::Keymap) -> Result<(xkb::Keymap, String)> {
    let canonical = source.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    let mut overrides = String::new();
    source.key_for_each(|km, kc| {
        if km.key_repeats(kc) {
            if let Some(name) = km.key_get_name(kc) {
                overrides.push_str("\toverride key <");
                overrides.push_str(name);
                overrides.push_str("> { repeat= No };\n");
            }
        }
    });
    if overrides.is_empty() {
        return Ok((compile_keymap(ctx, &canonical)?, canonical));
    }
    let close = find_symbols_close(&canonical)
        .ok_or_else(|| Error::Xkb("keymap has no xkb_symbols section".into()))?;
    let mut patched = String::with_capacity(canonical.len() + overrides.len());
    patched.push_str(&canonical[..close]);
    patched.push_str(&overrides);
    patched.push_str(&canonical[close..]);
    let compiled = compile_keymap(ctx, &patched)?;
    let text = compiled.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    Ok((compiled, text))
}

/// Byte offset of the closing `}` of the `xkb_symbols` block in a canonical
/// XKB v1 keymap string. The keyword counts only as a section of the keymap
/// itself: outside a string or `<...>` key name, directly inside
/// `xkb_keymap { ... }`, and not as part of a longer name, since a section
/// name or a key name may contain the same text or braces.
fn find_symbols_close(text: &str) -> Option<usize> {
    const KEYWORD: &[u8] = b"xkb_symbols";
    let name = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut in_string = false;
    // Set once the section keyword is found: its closing brace is the one
    // that returns to this depth.
    let mut section = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_string => {
                i += 2;
                continue;
            }
            b'"' => in_string = !in_string,
            _ if in_string => {}
            // XKB key names (`<...>`) can contain braces or quotes (e.g. `<}>`),
            // and never contain `>`.
            b'<' => {
                while i + 1 < bytes.len() && bytes[i] != b'>' {
                    i += 1;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if section && depth == 1 {
                    return Some(i);
                }
            }
            _ if !section
                && depth == 1
                && bytes[i..].starts_with(KEYWORD)
                && !(i > 0 && name(bytes[i - 1]))
                && !bytes.get(i + KEYWORD.len()).is_some_and(|&b| name(b)) =>
            {
                section = true;
                i += KEYWORD.len();
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_us_keymap_text() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(text.contains("xkb_keymap"));
        assert!(text.contains("xkb_symbols"));
    }

    #[test]
    fn shift_changes_modifiers() {
        let mut ks = KeyState::default_us().unwrap();
        const KEY_LEFTSHIFT: u32 = 42;
        let mods = ks
            .update(KEY_LEFTSHIFT, true)
            .expect("shift press changes mods");
        assert_ne!(mods.0, 0);
        assert!(ks.update(35, true).is_none());
        assert!(ks.update(35, false).is_none());
        let mods = ks
            .update(KEY_LEFTSHIFT, false)
            .expect("shift release changes mods");
        assert_eq!(mods.0, 0);
    }

    #[test]
    fn uploaded_keymap_options_apply() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            options: Some("ctrl:nocaps".into()),
            ..Default::default()
        })
        .unwrap();
        let mut ks = KeyState::from_text(&text).unwrap();
        let control = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        const KEY_CAPSLOCK: u32 = 58;
        let mods = ks
            .update(KEY_CAPSLOCK, true)
            .expect("caps press changes mods");
        assert_eq!(mods.0, control);
        assert_eq!(mods.2, 0);
    }

    #[test]
    fn set_locks_sets_num_lock_and_a_lock_key_still_toggles_it() {
        const KEY_NUMLOCK: u32 = 69;
        const KEY_LEFTCTRL: u32 = 29;
        let mut ks = KeyState::default_us().unwrap();
        let num = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_NUM);
        let control = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        ks.update(KEY_LEFTCTRL, true);
        let mods = ks.set_locks(false, true);
        assert_eq!((mods.0, mods.2), (control, num));
        assert_eq!(ks.set_locks(false, true), mods);
        ks.update(KEY_NUMLOCK, true);
        let mods = ks.update(KEY_NUMLOCK, false).expect("num lock release");
        assert_eq!(mods.2, 0);
    }

    #[test]
    fn set_locks_clears_and_leaves_other_locks_and_the_layout() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut ks = KeyState::from_text(&text).unwrap();
        let bit = |ks: &KeyState, name| 1 << ks.keymap.mod_get_index(name);
        let (caps, num, mod5) = (
            bit(&ks, xkb::MOD_NAME_CAPS),
            bit(&ks, xkb::MOD_NAME_NUM),
            bit(&ks, "Mod5"),
        );
        ks.state.update_mask(0, 0, mod5, 0, 0, 1);
        let mods = ks.set_locks(true, true);
        assert_eq!((mods.2, mods.3), (caps | num | mod5, 1));
        let mods = ks.set_locks(false, false);
        assert_eq!((mods.2, mods.3), (mod5, 1));
    }

    #[test]
    fn carry_over_keeps_locks_and_held_keys() {
        const KEY_CAPSLOCK: u32 = 58;
        const KEY_LEFTCTRL: u32 = 29;
        let mut old = KeyState::default_us().unwrap();
        old.update(KEY_CAPSLOCK, true);
        old.update(KEY_CAPSLOCK, false);
        old.update(KEY_LEFTCTRL, true);
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut new = KeyState::from_text(&text).unwrap();
        let (depressed, _, locked, _) = new.carry_over(&old, [KEY_LEFTCTRL]);
        let lock = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        let control = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        assert_eq!(locked, lock);
        assert_eq!(depressed, control);
        let mods = new.update(KEY_LEFTCTRL, false).expect("ctrl release");
        assert_eq!((mods.0, mods.2), (0, lock));
    }

    #[test]
    fn carry_over_replays_held_keys_in_the_locked_layout() {
        const KEY_RIGHTALT: u32 = 100;
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut old = KeyState::from_text(&text).unwrap();
        old.state.update_mask(0, 0, 0, 0, 0, 1);
        old.update(KEY_RIGHTALT, true);
        let mut new = KeyState::from_text(&text).unwrap();
        let (depressed, _, _, group) = new.carry_over(&old, [KEY_RIGHTALT]);
        let level3 = 1 << new.keymap.mod_get_index("Mod5");
        assert_eq!(group, 1);
        assert_eq!(depressed, level3);
    }

    #[test]
    fn carry_over_keeps_the_lock_of_a_held_lock_key() {
        const KEY_CAPSLOCK: u32 = 58;
        let mut old = KeyState::default_us().unwrap();
        old.update(KEY_CAPSLOCK, true);
        let mut new = KeyState::default_us().unwrap();
        let lock = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        assert_eq!(new.carry_over(&old, [KEY_CAPSLOCK]).2, lock);
        new.update(KEY_CAPSLOCK, false);
        assert_eq!(new.mods().2, lock);
    }

    #[test]
    fn strip_key_repeat_disables_all_keys_while_preserving_symbols_and_mods() {
        for names in [
            KeymapNames {
                layout: "us".into(),
                ..Default::default()
            },
            KeymapNames {
                layout: "us,de".into(),
                options: Some("ctrl:nocaps".into()),
                ..Default::default()
            },
            KeymapNames {
                layout: "fr".into(),
                ..Default::default()
            },
        ] {
            let source_text = keymap_from_names(&names).unwrap();
            let orig = KeyState::from_text(&source_text).unwrap();
            let stripped = KeyState::from_text_with_repeat(&source_text, true).unwrap();
            assert_eq!(stripped.source_text, source_text);

            // Re-parse the uploaded text as a Wayland client would.
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            let client_km = xkb::Keymap::new_from_string(
                &ctx,
                stripped.text.clone(),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("client parses stripped keymap");

            let mut had_repeatable = false;
            orig.keymap.key_for_each(|km, kc| {
                if km.key_repeats(kc) {
                    had_repeatable = true;
                }
                assert!(
                    !stripped.keymap.key_repeats(kc),
                    "server keymap still repeats {kc:?}"
                );
                assert!(
                    !client_km.key_repeats(kc),
                    "client keymap still repeats {kc:?}"
                );
                for layout in 0..km.num_layouts_for_key(kc) {
                    for level in 0..km.num_levels_for_key(kc, layout) {
                        assert_eq!(
                            client_km.key_get_syms_by_level(kc, layout, level),
                            km.key_get_syms_by_level(kc, layout, level),
                            "syms changed for {kc:?} layout {layout} level {level}"
                        );
                    }
                }
            });
            assert!(had_repeatable);

            // Regular typing keys are repeatable; modifiers are not.
            const KEY_A: u32 = 30;
            const KEY_BACKSPACE: u32 = 14;
            const KEY_LEFTSHIFT: u32 = 42;
            const KEY_LEFTCTRL: u32 = 29;
            assert!(stripped.repeats(KEY_A));
            assert!(stripped.repeats(KEY_BACKSPACE));
            assert!(!stripped.repeats(KEY_LEFTSHIFT));
            assert!(!stripped.repeats(KEY_LEFTCTRL));
        }
    }

    // A section name is free text, and a key may be named anything: neither
    // is the symbols section.
    #[test]
    fn repeat_is_stripped_when_names_contain_the_section_keyword() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })
        .unwrap();
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let canonical = compile_keymap(&ctx, &text)
            .unwrap()
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let name = canonical.find("xkb_keycodes \"").unwrap() + "xkb_keycodes \"".len();
        let end = name + canonical[name..].find('"').unwrap();
        let renamed = format!("{}xkb_symbols{}", &canonical[..name], &canonical[end..]);
        let aliased = canonical.replacen("alias <", "alias <xkb_symbols> = <AC01>;\n\talias <", 1);
        assert_ne!(aliased, canonical);
        let brace_key = canonical.replace("<AC01>", "<}>");
        assert_ne!(brace_key, canonical);
        for text in [renamed, aliased] {
            assert!(text.find("xkb_symbols").unwrap() < text.find("xkb_types").unwrap());
            let stripped = KeyState::from_text_with_repeat(&text, true).unwrap();
            stripped
                .keymap
                .key_for_each(|km, kc| assert!(!km.key_repeats(kc), "{kc:?} still repeats"));
            const KEY_A: u32 = 30;
            assert!(stripped.repeats(KEY_A));
        }
        let stripped = KeyState::from_text_with_repeat(&brace_key, true).unwrap();
        stripped
            .keymap
            .key_for_each(|km, kc| assert!(!km.key_repeats(kc), "{kc:?} still repeats"));
        const KEY_A: u32 = 30;
        assert!(stripped.repeats(KEY_A));
    }
}
