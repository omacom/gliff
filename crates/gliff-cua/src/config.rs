//! Host-side setting (enabled by default, opt-out at any time), permission
//! mode, and the per-OS file layout.

use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The driver release this crate was tested against. An install without an
/// explicit version installs this one; `latest` asks GitHub for the newest
/// stable release instead.
pub const DEFAULT_CUA_DRIVER_VERSION: &str = "0.73.7";

/// File name of the driver executable on this OS.
pub const DRIVER_BIN_NAME: &str = if cfg!(windows) {
    "cua-driver.exe"
} else {
    "cua-driver"
};

/// The immutable authorization profile the driver daemon is started with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionMode {
    /// Promptless routine automation; residual boundaries still need approval.
    #[default]
    Standard,
    /// No driver approvals at all. The host accepts the prompt-injection risk.
    Unrestricted,
}

impl PermissionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Unrestricted => "unrestricted",
        }
    }

    /// Human-readable label distinguishing background-first vs full-desktop control.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "Background (Standard)",
            Self::Unrestricted => "Full Control (Unrestricted)",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown permission mode {0:?} (expected \"standard\" or \"unrestricted\")")]
pub struct ParsePermissionModeError(pub String);

impl FromStr for PermissionMode {
    type Err = ParsePermissionModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "standard" => Ok(Self::Standard),
            "unrestricted" => Ok(Self::Unrestricted),
            _ => Err(ParsePermissionModeError(s.to_owned())),
        }
    }
}

const fn default_enabled() -> bool {
    true
}

/// The persisted host configuration (`cua.json`). Every field is optional in
/// the file; a missing file means computer use starts enabled in `standard`
/// mode, and the host owner can turn it off at any time (`enabled: false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CuaConfig {
    /// Host opt-out switch: enabled by default; set to `false` to refuse CUA.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub permission_mode: PermissionMode,
    /// Explicit driver executable, taking precedence over every other lookup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_bin: Option<PathBuf>,
    /// macOS bundle id the daemon reports so TCC grants follow the host app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_bundle_id: Option<String>,
}

impl Default for CuaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            permission_mode: PermissionMode::Standard,
            driver_bin: None,
            host_bundle_id: None,
        }
    }
}

impl CuaConfig {
    /// Read the config, or the default (enabled in `standard` mode) one when
    /// the file is missing.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Write the config atomically: a temp file in the same directory is
    /// renamed over the target, so readers never see a partial file.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut json = serde_json::to_vec_pretty(self)?;
        json.push(b'\n');
        write_atomic(path, &json, false)
    }
}

/// Where a host keeps the CUA config, the managed driver, and the daemon socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaPaths {
    pub config_file: PathBuf,
    pub managed_bin: PathBuf,
    /// The base the daemon endpoints derive from: a Unix socket path, or a
    /// named pipe on Windows. Nothing listens on it; each server process
    /// runs its daemon on an endpoint of its own derived from it
    /// (`p-<pid>.sock` in [`CuaPaths::endpoint_dir`] on Unix,
    /// `<socket_path>-<pid>-<nonce>` on Windows).
    pub socket_path: PathBuf,
}

impl CuaPaths {
    /// The layout for this OS. `data_dir` replaces the config and binary
    /// locations, for hosts that keep all their state in one directory.
    pub fn default_for_host(data_dir: Option<&Path>) -> Self {
        Self::for_os(std::env::consts::OS, data_dir, |k| std::env::var_os(k))
    }

