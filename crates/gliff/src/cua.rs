//! Computer use (CUA) from the client side: `gliff mcp <host>` and the parts
//! of it the header popover (`cua_ui`) shares.
//!
//! Every operation is one ssh exec of the host's `gliff-server --cua-*`
//! command (see `gliff_cua::protocol`); gliff-osx and gliff-win answer the
//! same command lines. `gliff mcp <host>` replaces itself with that ssh, so
//! an MCP client talks JSON-RPC straight to the host's driver.

use std::fmt::Write as _;

use clap::{ArgGroup, Args};
use gliff_cua::{
    format_exec_command, is_valid_version, CuaCommand, CuaErrorResponse, CuaInstallResult,
    CuaStatus, CuaStopResult,
};
use gliff_transport::{spawn_ssh_exec, ssh_exec_argv, SshExecTarget};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// The remote server binary when none is given.
pub const DEFAULT_SERVER_BIN: &str = "gliff-server";

/// `gliff mcp`: with only a host, a stdio MCP server for an MCP client;
/// with a flag, one management action.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
#[command(group(ArgGroup::new("action").args(["status", "install", "stop", "config"])))]
pub struct McpArgs {
    /// `user@host`, an ssh config alias, or `host:port`. Without a port,
    /// a host that refuses port 22 is tried on 2222 (gliff-osx, gliff-win).
    pub host: String,
    /// Show whether computer use is enabled on the host, and its driver.
    #[arg(long)]
    pub status: bool,
    /// Install the checksum-verified cua-driver on the host (refused while
    /// the host has computer use turned off).
    #[arg(long)]
    pub install: bool,
    /// cua-driver release to install: a version such as 0.73.7, or `latest`
    /// for the newest stable release (default: the release gliff was tested
    /// with).
    #[arg(
        long,
        requires = "install",
        conflicts_with_all = ["status", "stop", "config"],
        value_name = "VER",
        value_parser = parse_cua_version
    )]
    pub cua_version: Option<String>,
    /// Kill switch: cut every agent session on the host and stop its driver.
    #[arg(long)]
    pub stop: bool,
    /// Print MCP client configuration for this host and exit.
    #[arg(long)]
    pub config: bool,
    /// Print the host's JSON answer as is (with --status, --install, --stop).
    #[arg(long, requires = "action", conflicts_with = "config")]
    pub json: bool,
    /// Remote gliff-server path.
    #[arg(long, default_value = DEFAULT_SERVER_BIN)]
    pub server_bin: String,
}

fn parse_cua_version(v: &str) -> Result<String, String> {
    if is_valid_version(v) {
        Ok(v.to_owned())
    } else {
        Err("expected 1-64 characters from [0-9A-Za-z._-], not starting with - or .".into())
    }
}

impl McpArgs {
    /// The exec command this invocation sends, or `None` for `--config`.
    pub(crate) fn command(&self) -> Option<CuaCommand> {
        if self.config {
            None
        } else if self.status {
            Some(CuaCommand::Status)
        } else if self.install {
            Some(CuaCommand::Install {
                version: self.cua_version.clone(),
            })
        } else if self.stop {
            Some(CuaCommand::Stop)
        } else {
            Some(CuaCommand::Mcp)
        }
    }
}

/// Run `gliff mcp` and return the process exit status. The MCP bridge only
/// returns if ssh could not be started.
pub fn run(args: &McpArgs) -> i32 {
    let Some(cmd) = args.command() else {
        print!("{}", config_snippets(&args.host, &args.server_bin));
        return 0;
    };
    let target = exec_target(&args.host, &args.server_bin, &cmd, Vec::new());
    if cmd == CuaCommand::Mcp {
        return exec_bridge(&target);
    }
    if matches!(cmd, CuaCommand::Install { .. }) && !args.json {
        eprintln!("Installing cua-driver on {}…", args.host);
    }
    let answer = match query(&target) {
        Ok(answer) => answer,
        Err(e) => {
            eprintln!("gliff: cannot run ssh: {e}");
            return 255;
        }
    };
    if args.json {
        print!("{}", answer.stdout);
        return answer.code;
    }
    let printed = match cmd {
        CuaCommand::Status => interpret::<CuaStatus>(&args.host, &answer).map(|status| {
            let mut text = status_summary(&args.host, &status);
            if !status.enabled {
                let _ = writeln!(text, "\n{}", enable_hint(&status.os));
            }
            text
        }),
        CuaCommand::Install { .. } => interpret::<CuaInstallResult>(&args.host, &answer)
            .map(|r| format!("{}\ncua-driver {} at {}\n", r.message, r.version, r.path)),
        CuaCommand::Stop => {
            interpret::<CuaStopResult>(&args.host, &answer).map(|r| stop_summary(&r))
        }
        CuaCommand::Mcp => unreachable!("handled above"),
    };
    match printed {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(e) => {
            eprintln!("gliff: {e}");
            if answer.code == 0 {
                1
            } else {
                answer.code
            }
        }
    }
}

