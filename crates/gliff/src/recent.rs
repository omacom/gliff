//! The machines this client has connected to, in the order they were first
//! connected, kept in `$XDG_CONFIG_HOME/gliff/config.toml` so the header can
//! offer them again as tabs. A reopened window connects to none of them
//! until its tab is clicked.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Config {
    #[serde(default, alias = "recent_machines")]
    pub machines: Vec<String>,
}

impl Config {
    /// Where the client keeps its config: `~/.config/gliff/config.toml`.
    pub fn default_path() -> PathBuf {
        gtk4::glib::user_config_dir()
            .join("gliff")
            .join("config.toml")
    }

    /// Read the config, or start empty when there is none yet. A file that
    /// cannot be parsed is logged and treated as empty, so a hand edit gone
    /// wrong never stops the client from starting.
    pub fn load(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot read config");
                return Self::default();
            }
        };
        match Self::parse(&text) {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot parse config");
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(self).map_err(std::io::Error::other)?;
        std::fs::write(path, text)
    }

    fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let mut config: Self = toml::from_str(text)?;
        config.machines.retain(|m| !m.trim().is_empty());
        let mut seen = std::collections::HashSet::new();
        config.machines.retain(|m| seen.insert(m.clone()));
        Ok(config)
    }

    /// Add `machine` at the end of the list unless it is already there, so
    /// the tabs keep their places as machines are reconnected.
    pub fn remember(&mut self, machine: &str) {
        let machine = machine.trim();
        if machine.is_empty() || self.machines.iter().any(|m| m == machine) {
            return;
        }
        self.machines.push(machine.to_string());
    }

    pub fn forget(&mut self, machine: &str) {
        self.machines.retain(|m| m != machine);
    }

    /// Put the machines in the order they appear in `order`, as the tabs
    /// were dragged. Names that are not remembered are skipped, and a
    /// machine missing from `order` keeps its place after the rest. False
    /// when nothing moved.
    pub fn set_order(&mut self, order: &[String]) -> bool {
        let rank = |m: &String| order.iter().position(|o| o == m).unwrap_or(usize::MAX);
        let mut sorted = self.machines.clone();
        sorted.sort_by_key(rank);
        let changed = sorted != self.machines;
        self.machines = sorted;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_appends_new_machines_once() {
        let mut c = Config::default();
        c.remember("a");
        c.remember("b");
        c.remember("a");
        assert_eq!(c.machines, vec!["a", "b"]);
    }

    #[test]
    fn remember_trims_and_ignores_blank() {
        let mut c = Config::default();
        c.remember("  ");
        c.remember(" user@host ");
        assert_eq!(c.machines, vec!["user@host"]);
    }

    #[test]
    fn forget_removes_the_machine() {
        let mut c = Config::default();
        c.remember("a");
        c.remember("b");
        c.forget("a");
        c.forget("missing");
        assert_eq!(c.machines, vec!["b"]);
    }

    #[test]
    fn parse_ignores_the_old_open_and_shown_keys() {
        let c = Config::parse("machines = [\"a\", \"b\"]\nopen = [\"b\"]\nshown = \"b\"").unwrap();
        assert_eq!(c.machines, vec!["a", "b"]);
    }

    #[test]
    fn set_order_follows_the_tabs() {
        let mut c = Config::default();
        for m in ["a", "b", "c", "d"] {
            c.remember(m);
        }
        let order = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(c.set_order(&order(&["b", "a", "x", "d", "c"])));
        assert_eq!(c.machines, vec!["b", "a", "d", "c"]);
        assert!(!c.set_order(&order(&["b", "a", "d", "c"])));
        // A machine the tabs did not list stays, after the rest.
        assert!(c.set_order(&order(&["c", "a"])));
        assert_eq!(c.machines, vec!["c", "a", "b", "d"]);
    }

    #[test]
    fn round_trips_through_toml() {
        let mut c = Config::default();
        c.remember("b");
        c.remember("a");
        let text = toml::to_string(&c).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), c);
    }

    #[test]
    fn parse_tolerates_missing_key_and_drops_blanks_and_duplicates() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        let c = Config::parse("machines = [\"a\", \"\", \"b\", \"a\"]").unwrap();
        assert_eq!(c.machines, vec!["a", "b"]);
        assert!(Config::parse("machines = 3").is_err());
    }

    #[test]
    fn parse_reads_the_old_recent_machines_key() {
        let c = Config::parse("recent_machines = [\"a\", \"b\"]").unwrap();
        assert_eq!(c.machines, vec!["a", "b"]);
    }

    #[test]
    fn load_and_save_files() {
        let dir = std::env::temp_dir().join(format!("gliff-recent-{}", std::process::id()));
        let path = dir.join("nested").join("config.toml");
        assert_eq!(Config::load(&path), Config::default());

        let mut c = Config::default();
        c.remember("user@host");
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path), c);

        std::fs::write(&path, "not toml [").unwrap();
        assert_eq!(Config::load(&path), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