    /// [`CuaPaths::default_for_host`] for an explicit OS and environment.
    pub fn for_os(
        os: &str,
        data_dir: Option<&Path>,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("HOME").unwrap_or_else(|| PathBuf::from("."));
        let bin_name = if os == "windows" {
            "cua-driver.exe"
        } else {
            "cua-driver"
        };

        let (config_dir, bin_dir, socket_path) = match os {
            "macos" => {
                let support = home.join("Library/Application Support");
                (
                    support.join("gliff-osx"),
                    support.join("gliff/bin"),
                    // Not under Caches, which cleaners empty while a
                    // daemon still listens.
                    support.join("gliff/run/cua.sock"),
                )
            }
            "windows" => {
                let base = var("ProgramData")
                    .or_else(|| var("LOCALAPPDATA"))
                    .unwrap_or_else(|| home.clone())
                    .join("gliff-win");
                (
                    base.clone(),
                    base.join("bin"),
                    PathBuf::from(r"\\.\pipe\gliff-cua"),
                )
            }
            _ => {
                let config = var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
                let data = var("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
                // Never a shared name in /tmp, where another user could
                // squat it: the runtime dir, else a private cache dir, and
                // only without a HOME a per-user directory in /tmp (whose
                // owner and mode are checked before use).
                let socket = match (var("XDG_RUNTIME_DIR"), var("HOME")) {
                    (Some(runtime), _) => runtime.join("gliff-cua.sock"),
                    (None, Some(home)) => home.join(".cache/gliff/cua.sock"),
                    (None, None) => {
                        let user = var("USER")
                            .or_else(|| var("LOGNAME"))
                            .map(|u| u.display().to_string())
                            .filter(|u| {
                                u.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                            })
                            .unwrap_or_else(|| "user".into());
                        // The endpoint dir is then /tmp/gliff-cua-<user>
                        // itself, whose owner and mode are checked.
                        PathBuf::from(format!("/tmp/gliff-cua-{user}.sock"))
                    }
                };
                (config.join("gliff"), data.join("gliff/bin"), socket)
            }
        };

        let (config_dir, bin_dir) = match data_dir {
            Some(d) => (d.to_path_buf(), d.join("bin")),
            None => (config_dir, bin_dir),
        };
        Self {
            config_file: config_dir.join("cua.json"),
            managed_bin: bin_dir.join(bin_name),
            socket_path,
        }
    }
}

impl CuaPaths {
    /// The private directory holding the per-process daemon sockets on Unix:
    /// `socket_path` without its extension (`/run/user/1000/gliff-cua.sock`
    /// gives `/run/user/1000/gliff-cua`). Each server process listens on
    /// `p-<pid>.sock` in it.
    pub fn endpoint_dir(&self) -> PathBuf {
        let stem = self
            .socket_path
            .file_stem()
            .map_or_else(|| OsString::from("gliff-cua"), OsString::from);
        match self.socket_path.parent() {
            Some(parent) => parent.join(stem),
            None => PathBuf::from(stem),
        }
    }
}

/// Create `dir` and its parents, private to the user on Unix.
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// Create `dir` (and its parents) and make sure only this user can use it:
/// on Unix it must be a real directory, not a symlink, owned by the current
/// user, with no group or other permissions. A directory someone else
/// created first (such as a squatted path in `/tmp`) is refused.
#[cfg_attr(not(feature = "host"), allow(dead_code))]
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    create_private_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::symlink_metadata(dir)
            .with_context(|| format!("inspecting {}", dir.display()))?;
        anyhow::ensure!(
            meta.file_type().is_dir(),
            "{} is not a directory",
            dir.display()
        );
        let uid = current_uid(dir)?;
        anyhow::ensure!(
            meta.uid() == uid,
            "{} is owned by uid {}, not by this user ({uid}); refusing to use it",
            dir.display(),
            meta.uid()
        );
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("making {} private", dir.display()))?;
        }
    }
    Ok(())
}

/// The effective uid, without `unsafe`: the owner of a file this process
/// creates (and removes at once) in `dir`.
#[cfg(unix)]
fn current_uid(dir: &Path) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let probe = dir.join(unique_name(".uid-probe"));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .with_context(|| format!("writing in {}", dir.display()));
    let uid = file.and_then(|f| Ok(f.metadata()?.uid()));
    let _ = std::fs::remove_file(&probe);
    uid
}

/// `<prefix>-<pid>-<n>`, unique within this host for the process's lifetime.
fn unique_name(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{n}", std::process::id())
}