/// The ssh exec for `cmd` on `host`, with the inline port or the 2222
/// fallback resolved. May block for a few hundred milliseconds.
pub fn exec_target(
    host: &str,
    server_bin: &str,
    cmd: &CuaCommand,
    ssh_args: Vec<String>,
) -> SshExecTarget {
    SshExecTarget::resolved(host, remote_command(server_bin, cmd), ssh_args)
}

/// The remote command line. `server_bin` is shell text, as it is for the
/// video connection, so `env XDG_RUNTIME_DIR=… gliff-server` and extra
/// server flags work the same way; the CUA flags are the canonical ones.
pub fn remote_command(server_bin: &str, cmd: &CuaCommand) -> String {
    let canonical = format_exec_command(DEFAULT_SERVER_BIN, cmd);
    let flags = canonical
        .strip_prefix(DEFAULT_SERVER_BIN)
        .unwrap_or(&canonical)
        .trim_start();
    format!("{} {flags}", server_bin.trim())
}

/// Become the ssh process on Unix (or forward it on other platforms), so the
/// MCP client's stdin and stdout reach the host's driver with nothing in
/// between, signals reach ssh directly, and the exit status is the remote one.
#[cfg(unix)]
fn exec_bridge(target: &SshExecTarget) -> i32 {
    use std::os::unix::process::CommandExt;
    let argv = ssh_exec_argv(target);
    let err = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("gliff: cannot run ssh: {err}");
    255
}

#[cfg(not(unix))]
fn exec_bridge(target: &SshExecTarget) -> i32 {
    let argv = ssh_exec_argv(target);
    match std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
    {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("gliff: cannot run ssh: {err}");
            255
        }
    }
}

/// What a JSON exec command returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The exit status, or -1 when the process died of a signal.
    pub code: i32,
    pub stdout: String,
    /// Captured stderr; empty when it went to the terminal.
    pub stderr: String,
}

/// Run a JSON command over ssh; ssh's own messages go to the terminal.
fn query(target: &SshExecTarget) -> std::io::Result<Answer> {
    use tokio::io::AsyncReadExt;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let ssh = spawn_ssh_exec(target)?;
        let (mut child, stdin, mut stdout) = (ssh.child, ssh.stdin, ssh.stdout);
        // The JSON commands read nothing.
        drop(stdin);
        let mut out = String::new();
        stdout.read_to_string(&mut out).await?;
        let status = child.wait().await?;
        Ok(Answer {
            code: status.code().unwrap_or(-1),
            stdout: out,
            stderr: String::new(),
        })
    })
}

/// The last JSON line of `stdout` as a `T`.
fn parse_answer<T: DeserializeOwned>(stdout: &str) -> Option<T> {
    let line = stdout.lines().rev().find(|l| !l.trim().is_empty())?;
    serde_json::from_str(line).ok()
}

/// The answer as a `T`, or a message saying why there is none: the host's
/// own error, ssh failing, or a server too old to know the command.
pub fn interpret<T: DeserializeOwned>(host: &str, answer: &Answer) -> Result<T, String> {
    if answer.code == 0 {
        if let Some(value) = parse_answer(&answer.stdout) {
            return Ok(value);
        }
    } else if let Some(err) = parse_answer::<CuaErrorResponse>(&answer.stdout) {
        return Err(err.error);
    }
    if answer.code == 255 && answer.stderr.contains("Host key verification failed") {
        return Err(host_key_hint(host));
    }
    let detail = answer
        .stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| format!(": {}", l.trim()))
        .unwrap_or_default();
    Err(match answer.code {
        0 => format!("{host} gave an answer gliff does not understand{detail}"),
        255 => format!("ssh could not reach {host}{detail}"),
        code => format!(
            "{host} did not answer the computer-use request (exit {code}); its gliff-server \
             may be too old for --cua-* flags{detail}"
        ),
    })
}

