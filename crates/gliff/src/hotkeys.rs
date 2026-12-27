//! Chord parsing, shortcut release, and user-configured host-only hotkeys.
//!
//! Host-only hotkeys live in `$XDG_CONFIG_HOME/gliff/hotkeys.toml` (or the
//! path in `GLIFF_HOTKEYS`), separate from `config.toml` so saving machine
//! state never overwrites hand-edited bindings. Every matched binding is
//! handled locally by gliff and never forwarded to the remote machine.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gtk4::{gdk, glib};

const CHORD_MODS: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK
    .union(gdk::ModifierType::ALT_MASK)
    .union(gdk::ModifierType::SHIFT_MASK)
    .union(gdk::ModifierType::SUPER_MASK);

/// A modifier + key combination (modifiers may be empty for bare keys such as
/// `F11`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub mods: gdk::ModifierType,
    pub keyval: gdk::Key,
}

impl Chord {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let s = spec.trim();
        if s.is_empty() {
            return Err("empty hotkey".into());
        }
        let mut mods = gdk::ModifierType::empty();
        let mut keyval = None;
        for tok in s.split('+') {
            let raw = tok.trim();
            if raw.is_empty() {
                return Err(format!("empty token in hotkey '{spec}'"));
            }
            match raw.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods |= gdk::ModifierType::CONTROL_MASK,
                "alt" => mods |= gdk::ModifierType::ALT_MASK,
                "shift" => mods |= gdk::ModifierType::SHIFT_MASK,
                "super" | "logo" | "win" | "meta" => mods |= gdk::ModifierType::SUPER_MASK,
                _ => {
                    if keyval.is_some() {
                        return Err(format!("multiple keys in hotkey '{spec}'"));
                    }
                    keyval = Some(key_from_name(raw)?);
                }
            }
        }
        match keyval {
            Some(keyval) => Ok(Self { mods, keyval }),
            None => Err(format!("no key in hotkey '{spec}'")),
        }
    }

    pub fn matches(
        &self,
        keyval: gdk::Key,
        state: gdk::ModifierType,
        unshifted: Option<gdk::Key>,
    ) -> bool {
        (same_key(keyval, self.keyval) || unshifted.is_some_and(|base| same_key(base, self.keyval)))
            && (state & CHORD_MODS) == self.mods
    }

    pub fn same_chord(&self, other: &Self) -> bool {
        self.mods == other.mods && same_key(self.keyval, other.keyval)
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.mods.contains(gdk::ModifierType::CONTROL_MASK) {
            parts.push("Ctrl".to_string());
        }
        if self.mods.contains(gdk::ModifierType::ALT_MASK) {
            parts.push("Alt".to_string());
        }
        if self.mods.contains(gdk::ModifierType::SHIFT_MASK) {
            parts.push("Shift".to_string());
        }
        if self.mods.contains(gdk::ModifierType::SUPER_MASK) {
            parts.push("Super".to_string());
        }
        parts.push(key_display_name(self.keyval));
        parts.join("+")
    }
}

/// How the user releases captured shortcuts back to the local compositor.
#[derive(Clone, Debug)]
pub enum ReleaseHotkey {
    None,
    DoubleTap { keyval: gdk::Key, within: Duration },
    Chord(Chord),
}

impl ReleaseHotkey {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let s = spec.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("double-") || lower.starts_with("double:") {
            return Ok(Self::DoubleTap {
                keyval: key_from_name(&s[7..])?,
                within: Duration::from_millis(400),
            });
        }
        Chord::parse(s).map(Self::Chord)
    }

    /// True if this press is the release trigger. For a double-tap it records
    /// the tap time and returns true only on the quick second press, so the
    /// first tap still reaches the remote.
    pub fn matches(
        &self,
        keyval: gdk::Key,
        state: gdk::ModifierType,
        unshifted: Option<gdk::Key>,
        last_tap: &RefCell<Option<Instant>>,
    ) -> bool {
        match self {
            Self::None => false,
            Self::Chord(chord) => chord.matches(keyval, state, unshifted),
            Self::DoubleTap { keyval: k, within } => {
                if !same_key(keyval, *k) && !unshifted.is_some_and(|base| same_key(base, *k)) {
                    return false;
                }
                let now = Instant::now();
                let mut lt = last_tap.borrow_mut();
                match *lt {
                    Some(prev) if now.duration_since(prev) <= *within => {
                        *lt = None;
                        true
                    }
                    _ => {
                        *lt = Some(now);
                        false
                    }
                }
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::None => "release disabled".into(),
            Self::DoubleTap { keyval, .. } => format!("double-tap {}", key_display_name(*keyval)),
            Self::Chord(chord) => chord.describe(),
        }
    }
}