/// Write `bytes` to `path` through a temp file in the same directory and a
/// rename. `executable` sets mode 0755 on Unix (0600 otherwise). The temp
/// name is unique per call and created exclusively, so concurrent writers
/// (two installs, a toggle racing a mode change) never share a temp file.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_private_dir(dir)?;
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(unique_name(".tmp"));
    let tmp = dir.join(tmp_name);

    let mut created = false;
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        created = true;
        file.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o600 };
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = executable;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() && created {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn defaults_are_enabled_and_standard() {
        let cfg = CuaConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.permission_mode, PermissionMode::Standard);
        assert_eq!(serde_json::from_str::<CuaConfig>("{}").unwrap(), cfg);
        let disabled: CuaConfig = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert!(!disabled.enabled);
    }

    #[test]
    fn permission_mode_text_forms() {
        for mode in [PermissionMode::Standard, PermissionMode::Unrestricted] {
            assert_eq!(mode.to_string().parse::<PermissionMode>().unwrap(), mode);
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{mode}\""));
        }
        assert_eq!(
            " Unrestricted ".parse::<PermissionMode>().unwrap(),
            PermissionMode::Unrestricted
        );
        assert!("bounded".parse::<PermissionMode>().is_err());
        assert!(serde_json::from_str::<PermissionMode>("\"root\"").is_err());
    }

    #[test]
    fn load_missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = CuaConfig::load(&dir.path().join("nope/cua.json")).unwrap();
        assert_eq!(cfg, CuaConfig::default());
    }

    #[test]
    fn save_load_roundtrip_creates_private_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/cua.json");
        let cfg = CuaConfig {
            enabled: true,
            permission_mode: PermissionMode::Unrestricted,
            driver_bin: Some(PathBuf::from("/opt/cua/cua-driver")),
            host_bundle_id: Some("com.omacom.gliff".into()),
        };
        cfg.save(&path).unwrap();
        assert_eq!(CuaConfig::load(&path).unwrap(), cfg);

        // Overwrite in place, leaving no temp files behind.
        CuaConfig::default().save(&path).unwrap();
        assert_eq!(CuaConfig::load(&path).unwrap(), CuaConfig::default());
        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, [OsString::from("cua.json")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join("a")), 0o700);
            assert_eq!(mode(&path), 0o600);
        }
    }

    #[test]
    fn load_rejects_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cua.json");
        std::fs::write(&path, "{\"enabled\": \"yes\"}").unwrap();
        assert!(CuaConfig::load(&path).is_err());
    }

    #[test]
    fn linux_layout_follows_xdg() {
        let p = CuaPaths::for_os(
            "linux",
            None,
            env(&[
                ("HOME", "/home/u"),
                ("XDG_CONFIG_HOME", "/cfg"),
                ("XDG_DATA_HOME", "/data"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ]),
        );
        assert_eq!(p.config_file, Path::new("/cfg/gliff/cua.json"));
        assert_eq!(p.managed_bin, Path::new("/data/gliff/bin/cua-driver"));
        assert_eq!(p.socket_path, Path::new("/run/user/1000/gliff-cua.sock"));

        assert_eq!(p.endpoint_dir(), Path::new("/run/user/1000/gliff-cua"));

        // Without a runtime dir the socket stays out of the shared /tmp.
        let p = CuaPaths::for_os("linux", None, env(&[("HOME", "/home/u")]));
        assert_eq!(p.config_file, Path::new("/home/u/.config/gliff/cua.json"));
        assert_eq!(
            p.managed_bin,
            Path::new("/home/u/.local/share/gliff/bin/cua-driver")
        );
        assert_eq!(p.socket_path, Path::new("/home/u/.cache/gliff/cua.sock"));
        assert_eq!(p.endpoint_dir(), Path::new("/home/u/.cache/gliff/cua"));

        // Only with neither does it use /tmp, in a per-user directory.
        let p = CuaPaths::for_os("linux", None, env(&[("USER", "ann")]));
        assert_eq!(p.socket_path, Path::new("/tmp/gliff-cua-ann.sock"));
        assert_eq!(p.endpoint_dir(), Path::new("/tmp/gliff-cua-ann"));
        let p = CuaPaths::for_os("linux", None, env(&[("USER", "../x")]));
        assert_eq!(p.socket_path, Path::new("/tmp/gliff-cua-user.sock"));
    }

    #[test]
    fn concurrent_atomic_writes_never_collide() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cua.json");
        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..20 {
                        write_atomic(path, format!("{i}\n").as_bytes(), false).unwrap();
                    }
                });
            }
        });
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, [OsString::from("cua.json")]);
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs_are_checked_and_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("sock");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o777)).unwrap();
        ensure_private_dir(&private).unwrap();
        let mode = std::fs::metadata(&private).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_eq!(std::fs::read_dir(&private).unwrap().count(), 0);

        // A symlink in place of the directory is refused.
        let target = dir.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
    }

    #[test]
    fn macos_layout() {
        let p = CuaPaths::for_os("macos", None, env(&[("HOME", "/Users/u")]));
        assert_eq!(
            p.config_file,
            Path::new("/Users/u/Library/Application Support/gliff-osx/cua.json")
        );
        assert_eq!(
            p.managed_bin,
            Path::new("/Users/u/Library/Application Support/gliff/bin/cua-driver")
        );
        assert_eq!(
            p.socket_path,
            Path::new("/Users/u/Library/Application Support/gliff/run/cua.sock")
        );
        assert_eq!(
            p.endpoint_dir(),
            Path::new("/Users/u/Library/Application Support/gliff/run/cua")
        );
    }

    #[test]
    fn windows_layout() {
        let p = CuaPaths::for_os("windows", None, env(&[("ProgramData", "PD")]));
        assert_eq!(p.config_file, Path::new("PD").join("gliff-win/cua.json"));
        assert_eq!(
            p.managed_bin,
            Path::new("PD").join("gliff-win/bin/cua-driver.exe")
        );
        assert_eq!(p.socket_path, Path::new(r"\\.\pipe\gliff-cua"));

        let p = CuaPaths::for_os("windows", None, env(&[("LOCALAPPDATA", "LA")]));
        assert_eq!(p.config_file, Path::new("LA").join("gliff-win/cua.json"));
    }

    #[test]
    fn data_dir_overrides_config_and_bin() {
        let p = CuaPaths::for_os(
            "linux",
            Some(Path::new("/srv/gliff")),
            env(&[("XDG_RUNTIME_DIR", "/run/user/1")]),
        );
        assert_eq!(p.config_file, Path::new("/srv/gliff/cua.json"));
        assert_eq!(p.managed_bin, Path::new("/srv/gliff/bin/cua-driver"));
        assert_eq!(p.socket_path, Path::new("/run/user/1/gliff-cua.sock"));
    }
}
