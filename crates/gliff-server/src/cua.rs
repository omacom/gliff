//! Computer use: the `--cua-*` flags, served by `gliff-cua`.
//!
//! The four exec commands a client sends over ssh (`--cua-status`,
//! `--cua-install`, `--cua-mcp`, `--cua-stop`) go through
//! [`CuaManager::handle_exec_command`], so the host's setting applies to them
//! (on by default; the host owner can turn it off). The host owner's own
//! administration (`--cua-enable`, `--cua-disable`, a local `--cua-install`)
//! changes the config directly.
//!
//! On Linux, gliff-server runs behind the system's sshd, where an authorized
//! key is already a shell as the host user: `--cua-enable` and
//! `--cua-disable` are that user's own commands and work over ssh as at the
//! host, so turning computer use off here states the owner's intent but is
//! no boundary against a key holder. Only the per-process overrides
//! (`--allow-cua`, a `--cua-permission-mode` without `--cua-enable`) are
//! refused over ssh, so a client cannot widen the saved setting for its own
//! session. gliff-osx and gliff-win are different: their embedded ssh
//! server has no shell and answers only the four exec commands, so there
//! computer use is turned on or off only at the host.
//!
//! A running session re-reads `cua.json` every second and ends as soon as
//! computer use is off or the permission mode changed, also when another
//! process (`gliff-server --cua-disable`) made the change.
//!
//! sshd starts one `gliff-server` per exec request, so each MCP session runs
//! its own daemon on its own socket (`p-<pid>.sock`), which dies with the
//! process: one session ending never cuts another, and `--cua-stop` (a
//! process of its own) asks every live session daemon to shut down.
//!
//! The driver runs inside the host's Hyprland session, which a server
//! spawned by sshd does not inherit, so the session variables are found the
//! way the capture finds the compositor and handed to the daemon.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};
use gliff_cua::{
    error_response, exit_code_for, CuaCommand, CuaManager, CuaPaths, HostOptions, PermissionMode,
    EXIT_OK,
};
use serde::Serialize;
use tokio::io::AsyncWriteExt;

/// What one `gliff-server --cua-*` invocation does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Status,
    Install { version: Option<String> },
    Mcp,
    Stop,
    Enable,
    Disable,
}

/// The CUA part of the command line.
#[derive(Debug, Clone)]
pub struct Request {
    pub action: Action,
    /// `--allow-cua`: enable for this process only.
    pub allow: bool,
    /// `--cua-permission-mode`: persisted with `--cua-enable`, otherwise
    /// an override for this process.
    pub mode: Option<PermissionMode>,
    /// `--instance`: the Hyprland instance the driver should work in.
    pub instance: Option<String>,
}

/// Serve the request and return the process exit status. stdout carries
/// only the JSON answer (or, for `--cua-mcp`, the MCP stream); logs and the
/// MCP error go to stderr.
pub fn run(req: Request) -> Result<u32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let code = rt.block_on(serve(req, over_ssh()));
    // The stdin read of an MCP session blocks a thread that cannot be
    // cancelled, so dropping the runtime would wait for the client.
    rt.shutdown_timeout(Duration::from_millis(100));
    Ok(code)
}

/// Whether this process was started by sshd, i.e. on behalf of a client
/// rather than by the host owner at the host.
fn over_ssh() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
}

async fn serve(req: Request, remote: bool) -> u32 {
    let mcp = req.action == Action::Mcp;
    if let Err(e) = check_overrides(&req, remote) {
        return report_error(&e, mcp).await;
    }
    let opts = match host_options(&req) {
        Ok(opts) => opts,
        Err(e) => return report_error(&e, mcp).await,
    };
    let manager = CuaManager::new(opts);
    let result = match req.action.clone() {
        Action::Mcp => {
            let served = manager
                .handle_exec_command(CuaCommand::Mcp, tokio::io::stdin(), tokio::io::stdout())
                .await;
            return match served {
                Ok(code) => code,
                Err(e) => report_error(&e, true).await,
            };
        }
        Action::Status => exec(&manager, CuaCommand::Status).await,
        Action::Stop => exec(&manager, CuaCommand::Stop).await,
        // A client's install needs the host's setting on; the host owner
        // may install before enabling.
        Action::Install { version } if remote => {
            exec(&manager, CuaCommand::Install { version }).await
        }
        Action::Install { version } => match manager.install(version.as_deref()).await {
            Ok(installed) => print_json(&installed).await.map(|()| EXIT_OK),
            Err(e) => Err(e),
        },
        Action::Enable => enable(&manager, req.mode).await,
        Action::Disable => match manager.set_enabled(false).await {
            Ok(_) => print_json(&manager.status().await).await.map(|()| EXIT_OK),
            Err(e) => Err(e),
        },
    };
    match result {
        Ok(code) => code,
        Err(e) => report_error(&e, false).await,
    }
}