/// Local actions that a host-only hotkey can trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    ToggleFullscreen,
    NewConnection,
    NextTab,
    PrevTab,
    Disconnect,
    ForgetMachine,
    MoveTabLeft,
    MoveTabRight,
    ConnectMachine(String),
}

impl HostAction {
    /// Whether holding the chord down should trigger OS key-repeat events.
    /// Toggle and destructive actions do not repeat while held.
    pub fn repeats(&self) -> bool {
        matches!(
            self,
            Self::NextTab | Self::PrevTab | Self::MoveTabLeft | Self::MoveTabRight
        )
    }

    pub fn dispatch(&self, target: &mut impl HostTarget) {
        match self {
            Self::ToggleFullscreen => target.toggle_fullscreen(),
            Self::NewConnection => target.new_connection(),
            Self::NextTab => target.next_tab(),
            Self::PrevTab => target.prev_tab(),
            Self::Disconnect => target.disconnect(),
            Self::ForgetMachine => target.forget_machine(),
            Self::MoveTabLeft => target.move_tab_left(),
            Self::MoveTabRight => target.move_tab_right(),
            Self::ConnectMachine(machine) => target.connect_machine(machine),
        }
    }
}

/// Sink for executing host-only actions; implemented by the UI and by unit tests.
pub trait HostTarget {
    fn toggle_fullscreen(&mut self);
    fn new_connection(&mut self);
    fn next_tab(&mut self);
    fn prev_tab(&mut self);
    fn disconnect(&mut self);
    fn forget_machine(&mut self);
    fn move_tab_left(&mut self);
    fn move_tab_right(&mut self);
    fn connect_machine(&mut self, machine: &str);
}

/// User-configured host-only hotkeys loaded from `hotkeys.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostHotkeys {
    bindings: Vec<(Chord, HostAction)>,
}

impl HostHotkeys {
    /// Where the client reads host-only hotkeys: `GLIFF_HOTKEYS` if set and
    /// non-empty, otherwise `~/.config/gliff/hotkeys.toml`.
    pub fn default_path() -> PathBuf {
        let env = std::env::var_os("GLIFF_HOTKEYS");
        Self::path_from_env(env.as_deref(), &glib::user_config_dir())
    }

    pub fn path_from_env(env: Option<&OsStr>, config_dir: &Path) -> PathBuf {
        match env {
            Some(path) if !path.is_empty() => PathBuf::from(path),
            _ => config_dir.join("gliff").join("hotkeys.toml"),
        }
    }

    /// Load host-only hotkeys from `path`. A missing file silently falls back
    /// to no bindings; malformed TOML or invalid entries log a warning and are
    /// ignored so startup never breaks.
    pub fn load(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                warn_config(path, &format!("cannot read hotkeys config: {e}"));
                return Self::default();
            }
        };
        let (hotkeys, warnings) = Self::parse(&text);
        for warning in warnings {
            warn_config(path, &warning);
        }
        hotkeys
    }

    /// Parse `hotkeys.toml` contents, returning all valid bindings plus any
    /// warnings for invalid entries or syntax errors.
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let root: toml::Table = match toml::from_str(text) {
            Ok(table) => table,
            Err(e) => {
                warnings.push(format!("cannot parse hotkeys TOML: {e}"));
                return (Self::default(), warnings);
            }
        };

        let mut bindings: Vec<(Chord, HostAction)> = Vec::new();
        for (key, value) in root {
            if key != "hotkeys" {
                warnings.push(format!("ignoring unknown top-level key '{key}'"));
                continue;
            }
            let Some(table) = value.as_table() else {
                warnings.push("'hotkeys' must be a TOML table".into());
                continue;
            };
            for (raw_chord, raw_action) in table {
                let chord = match Chord::parse(raw_chord) {
                    Ok(c) => c,
                    Err(e) => {
                        warnings.push(format!("ignoring hotkey '{raw_chord}': {e}"));
                        continue;
                    }
                };
                let action = match parse_action(raw_action) {
                    Ok(a) => a,
                    Err(e) => {
                        warnings.push(format!("ignoring hotkey '{raw_chord}': {e}"));
                        continue;
                    }
                };
                if let Some(existing) = bindings.iter_mut().find(|(c, _)| c.same_chord(&chord)) {
                    warnings.push(format!(
                        "duplicate hotkey '{raw_chord}'; overriding previous binding"
                    ));
                    existing.1 = action;
                } else {
                    bindings.push((chord, action));
                }
            }
        }

        (Self { bindings }, warnings)
    }

    pub fn lookup(
        &self,
        keyval: gdk::Key,
        state: gdk::ModifierType,
        unshifted: Option<gdk::Key>,
    ) -> Option<&HostAction> {
        self.bindings
            .iter()
            .find(|(chord, _)| chord.matches(keyval, state, unshifted))
            .map(|(_, action)| action)
    }

    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
}