/// What to do when ssh refused `host`'s key: usually a host reached on the
/// 2222 fallback whose `[host]:2222` key is not in `known_hosts` yet.
fn host_key_hint(host: &str) -> String {
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port))
            if !name.is_empty()
                && !name.contains([':', '['])
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (name, port)
        }
        _ => (host, "2222"),
    };
    format!(
        "ssh could not verify the host key of {host}. Connect once with \
         `ssh -p {port} {name}` to check and accept it (gliff-osx and gliff-win serve ssh on \
         port 2222), or check its entry in ~/.ssh/known_hosts"
    )
}

/// The status as label/value rows, for the terminal and the popover.
pub fn status_rows(host: &str, status: &CuaStatus) -> Vec<(&'static str, String)> {
    let state = if status.enabled {
        "Enabled"
    } else {
        "Disabled"
    };
    let driver = match (&status.driver_version, status.installed) {
        (Some(v), true) => format!("cua-driver {v}"),
        (None, true) => "cua-driver (unknown version)".into(),
        (_, false) => "Not installed".into(),
    };
    // A Linux host runs each session in its own server process; it counts
    // those sessions by their daemons.
    let agents = match (status.running, status.active_clients) {
        (false, 0) => "None".to_owned(),
        (true, 0) => "Driver daemon running".to_owned(),
        (_, n) => format!("{n} active"),
    };
    vec![
        ("Host", host.to_owned()),
        (
            "Computer use",
            format!("{state} ({} {})", status.os, status.arch),
        ),
        ("Driver", driver),
        ("Mode", status.permission_mode.label().to_owned()),
        ("Agents", agents),
    ]
}

fn status_summary(host: &str, status: &CuaStatus) -> String {
    let rows = status_rows(host, status);
    let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let mut text = String::new();
    for (key, value) in rows {
        let _ = writeln!(text, "{key:<width$}  {value}");
    }
    if let Some(path) = &status.driver_path {
        let _ = writeln!(text, "{:<width$}  {path}", "Driver path");
    }
    for note in &status.notes {
        let _ = writeln!(text, "note: {note}");
    }
    text
}

fn stop_summary(stop: &CuaStopResult) -> String {
    match (stop.stopped_daemon, stop.disconnected_clients) {
        (false, 0) => "Nothing was running.\n".into(),
        (true, 0) => "Stopped the driver daemon; every agent session on it was cut.\n".into(),
        (daemon, n) => format!(
            "Stopped computer use: {n} agent session(s) cut{}.\n",
            if daemon {
                ", driver daemon stopped"
            } else {
                ""
            }
        ),
    }
}

/// How the host owner turns computer use on, by the host's OS.
pub fn enable_hint(os: &str) -> String {
    match os {
        "macos" => {
            "Computer use is off on this Mac. Turn it on from the Gliff menu bar app.".into()
        }
        "windows" => {
            "Computer use is off on this PC. Run `gliff-win --allow-cua` on it to turn it on."
                .into()
        }
        _ => {
            "Computer use is off on this host. Run `gliff-server --cua-enable` on it to turn it on."
                .into()
        }
    }
}

/// The arguments an MCP client passes to `gliff`.
pub fn mcp_args(host: &str, server_bin: &str) -> Vec<String> {
    let mut args = vec!["mcp".to_owned()];
    if server_bin != DEFAULT_SERVER_BIN {
        args.push("--server-bin".into());
        args.push(server_bin.into());
    }
    args.push(host.into());
    args
}

/// One `mcpServers` entry; the fields serialize in this order.
#[derive(Serialize)]
struct McpEntry {
    command: &'static str,
    args: Vec<String>,
}

impl McpEntry {
    fn new(host: &str, server_bin: &str) -> Self {
        Self {
            command: "gliff",
            args: mcp_args(host, server_bin),
        }
    }
}

/// The `mcpServers` entry for `host`, as one line of JSON:
/// `{"command":"gliff","args":["mcp","<host>"]}`.
pub fn mcp_server_entry(host: &str, server_bin: &str) -> String {
    serde_json::to_string(&McpEntry::new(host, server_bin)).expect("JSON values serialize")
}