/// The overrides widen what the host owner configured, so only the host
/// owner may use them: a client reaching the host over ssh cannot opt the
/// host in or raise the permission mode for itself.
fn check_overrides(req: &Request, remote: bool) -> Result<()> {
    if !remote {
        return Ok(());
    }
    if req.allow {
        bail!(
            "--allow-cua only applies to a local session; enable computer use on the host \
             with `gliff-server --cua-enable`"
        );
    }
    if req.mode.is_some() && req.action != Action::Enable {
        bail!(
            "--cua-permission-mode only overrides the mode in a local session; set it on the \
             host with `gliff-server --cua-enable --cua-permission-mode MODE`"
        );
    }
    Ok(())
}

async fn exec(manager: &CuaManager, cmd: CuaCommand) -> Result<u32> {
    manager
        .handle_exec_command(cmd, tokio::io::empty(), tokio::io::stdout())
        .await
}

/// Turn computer use on, and save the mode when one was given. A changed
/// mode cuts the running sessions, including those of other gliff processes
/// (`set_permission_mode` pulls the kill switch), so none keeps the old mode.
async fn enable(manager: &CuaManager, mode: Option<PermissionMode>) -> Result<u32> {
    manager.set_enabled(true).await?;
    if let Some(mode) = mode {
        manager.set_permission_mode(mode).await?;
    }
    print_json(&manager.status().await).await?;
    Ok(EXIT_OK)
}

async fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    let mut stdout = tokio::io::stdout();
    stdout.write_all(line.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

/// Report a failure: on stderr for an MCP session, whose stdout belongs to
/// JSON-RPC, otherwise as the JSON error answer on stdout.
async fn report_error(err: &anyhow::Error, mcp: bool) -> u32 {
    // Without a stdout to answer on, stderr still says what went wrong.
    let answered = !mcp && print_json(&error_response(err)).await.is_ok();
    if !answered {
        eprintln!("gliff-server: {err:#}");
    }
    exit_code_for(err)
}

fn host_options(req: &Request) -> Result<HostOptions> {
    let session = discover_session_env(req.instance.as_deref())?;
    let lookup = |key: &str| {
        session
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into())
            .or_else(|| std::env::var_os(key))
    };
    // The socket goes in the session's runtime dir even when sshd did not
    // set XDG_RUNTIME_DIR, instead of the shared /tmp.
    let paths = CuaPaths::for_os(std::env::consts::OS, None, lookup);
    let mut opts = HostOptions::new(paths);
    opts.extra_env = session;
    // One process per ssh exec: each session owns its daemon, and the kill
    // switch reaches the daemons of the other processes.
    opts.per_process_endpoint = true;
    opts.override_enabled = req.allow.then_some(true);
    if req.action != Action::Enable {
        opts.override_mode = req.mode;
    }
    Ok(opts)
}

/// What was found of the host's graphical session.
#[derive(Debug, Default)]
struct Found {
    runtime_dir: Option<PathBuf>,
    /// The Hyprland instance signature and its Wayland socket name.
    instance: Option<(String, Option<String>)>,
    /// Whether the runtime dir holds the user's D-Bus socket (`bus`).
    bus_socket: bool,
}

/// The session variables for the driver: the runtime dir, the Hyprland
/// instance and its Wayland display, and the user's D-Bus bus. An instance
/// named with `--instance` must exist: the driver never silently works in
/// another session instead.
fn discover_session_env(instance: Option<&str>) -> Result<Vec<(String, String)>> {
    let runtime_dir = hypr_ipc::runtime_dir().ok();
    let found_instance = match (instance, runtime_dir.as_deref()) {
        (Some(sig), Some(dir)) => match hypr_ipc::Instance::discover_in(dir, Some(sig)) {
            Ok(found) => Some(found),
            Err(e) => bail!(
                "--instance {sig}: no such Hyprland instance in {}: {e}",
                dir.display()
            ),
        },
        (Some(sig), None) => {
            bail!("--instance {sig}: no runtime directory to look for Hyprland instances in")
        }
        (None, Some(dir)) => {
            let from_env = env_var("HYPRLAND_INSTANCE_SIGNATURE");
            hypr_ipc::Instance::discover_in(dir, from_env.as_deref())
                .or_else(|_| hypr_ipc::Instance::discover_in(dir, None))
                .ok()
        }
        (None, None) => None,
    };
    let found = Found {
        bus_socket: runtime_dir
            .as_deref()
            .is_some_and(|d| d.join("bus").exists()),
        instance: found_instance.map(|i| {
            let display = i.wayland_display().ok();
            (i.signature, display)
        }),
        runtime_dir,
    };
    Ok(session_env(&found, instance.is_some(), env_var))
}