/// Decision for a single key-press event in the host-hotkey interceptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyDecision {
    /// Not a host-only hotkey: proceed to remote forwarding or GTK handling.
    PassThrough,
    /// Intercepted and suppressed (e.g. OS key-repeat of a non-repeatable
    /// hotkey, or repeat after releasing the chord's modifier).
    Swallow,
    /// Matched a host-only hotkey: release held remote keys and run the action.
    Trigger(HostAction),
}

/// Tracks hardware keycodes and latched actions currently held from matched
/// host-only hotkeys so OS key-repeat neither double-toggles actions, switches
/// actions, nor leaks stray keys when a modifier is released first.
#[derive(Default)]
pub struct HostKeyState {
    held_keycodes: BTreeMap<u32, HostAction>,
}

impl HostKeyState {
    pub fn handle_press(
        &mut self,
        hotkeys: &HostHotkeys,
        keycode: u32,
        keyval: gdk::Key,
        state: gdk::ModifierType,
        unshifted: Option<gdk::Key>,
    ) -> KeyDecision {
        let matched = hotkeys.lookup(keyval, state, unshifted);
        if let Some(latched) = self.held_keycodes.get(&keycode) {
            return if matched == Some(latched) && latched.repeats() {
                KeyDecision::Trigger(latched.clone())
            } else {
                KeyDecision::Swallow
            };
        }
        if let Some(action) = matched {
            self.held_keycodes.insert(keycode, action.clone());
            KeyDecision::Trigger(action.clone())
        } else {
            KeyDecision::PassThrough
        }
    }

    pub fn handle_release(&mut self, keycode: u32) -> bool {
        self.held_keycodes.remove(&keycode).is_some()
    }

    pub fn clear(&mut self) {
        self.held_keycodes.clear();
    }
}

fn warn_config(path: &Path, message: &str) {
    if tracing::enabled!(tracing::Level::WARN) {
        tracing::warn!(path = %path.display(), "{message}");
    } else {
        eprintln!("gliff: warning: {}: {message}", path.display());
    }
}

fn parse_action(value: &toml::Value) -> Result<HostAction, String> {
    match value {
        toml::Value::String(s) => parse_action_str(s),
        toml::Value::Table(tbl) => parse_action_table(tbl),
        _ => Err("action must be a string or table".into()),
    }
}

fn parse_action_str(raw: &str) -> Result<HostAction, String> {
    let s = raw.trim();
    if let Some((_, tail)) = s
        .split_once(':')
        .filter(|(head, _)| normalize_action_name(head) == "connect_machine")
    {
        let machine = tail.trim();
        if machine.is_empty() {
            return Err("connect_machine requires a non-empty machine name".into());
        }
        return Ok(HostAction::ConnectMachine(machine.to_string()));
    }
    match normalize_action_name(s).as_str() {
        "toggle_fullscreen" => Ok(HostAction::ToggleFullscreen),
        "new_connection" => Ok(HostAction::NewConnection),
        "next_tab" => Ok(HostAction::NextTab),
        "prev_tab" => Ok(HostAction::PrevTab),
        "disconnect" => Ok(HostAction::Disconnect),
        "forget_machine" => Ok(HostAction::ForgetMachine),
        "move_tab_left" => Ok(HostAction::MoveTabLeft),
        "move_tab_right" => Ok(HostAction::MoveTabRight),
        "connect_machine" => Err("connect_machine requires a machine name".into()),
        _ => Err(format!("unknown action '{raw}'")),
    }
}