/// A name for the MCP server: `gliff-` and the host, in characters every
/// client accepts.
pub fn mcp_server_name(host: &str) -> String {
    let mut name = String::from("gliff-");
    let mut dash = true;
    for c in host.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            name.push(c);
            dash = false;
        } else if !dash {
            name.push('-');
            dash = true;
        }
    }
    name.trim_end_matches('-').to_owned()
}

/// `gliff mcp --config`: ready-to-paste client configuration.
pub fn config_snippets(host: &str, server_bin: &str) -> String {
    let name = mcp_server_name(host);
    let command: Vec<String> = std::iter::once("gliff".to_owned())
        .chain(mcp_args(host, server_bin))
        .map(|a| shell_word(&a))
        .collect();
    let command = command.join(" ");
    #[derive(Serialize)]
    struct Servers {
        #[serde(rename = "mcpServers")]
        mcp_servers: std::collections::BTreeMap<String, McpEntry>,
    }
    let servers = Servers {
        mcp_servers: [(name.clone(), McpEntry::new(host, server_bin))].into(),
    };
    let json = serde_json::to_string_pretty(&servers).expect("JSON values serialize");
    format!(
        "# Claude Code\nclaude mcp add {name} -- {command}\n\n\
         # Codex\ncodex mcp add {name} -- {command}\n\n\
         # Claude Desktop, Cursor, T3 Code (mcpServers JSON)\n{json}\n"
    )
}

