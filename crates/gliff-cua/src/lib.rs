//! Shared integration of the `trycua/cua` computer-use driver (`cua-driver`)
//! for every gliff server: `gliff-server` on Linux, `gliff-osx`, and
//! `gliff-win`.
//!
//! - [`config`]: the host settings (`cua.json`: enabled by default in
//!   `standard` mode, and the host owner can turn it off at any time), the
//!   permission mode, and the per-OS paths.
//! - [`protocol`]: the SSH exec contract (`--cua-status`, `--cua-install`,
//!   `--cua-mcp`, `--cua-stop`) and its JSON answers.
//! - [`download`]: finding the driver, the install from the official
//!   releases (checked against SHA-256 hashes compiled in for the pinned
//!   release), and the integrity check of the managed install (feature
//!   `host`).
//! - [`daemon`]: [`CuaManager`], which owns the private driver daemon, bridges
//!   MCP sessions, and holds the kill switch (feature `host`).
//!
//! The default `host` feature pulls in tokio, the HTTP client, and the
//! archive readers. A client that only formats commands and reads the JSON
//! answers depends on this crate with `default-features = false`.
//!
//! A server only parses the exec line and hands it over:
//!
//! ```no_run
//! # #[cfg(feature = "host")]
//! # async fn serve(stdin: tokio::io::Stdin, stdout: tokio::io::Stdout) -> anyhow::Result<u32> {
//! use gliff_cua::{parse_exec_command, CuaManager, CuaPaths, HostOptions};
//!
//! let manager = CuaManager::new(HostOptions::new(CuaPaths::default_for_host(None)));
//! if let Some(cmd) = parse_exec_command("gliff-server --cua-mcp") {
//!     return manager.handle_exec_command(cmd, stdin, stdout).await;
//! }
//! # Ok(0)
//! # }
//! # fn main() {}
//! ```

#![forbid(unsafe_code)]

pub mod config;
#[cfg(feature = "host")]
pub mod daemon;
#[cfg(feature = "host")]
pub mod download;
pub mod protocol;

pub use config::{
    CuaConfig, CuaPaths, ParsePermissionModeError, PermissionMode, DEFAULT_CUA_DRIVER_VERSION,
    DRIVER_BIN_NAME,
};
#[cfg(feature = "host")]
pub use daemon::{error_response, exit_code_for, CuaError, CuaManager, HostOptions};
#[cfg(feature = "host")]
pub use download::{
    extract_binary_from_tar_gz, extract_binary_from_zip, install_driver, is_pinned_version,
    parse_sha256_for_asset, pinned_sha256, release_asset_name, resolve_driver_binary,
    resolve_driver_binary_with_trust, sha256_hex, verify_managed_driver, verify_sha256,
    DRIVER_MANIFEST_NAME, LATEST_VERSION,
};
pub use protocol::{
    format_exec_command, is_valid_version, looks_like_cua_command, parse_exec_command, CuaCommand,
    CuaErrorResponse, CuaInstallResult, CuaStatus, CuaStopResult, EXIT_DISABLED, EXIT_ERROR,
    EXIT_NOT_INSTALLED, EXIT_OK, EXIT_STOPPED,
};