fn parse_action_table(tbl: &toml::Table) -> Result<HostAction, String> {
    let Some(action_name) = tbl.get("action").and_then(toml::Value::as_str) else {
        return Err("action table must have a string 'action' field".into());
    };
    for key in tbl.keys() {
        if key != "action" && key != "machine" {
            return Err(format!("unknown field '{key}' in action table"));
        }
    }
    if normalize_action_name(action_name) == "connect_machine" {
        let Some(machine) = tbl.get("machine").and_then(toml::Value::as_str) else {
            return Err("connect_machine requires a string 'machine' field".into());
        };
        let machine = machine.trim();
        if machine.is_empty() {
            return Err("connect_machine requires a non-empty 'machine' field".into());
        }
        return Ok(HostAction::ConnectMachine(machine.to_string()));
    }
    if tbl.contains_key("machine") {
        return Err(format!(
            "action '{action_name}' does not take a 'machine' field"
        ));
    }
    parse_action_str(action_name)
}

fn normalize_action_name(s: &str) -> String {
    s.trim().to_ascii_lowercase().replace('-', "_")
}

fn key_display_name(k: gdk::Key) -> String {
    let n = k
        .name()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "?".into());
    if n == "Escape" {
        "Esc".into()
    } else {
        n
    }
}

/// True if a pressed keyval is the hotkey's key. GTK reports the keyval with
/// Shift and Caps Lock applied, so Ctrl+Shift+q arrives as `Q` and Shift+Tab
/// as `ISO_Left_Tab`; normalize those direct keyvals. The event handler also
/// translates the hardware key without Shift/Lock for punctuation keys.
fn same_key(pressed: gdk::Key, key: gdk::Key) -> bool {
    let unshifted = |k: gdk::Key| {
        if k == gdk::Key::ISO_Left_Tab {
            gdk::Key::Tab
        } else {
            k.to_lower()
        }
    };
    unshifted(pressed) == unshifted(key)
}