fn env_var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// [`discover_session_env`] without the side effects. The environment wins
/// where it has a value, except that an explicit `--instance` also picks
/// that instance's Wayland display.
fn session_env(
    found: &Found,
    explicit_instance: bool,
    env: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    let mut put = |key: &str, value: Option<String>| {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            vars.push((key.to_owned(), value));
        }
    };
    let runtime = env("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| found.runtime_dir.clone());
    put(
        "XDG_RUNTIME_DIR",
        runtime.as_deref().map(|d| d.display().to_string()),
    );
    let (signature, display) = match &found.instance {
        Some((sig, display)) => (Some(sig.clone()), display.clone()),
        None => (None, None),
    };
    put(
        "HYPRLAND_INSTANCE_SIGNATURE",
        signature.or_else(|| env("HYPRLAND_INSTANCE_SIGNATURE")),
    );
    let wayland = if explicit_instance && display.is_some() {
        display
    } else {
        env("WAYLAND_DISPLAY").or(display)
    };
    put("WAYLAND_DISPLAY", wayland);
    let bus = env("DBUS_SESSION_BUS_ADDRESS").or_else(|| {
        found
            .runtime_dir
            .as_deref()
            .filter(|_| found.bus_socket)
            .map(bus_address)
    });
    put("DBUS_SESSION_BUS_ADDRESS", bus);
    vars
}

fn bus_address(runtime_dir: &Path) -> String {
    format!("unix:path={}", runtime_dir.join("bus").display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn found() -> Found {
        Found {
            runtime_dir: Some(PathBuf::from("/run/user/1000")),
            instance: Some(("sig_1".into(), Some("wayland-1".into()))),
            bus_socket: true,
        }
    }

    fn get<'a>(vars: &'a [(String, String)], key: &str) -> Option<&'a str> {
        vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_bare_ssh_environment_gets_the_whole_session() {
        let vars = session_env(&found(), false, env(&[]));
        assert_eq!(get(&vars, "XDG_RUNTIME_DIR"), Some("/run/user/1000"));
        assert_eq!(get(&vars, "HYPRLAND_INSTANCE_SIGNATURE"), Some("sig_1"));
        assert_eq!(get(&vars, "WAYLAND_DISPLAY"), Some("wayland-1"));
        assert_eq!(
            get(&vars, "DBUS_SESSION_BUS_ADDRESS"),
            Some("unix:path=/run/user/1000/bus")
        );
    }

    #[test]
    fn the_environment_wins_unless_an_instance_is_named() {
        let inherited = env(&[
            ("XDG_RUNTIME_DIR", "/run/user/7"),
            ("WAYLAND_DISPLAY", "wayland-9"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/custom"),
        ]);
        let vars = session_env(&found(), false, &inherited);
        assert_eq!(get(&vars, "XDG_RUNTIME_DIR"), Some("/run/user/7"));
        assert_eq!(get(&vars, "WAYLAND_DISPLAY"), Some("wayland-9"));
        assert_eq!(
            get(&vars, "DBUS_SESSION_BUS_ADDRESS"),
            Some("unix:path=/custom")
        );
        let vars = session_env(&found(), true, &inherited);
        assert_eq!(get(&vars, "WAYLAND_DISPLAY"), Some("wayland-1"));
    }

    #[test]
    fn nothing_found_sets_nothing() {
        assert!(session_env(&Found::default(), false, env(&[])).is_empty());
        let no_bus = Found {
            bus_socket: false,
            ..found()
        };
        let vars = session_env(&no_bus, false, env(&[]));
        assert_eq!(get(&vars, "DBUS_SESSION_BUS_ADDRESS"), None);
    }

    fn request(action: Action, allow: bool, mode: Option<PermissionMode>) -> Request {
        Request {
            action,
            allow,
            mode,
            instance: None,
        }
    }

    #[test]
    fn a_named_instance_that_does_not_exist_is_an_error() {
        let mut req = request(Action::Mcp, false, None);
        req.instance = Some("no-such-instance-sig".into());
        let err = host_options(&req).unwrap_err();
        assert!(
            err.to_string().contains("--instance no-such-instance-sig"),
            "{err:#}"
        );
    }

    #[test]
    fn clients_cannot_widen_the_hosts_settings() {
        let unrestricted = Some(PermissionMode::Unrestricted);
        for req in [
            request(Action::Mcp, true, None),
            request(Action::Install { version: None }, true, None),
            request(Action::Mcp, false, unrestricted),
            request(Action::Status, false, unrestricted),
        ] {
            assert!(check_overrides(&req, true).is_err(), "{req:?}");
            assert!(check_overrides(&req, false).is_ok(), "{req:?}");
        }
        assert!(check_overrides(&request(Action::Enable, false, unrestricted), true).is_ok());
        assert!(check_overrides(&request(Action::Mcp, false, None), true).is_ok());
    }

    #[test]
    fn overrides_reach_the_manager_options() {
        let opts = host_options(&request(
            Action::Mcp,
            true,
            Some(PermissionMode::Unrestricted),
        ))
        .unwrap();
        assert_eq!(opts.override_enabled, Some(true));
        assert_eq!(opts.override_mode, Some(PermissionMode::Unrestricted));
        assert!(opts.per_process_endpoint);
        assert!(!opts.privileged_host);
        // With --cua-enable the mode is persisted, not overridden.
        let opts = host_options(&request(
            Action::Enable,
            false,
            Some(PermissionMode::Unrestricted),
        ))
        .unwrap();
        assert_eq!(opts.override_enabled, None);
        assert_eq!(opts.override_mode, None);
    }
}