/// `s` as one POSIX shell word.
fn shell_word(s: &str) -> String {
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b'-' | b':' | b'@' | b'%' | b'+' | b',' | b'='
                )
        });
    if safe {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Stop summary for the popover.
pub fn stop_message(stop: &CuaStopResult) -> String {
    stop_summary(stop).trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gliff_cua::PermissionMode;

    fn status(enabled: bool, installed: bool) -> CuaStatus {
        CuaStatus {
            enabled,
            installed,
            driver_path: installed.then(|| "/usr/bin/cua-driver".into()),
            driver_version: installed.then(|| "0.73.7".into()),
            running: true,
            permission_mode: PermissionMode::Standard,
            active_clients: 2,
            os: "macos".into(),
            arch: "aarch64".into(),
            socket_path: "/tmp/cua.sock".into(),
            notes: vec![],
        }
    }

    #[test]
    fn rows_describe_the_status() {
        let rows = status_rows("me@mac", &status(true, true));
        assert_eq!(
            rows,
            [
                ("Host", "me@mac".to_owned()),
                ("Computer use", "Enabled (macos aarch64)".to_owned()),
                ("Driver", "cua-driver 0.73.7".to_owned()),
                ("Mode", "Background (Standard)".to_owned()),
                ("Agents", "2 active".to_owned()),
            ]
        );
        let rows = status_rows("me@mac", &status(false, false));
        assert_eq!(rows[1].1, "Disabled (macos aarch64)");
        assert_eq!(rows[2].1, "Not installed");
        let summary = status_summary("me@mac", &status(true, true));
        assert!(
            summary.contains("Driver path   /usr/bin/cua-driver"),
            "{summary}"
        );
    }

    #[test]
    fn remote_commands_keep_the_server_bin_as_shell_text() {
        for cmd in [
            CuaCommand::Status,
            CuaCommand::Mcp,
            CuaCommand::Stop,
            CuaCommand::Install { version: None },
            CuaCommand::Install {
                version: Some("0.73.7".into()),
            },
        ] {
            assert_eq!(
                remote_command(DEFAULT_SERVER_BIN, &cmd),
                format_exec_command(DEFAULT_SERVER_BIN, &cmd)
            );
            let line = remote_command("env A=1 ~/.local/bin/gliff-server", &cmd);
            assert_eq!(gliff_cua::parse_exec_command(&line), Some(cmd));
        }
        assert_eq!(
            remote_command("gliff-server --low-bandwidth", &CuaCommand::Status),
            "gliff-server --low-bandwidth --cua-status"
        );
    }

    #[test]
    fn hints_follow_the_host_os() {
        assert!(enable_hint("linux").contains("gliff-server --cua-enable"));
        assert!(enable_hint("macos").contains("menu bar"));
        assert!(enable_hint("windows").contains("gliff-win --allow-cua"));
    }

    #[test]
    fn mcp_entry_is_the_documented_json() {
        assert_eq!(
            mcp_server_entry("me@box", DEFAULT_SERVER_BIN),
            r#"{"command":"gliff","args":["mcp","me@box"]}"#
        );
        assert_eq!(
            mcp_args("box", "~/.local/bin/gliff-server"),
            ["mcp", "--server-bin", "~/.local/bin/gliff-server", "box"]
        );
    }

    #[test]
    fn server_names_are_plain() {
        assert_eq!(mcp_server_name("me@box.lan:2222"), "gliff-me-box-lan-2222");
        assert_eq!(mcp_server_name("[::1]"), "gliff-1");
        assert_eq!(mcp_server_name("mac"), "gliff-mac");
    }

    #[test]
    fn snippets_cover_every_client() {
        let text = config_snippets("me@mac", DEFAULT_SERVER_BIN);
        assert!(text.contains("claude mcp add gliff-me-mac -- gliff mcp me@mac\n"));
        assert!(text.contains("codex mcp add gliff-me-mac -- gliff mcp me@mac\n"));
        let json_start = text.find('{').unwrap();
        let value: serde_json::Value = serde_json::from_str(&text[json_start..]).unwrap();
        assert_eq!(
            value["mcpServers"]["gliff-me-mac"],
            serde_json::json!({ "command": "gliff", "args": ["mcp", "me@mac"] })
        );
        let odd = config_snippets("it's", "/opt/my gliff/gliff-server");
        assert!(odd.contains(r"gliff mcp --server-bin '/opt/my gliff/gliff-server' 'it'\''s'"));
    }

    fn answer(code: i32, stdout: &str) -> Answer {
        Answer {
            code,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[test]
    fn answers_are_interpreted() {
        let ok = serde_json::to_string(&status(true, true)).unwrap();
        let parsed: CuaStatus = interpret("h", &answer(0, &format!("banner\n{ok}\n"))).unwrap();
        assert_eq!(parsed, status(true, true));

        let refused = r#"{"ok":false,"code":"disabled","error":"computer use is disabled"}"#;
        let err = interpret::<CuaInstallResult>("h", &answer(2, refused)).unwrap_err();
        assert_eq!(err, "computer use is disabled");

        let err = interpret::<CuaStatus>("h", &answer(255, "")).unwrap_err();
        assert!(err.starts_with("ssh could not reach h"), "{err}");
        let err = interpret::<CuaStatus>("h", &answer(2, "")).unwrap_err();
        assert!(err.contains("too old"), "{err}");
        let err = interpret::<CuaStatus>("h", &answer(0, "not json")).unwrap_err();
        assert!(err.contains("does not understand"), "{err}");
        let mut with_stderr = answer(255, "");
        with_stderr.stderr = "ssh: connect to host h port 22: Connection refused\n".into();
        let err = interpret::<CuaStatus>("h", &with_stderr).unwrap_err();
        assert!(err.ends_with("Connection refused"), "{err}");
    }

    #[test]
    fn an_unknown_host_key_gets_a_hint() {
        let mut refused = answer(255, "");
        refused.stderr = "No ED25519 host key is known for [mac]:2222 and you have requested \
                          strict checking.\r\nHost key verification failed.\r\n"
            .into();
        let err = interpret::<CuaStatus>("me@mac", &refused).unwrap_err();
        assert!(err.contains("`ssh -p 2222 me@mac`"), "{err}");
        assert!(err.contains("known_hosts"), "{err}");
        let err = interpret::<CuaStatus>("me@mac:2200", &refused).unwrap_err();
        assert!(err.contains("`ssh -p 2200 me@mac`"), "{err}");
        // Only for ssh's own failure, not a host's exit status.
        refused.code = 1;
        let err = interpret::<CuaStatus>("me@mac", &refused).unwrap_err();
        assert!(!err.contains("ssh -p"), "{err}");
    }

    #[test]
    fn stop_summaries() {
        let stop = |daemon, n| CuaStopResult {
            ok: true,
            stopped_daemon: daemon,
            disconnected_clients: n,
        };
        assert_eq!(stop_message(&stop(false, 0)), "Nothing was running.");
        assert_eq!(
            stop_message(&stop(true, 0)),
            "Stopped the driver daemon; every agent session on it was cut."
        );
        assert_eq!(
            stop_message(&stop(true, 1)),
            "Stopped computer use: 1 agent session(s) cut, driver daemon stopped."
        );
    }
}