/// Resolve a key name to a `gdk::Key`, accepting lower-case, upper-case, and
/// common aliases.
fn key_from_name(name: &str) -> Result<gdk::Key, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(format!("unknown key '{name}'"));
    }
    let lower = n.to_ascii_lowercase();
    let alias = match lower.as_str() {
        "esc" => Some("Escape"),
        "enter" | "return" => Some("Return"),
        "space" => Some("space"),
        "tab" => Some("Tab"),
        "backspace" => Some("BackSpace"),
        "del" | "delete" => Some("Delete"),
        "ins" | "insert" => Some("Insert"),
        "pgup" | "pageup" | "page_up" | "page-up" => Some("Page_Up"),
        "pgdn" | "pgdown" | "pagedown" | "page_down" | "page-down" => Some("Page_Down"),
        "-" => Some("minus"),
        "=" => Some("equal"),
        "," => Some("comma"),
        "." => Some("period"),
        "/" => Some("slash"),
        "\\" => Some("backslash"),
        "[" => Some("bracketleft"),
        "]" => Some("bracketright"),
        ";" => Some("semicolon"),
        "'" => Some("apostrophe"),
        "`" => Some("grave"),
        _ => None,
    };
    let title = {
        let mut c = lower.chars();
        c.next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
    };
    for cand in alias.into_iter().chain([n, lower.as_str(), title.as_str()]) {
        if let Some(k) = gdk::Key::from_name(cand) {
            return Ok(k);
        }
    }
    Err(format!("unknown key '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_chord_and_double_and_none() {
        assert!(matches!(
            ReleaseHotkey::parse("none").unwrap(),
            ReleaseHotkey::None
        ));
        assert!(matches!(
            ReleaseHotkey::parse("").unwrap(),
            ReleaseHotkey::None
        ));

        match ReleaseHotkey::parse("shift+escape").unwrap() {
            ReleaseHotkey::Chord(Chord { mods, keyval }) => {
                assert_eq!(mods, gdk::ModifierType::SHIFT_MASK);
                assert_eq!(keyval, gdk::Key::Escape);
            }
            _ => panic!("expected chord"),
        }

        match ReleaseHotkey::parse("Ctrl+Alt+q").unwrap() {
            ReleaseHotkey::Chord(Chord { mods, .. }) => {
                assert!(mods.contains(gdk::ModifierType::CONTROL_MASK));
                assert!(mods.contains(gdk::ModifierType::ALT_MASK));
            }
            _ => panic!("expected chord"),
        }

        assert!(matches!(
            ReleaseHotkey::parse("double-escape").unwrap(),
            ReleaseHotkey::DoubleTap { .. }
        ));
        assert!(ReleaseHotkey::parse("ctrl+alt").is_err());
    }

    #[test]
    fn chord_matches_only_with_exact_mods() {
        let hk = ReleaseHotkey::parse("shift+escape").unwrap();
        let lt = RefCell::new(None);
        assert!(hk.matches(gdk::Key::Escape, gdk::ModifierType::SHIFT_MASK, None, &lt));
        // Bare Escape, no Shift: not a match (so it reaches the remote).
        assert!(!hk.matches(gdk::Key::Escape, gdk::ModifierType::empty(), None, &lt));
        // Extra lock bits are ignored.
        assert!(hk.matches(
            gdk::Key::Escape,
            gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::LOCK_MASK,
            None,
            &lt
        ));
    }

    #[test]
    fn chord_matches_the_shifted_keyval() {
        let lt = RefCell::new(None);
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let alt = gdk::ModifierType::ALT_MASK;
        let shift = gdk::ModifierType::SHIFT_MASK;
        // GTK reports Ctrl+Shift+q as Q, and Shift+Tab as ISO_Left_Tab.
        let hk = ReleaseHotkey::parse("ctrl+shift+q").unwrap();
        assert!(hk.matches(gdk::Key::Q, ctrl | shift, None, &lt));
        let hk = ReleaseHotkey::parse("shift+tab").unwrap();
        assert!(hk.matches(gdk::Key::ISO_Left_Tab, shift, None, &lt));
        // Caps Lock turns q into Q as well.
        let hk = ReleaseHotkey::parse("ctrl+alt+q").unwrap();
        let lock = gdk::ModifierType::LOCK_MASK;
        assert!(hk.matches(gdk::Key::Q, ctrl | alt | lock, None, &lt));
        assert!(!hk.matches(gdk::Key::W, ctrl | alt, None, &lt));
    }

    #[test]
    fn shifted_punctuation_matches_its_unshifted_hardware_key() {
        let lt = RefCell::new(None);
        let mods = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        for (spec, shifted, base) in [
            ("ctrl+shift+1", gdk::Key::exclam, gdk::Key::_1),
            (
                "ctrl+shift+bracketleft",
                gdk::Key::braceleft,
                gdk::Key::bracketleft,
            ),
        ] {
            let hotkey = ReleaseHotkey::parse(spec).unwrap();
            assert!(hotkey.matches(shifted, mods, Some(base), &lt));
            assert!(!hotkey.matches(shifted, mods, None, &lt));
        }
    }

    #[test]
    fn double_tap_needs_two_quick_presses() {
        let hk = ReleaseHotkey::parse("double-escape").unwrap();
        let lt = RefCell::new(None);
        let none = gdk::ModifierType::empty();
        assert!(!hk.matches(gdk::Key::Escape, none, None, &lt)); // first tap forwarded
        assert!(hk.matches(gdk::Key::Escape, none, None, &lt)); // quick second releases
        assert!(!hk.matches(gdk::Key::Escape, none, None, &lt)); // counter reset
    }

    #[test]
    fn chord_parses_function_keys_arrows_and_aliases() {
        let f11 = Chord::parse("f11").unwrap();
        assert_eq!(f11.mods, gdk::ModifierType::empty());
        assert_eq!(f11.keyval, gdk::Key::F11);
        assert!(f11.matches(gdk::Key::F11, gdk::ModifierType::empty(), None));
        assert!(!f11.matches(gdk::Key::F11, gdk::ModifierType::SHIFT_MASK, None));

        let super_f1 = Chord::parse("Super+F1").unwrap();
        assert_eq!(super_f1.mods, gdk::ModifierType::SUPER_MASK);
        assert_eq!(super_f1.keyval, gdk::Key::F1);

        let left = Chord::parse("ctrl+shift+LEFT").unwrap();
        assert_eq!(
            left.mods,
            gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
        );
        assert_eq!(left.keyval, gdk::Key::Left);

        assert_eq!(Chord::parse("alt+pgup").unwrap().keyval, gdk::Key::Page_Up);
        assert_eq!(
            Chord::parse("super+backspace").unwrap().keyval,
            gdk::Key::BackSpace
        );
        assert_eq!(
            Chord::parse("ctrl+[").unwrap().keyval,
            gdk::Key::bracketleft
        );
        assert_eq!(Chord::parse("ctrl+enter").unwrap().keyval, gdk::Key::Return);

        for invalid in [
            "",
            "ctrl+alt",
            "ctrl+",
            "+a",
            "ctrl++a",
            "ctrl+a+b",
            "super+nope",
        ] {
            assert!(
                Chord::parse(invalid).is_err(),
                "expected err for '{invalid}'"
            );
        }
    }

    #[test]
    fn parse_valid_toml_with_all_actions() {
        let toml = r#"
[hotkeys]
"f11" = "toggle_fullscreen"
"super+t" = "new_connection"
"ctrl+tab" = "next_tab"
"ctrl+shift+tab" = "prev_tab"
"super+w" = "disconnect"
"super+shift+w" = "forget_machine"
"ctrl+shift+left" = "move_tab_left"
"ctrl+shift+right" = "move_tab_right"
"super+1" = { action = "connect_machine", machine = "alice@workstation" }
"super+2" = "connect_machine:127.0.0.1:9070"
"alt+f12" = "toggle-fullscreen"
"#;
        let (hotkeys, warnings) = HostHotkeys::parse(toml);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(!hotkeys.is_empty());

        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let shift = gdk::ModifierType::SHIFT_MASK;
        let sup = gdk::ModifierType::SUPER_MASK;
        let alt = gdk::ModifierType::ALT_MASK;
        let none = gdk::ModifierType::empty();

        assert_eq!(
            hotkeys.lookup(gdk::Key::F11, none, None),
            Some(&HostAction::ToggleFullscreen)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::t, sup, None),
            Some(&HostAction::NewConnection)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::Tab, ctrl, None),
            Some(&HostAction::NextTab)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::ISO_Left_Tab, ctrl | shift, None),
            Some(&HostAction::PrevTab)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::w, sup, None),
            Some(&HostAction::Disconnect)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::W, sup | shift, None),
            Some(&HostAction::ForgetMachine)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::Left, ctrl | shift, None),
            Some(&HostAction::MoveTabLeft)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::Right, ctrl | shift, None),
            Some(&HostAction::MoveTabRight)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::_1, sup, None),
            Some(&HostAction::ConnectMachine("alice@workstation".into()))
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::from_name("2").unwrap(), sup, None),
            Some(&HostAction::ConnectMachine("127.0.0.1:9070".into()))
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::F12, alt, None),
            Some(&HostAction::ToggleFullscreen)
        );
    }

    #[test]
    fn parse_empty_and_malformed_toml_gracefully() {
        let (empty, warnings) = HostHotkeys::parse("");
        assert!(empty.is_empty());
        assert!(warnings.is_empty());

        let (broken, warnings) = HostHotkeys::parse("[hotkeys\nnot valid toml");
        assert!(broken.is_empty());
        assert_eq!(warnings.len(), 1);

        let (bad_section, warnings) = HostHotkeys::parse("hotkeys = \"oops\"");
        assert!(bad_section.is_empty());
        assert_eq!(warnings.len(), 1);

        let mixed = r#"
unexpected = true

[hotkeys]
"f11" = "toggle_fullscreen"
"ctrl+alt" = "next_tab"
"super+badkey" = "next_tab"
"super+a" = "not_an_action"
"super+b" = "connect_machine"
"super+c" = "connect_machine:   "
"super+d" = { action = "connect_machine" }
"super+e" = { action = "connect_machine", machine = "  " }
"super+g" = { action = "connect_machine", host = "alice@box" }
"super+h" = { action = "toggle_fullscreen", machine = "alice@box" }
"super+i" = 42
"super+t" = "new_connection"
"#;
        let (hotkeys, warnings) = HostHotkeys::parse(mixed);
        // Valid entries survive alongside invalid ones.
        assert_eq!(
            hotkeys.lookup(gdk::Key::F11, gdk::ModifierType::empty(), None),
            Some(&HostAction::ToggleFullscreen)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::t, gdk::ModifierType::SUPER_MASK, None),
            Some(&HostAction::NewConnection)
        );
        assert_eq!(
            hotkeys.lookup(gdk::Key::a, gdk::ModifierType::SUPER_MASK, None),
            None
        );
        assert_eq!(warnings.len(), 11);
    }

    #[test]
    fn parse_warns_on_duplicate_normalized_chords() {
        let toml = r#"
[hotkeys]
"Ctrl+F" = "toggle_fullscreen"
"ctrl+f" = "new_connection"
"#;
        let (hotkeys, warnings) = HostHotkeys::parse(toml);
        assert_eq!(warnings.len(), 1);
        assert_eq!(hotkeys.bindings.len(), 1);
        assert_eq!(
            hotkeys.lookup(gdk::Key::f, gdk::ModifierType::CONTROL_MASK, None),
            Some(&HostAction::NewConnection)
        );
    }

    #[test]
    fn path_from_env_uses_override_or_default() {
        let base = Path::new("/home/alice/.config");
        assert_eq!(
            HostHotkeys::path_from_env(None, base),
            PathBuf::from("/home/alice/.config/gliff/hotkeys.toml")
        );
        assert_eq!(
            HostHotkeys::path_from_env(Some(OsStr::new("")), base),
            PathBuf::from("/home/alice/.config/gliff/hotkeys.toml")
        );
        assert_eq!(
            HostHotkeys::path_from_env(Some(OsStr::new("/tmp/custom.toml")), base),
            PathBuf::from("/tmp/custom.toml")
        );
    }

    #[test]
    fn load_missing_valid_and_malformed_files() {
        let dir = std::env::temp_dir().join(format!("gliff-hotkeys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("hotkeys.toml");

        assert!(HostHotkeys::load(&path).is_empty());

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "[hotkeys]\n\"f11\" = \"toggle_fullscreen\"\n").unwrap();
        let loaded = HostHotkeys::load(&path);
        assert_eq!(
            loaded.lookup(gdk::Key::F11, gdk::ModifierType::empty(), None),
            Some(&HostAction::ToggleFullscreen)
        );

        std::fs::write(&path, "not valid [ toml").unwrap();
        assert!(HostHotkeys::load(&path).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct MockTarget {
        events: Vec<String>,
    }

    impl HostTarget for MockTarget {
        fn toggle_fullscreen(&mut self) {
            self.events.push("toggle_fullscreen".into());
        }
        fn new_connection(&mut self) {
            self.events.push("new_connection".into());
        }
        fn next_tab(&mut self) {
            self.events.push("next_tab".into());
        }
        fn prev_tab(&mut self) {
            self.events.push("prev_tab".into());
        }
        fn disconnect(&mut self) {
            self.events.push("disconnect".into());
        }
        fn forget_machine(&mut self) {
            self.events.push("forget_machine".into());
        }
        fn move_tab_left(&mut self) {
            self.events.push("move_tab_left".into());
        }
        fn move_tab_right(&mut self) {
            self.events.push("move_tab_right".into());
        }
        fn connect_machine(&mut self, machine: &str) {
            self.events.push(format!("connect_machine:{machine}"));
        }
    }

    #[test]
    fn key_state_suppresses_repeat_on_toggle_and_modifier_release() {
        let (hotkeys, warnings) = HostHotkeys::parse(
            r#"
[hotkeys]
"super+f" = "toggle_fullscreen"
"ctrl+tab" = "next_tab"
"super+w" = "disconnect"
"#,
        );
        assert!(warnings.is_empty());

        let mut state = HostKeyState::default();
        let sup = gdk::ModifierType::SUPER_MASK;
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let none = gdk::ModifierType::empty();

        // First press triggers toggle_fullscreen; OS key-repeat is swallowed.
        assert_eq!(
            state.handle_press(&hotkeys, 41, gdk::Key::f, sup, None),
            KeyDecision::Trigger(HostAction::ToggleFullscreen)
        );
        assert_eq!(
            state.handle_press(&hotkeys, 41, gdk::Key::f, sup, None),
            KeyDecision::Swallow
        );
        // Releasing Super while still holding F must not leak stray `f` repeats.
        assert_eq!(
            state.handle_press(&hotkeys, 41, gdk::Key::f, none, None),
            KeyDecision::Swallow
        );
        // After releasing F, plain `f` passes through and Super+F triggers again.
        assert!(state.handle_release(41));
        assert!(!state.handle_release(41));
        assert_eq!(
            state.handle_press(&hotkeys, 41, gdk::Key::f, none, None),
            KeyDecision::PassThrough
        );
        assert_eq!(
            state.handle_press(&hotkeys, 41, gdk::Key::f, sup, None),
            KeyDecision::Trigger(HostAction::ToggleFullscreen)
        );
        // Losing window focus clears held keycodes so the next press works.
        state.clear();
        assert_eq!(
            state.handle_press(&hotkeys, 41, gdk::Key::f, sup, None),
            KeyDecision::Trigger(HostAction::ToggleFullscreen)
        );
        state.handle_release(41);

        // Destructive actions never repeat while held.
        assert_eq!(
            state.handle_press(&hotkeys, 25, gdk::Key::w, sup, None),
            KeyDecision::Trigger(HostAction::Disconnect)
        );
        assert_eq!(
            state.handle_press(&hotkeys, 25, gdk::Key::w, sup, None),
            KeyDecision::Swallow
        );
        state.handle_release(25);

        // Tab cycling allows OS repeat while the chord stays held.
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::Tab, ctrl, None),
            KeyDecision::Trigger(HostAction::NextTab)
        );
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::Tab, ctrl, None),
            KeyDecision::Trigger(HostAction::NextTab)
        );
        // Releasing Ctrl while Tab repeats swallows instead of leaking Tab.
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::Tab, none, None),
            KeyDecision::Swallow
        );
        state.handle_release(23);
    }

    #[test]
    fn key_state_swallows_repeat_when_modifier_change_matches_another_binding() {
        let (hotkeys, warnings) = HostHotkeys::parse(
            r#"
[hotkeys]
"ctrl+tab" = "next_tab"
"ctrl+shift+tab" = "prev_tab"
"#,
        );
        assert!(warnings.is_empty());

        let mut state = HostKeyState::default();
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let ctrl_shift = ctrl | gdk::ModifierType::SHIFT_MASK;

        // Initial Ctrl+Shift+Tab press triggers prev_tab, and holding it repeats prev_tab.
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::ISO_Left_Tab, ctrl_shift, None),
            KeyDecision::Trigger(HostAction::PrevTab)
        );
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::ISO_Left_Tab, ctrl_shift, None),
            KeyDecision::Trigger(HostAction::PrevTab)
        );
        // Releasing Shift while Ctrl+Tab repeats swallows instead of reversing.
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::Tab, ctrl, None),
            KeyDecision::Swallow
        );
        // Releasing Tab clears the latch so a fresh Ctrl+Tab triggers next_tab.
        assert!(state.handle_release(23));
        assert_eq!(
            state.handle_press(&hotkeys, 23, gdk::Key::Tab, ctrl, None),
            KeyDecision::Trigger(HostAction::NextTab)
        );
    }

    #[test]
    fn action_dispatch_routes_every_action_without_wayland() {
        let (hotkeys, warnings) = HostHotkeys::parse(
            r#"
[hotkeys]
"f11" = "toggle_fullscreen"
"super+t" = "new_connection"
"ctrl+tab" = "next_tab"
"ctrl+shift+tab" = "prev_tab"
"super+w" = "disconnect"
"super+shift+w" = "forget_machine"
"ctrl+shift+left" = "move_tab_left"
"ctrl+shift+right" = "move_tab_right"
"ctrl+shift+1" = { action = "connect_machine", machine = "alice@dev" }
"#,
        );
        assert!(warnings.is_empty());

        let mut state = HostKeyState::default();
        let mut target = MockTarget::default();
        let none = gdk::ModifierType::empty();
        let sup = gdk::ModifierType::SUPER_MASK;
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let shift = gdk::ModifierType::SHIFT_MASK;

        let presses = [
            (95, gdk::Key::F11, none, None),
            (95, gdk::Key::F11, none, None), // repeat: swallowed
            (28, gdk::Key::t, sup, None),
            (23, gdk::Key::Tab, ctrl, None),
            (23, gdk::Key::ISO_Left_Tab, ctrl | shift, None),
            (25, gdk::Key::w, sup, None),
            (25, gdk::Key::W, sup | shift, None),
            (113, gdk::Key::Left, ctrl | shift, None),
            (114, gdk::Key::Right, ctrl | shift, None),
            (10, gdk::Key::exclam, ctrl | shift, Some(gdk::Key::_1)),
            (38, gdk::Key::a, none, None), // unbound: pass through
        ];

        for (idx, (code, keyval, mods, unshifted)) in presses.into_iter().enumerate() {
            if let KeyDecision::Trigger(action) =
                state.handle_press(&hotkeys, code, keyval, mods, unshifted)
            {
                action.dispatch(&mut target);
            }
            // Keep F11 held across index 0 -> 1 to verify repeat suppression.
            if idx != 0 {
                state.handle_release(code);
            }
        }

        assert_eq!(
            target.events,
            vec![
                "toggle_fullscreen",
                "new_connection",
                "next_tab",
                "prev_tab",
                "disconnect",
                "forget_machine",
                "move_tab_left",
                "move_tab_right",
                "connect_machine:alice@dev",
            ]
        );
    }
}
