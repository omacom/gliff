//! The SSH exec contract every gliff server speaks: the command lines that
//! select a CUA operation and the single-line JSON each one answers with.
//!
//! ```text
//! gliff-server --cua-status                     -> CuaStatus
//! gliff-server --cua-install [--cua-version V]  -> CuaInstallResult
//! gliff-server --cua-stop                       -> CuaStopResult
//! gliff-server --cua-mcp                        -> MCP (JSON-RPC lines) on stdin/stdout
//! ```
//!
//! A failed JSON command prints a [`CuaErrorResponse`] and exits non-zero
//! with one of the `EXIT_*` codes.

use serde::{Deserialize, Serialize};

use crate::config::PermissionMode;

pub const EXIT_OK: u32 = 0;
/// Any failure without a more specific code.
pub const EXIT_ERROR: u32 = 1;
/// The host has not opted in to computer use.
pub const EXIT_DISABLED: u32 = 2;
/// No cua-driver executable was found.
pub const EXIT_NOT_INSTALLED: u32 = 3;
/// The host stopped computer use while the MCP session was running.
pub const EXIT_STOPPED: u32 = 4;

/// One CUA operation requested over SSH exec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CuaCommand {
    Status,
    Install { version: Option<String> },
    Mcp,
    Stop,
}

/// Recognise a CUA command line, as received by an SSH exec request.
///
/// Accepts the flag on its own (`--cua-status`) or as a bare word
/// (`cua-status`), optionally after a program path (`~/.local/bin/gliff-server
/// --cua-mcp`), `env KEY=VAL` assignments, and the gliff session flags a
/// `--server-bin` commonly carries (`--low-bandwidth`, `--full-chroma`,
/// `--headless`, `--stdio`, and `--video`, `--output`, `--capture`,
/// `--instance`, `--bitrate`, `--render-node` with one value). Returns `None`
/// for anything else, including lines with unquoted shell metacharacters,
/// unknown flags, extra arguments, or a `--cua-version` outside
/// `[0-9A-Za-z._-]`.
pub fn parse_exec_command(cmdline: &str) -> Option<CuaCommand> {
    let tokens = tokenize(cmdline)?;
    let mut rest = tokens.as_slice();

    if rest.first().map(String::as_str) == Some("env") {
        rest = &rest[1..];
    }
    while rest.first().is_some_and(|t| is_assignment(t)) {
        rest = &rest[1..];
    }
    // A leading program path, unless the first word is already the command.
    match rest.first() {
        Some(first) if command_word(first).is_none() && !first.starts_with('-') => {
            rest = &rest[1..];
        }
        _ => {}
    }

    // Gliff session flags a `--server-bin` commonly carries, as in
    // `gliff-server --low-bandwidth --cua-status`; any other flag is refused.
    loop {
        match rest {
            [flag, tail @ ..] if SESSION_FLAGS.contains(&flag.as_str()) => rest = tail,
            [flag, value, tail @ ..]
                if SESSION_VALUE_FLAGS.contains(&flag.as_str()) && is_flag_value(value) =>
            {
                rest = tail;
            }
            [flag, tail @ ..]
                if flag.split_once('=').is_some_and(|(name, value)| {
                    SESSION_VALUE_FLAGS.contains(&name) && is_flag_value(value)
                }) =>
            {
                rest = tail;
            }
            _ => break,
        }
    }

    let (word, args) = rest.split_first()?;
    match (command_word(word)?, args) {
        ("status", []) => Some(CuaCommand::Status),
        ("mcp", []) => Some(CuaCommand::Mcp),
        ("stop", []) => Some(CuaCommand::Stop),
        ("install", []) => Some(CuaCommand::Install { version: None }),
        ("install", [flag, value]) if flag == "--cua-version" => install(value),
        ("install", [arg]) => install(arg.strip_prefix("--cua-version=")?),
        _ => None,
    }
}

/// Gliff session flags without a value that may precede the `--cua-*` flag.
const SESSION_FLAGS: [&str; 4] = ["--low-bandwidth", "--full-chroma", "--headless", "--stdio"];
/// Gliff session flags taking one value (`--flag VALUE` or `--flag=VALUE`)
/// that may precede the `--cua-*` flag.
const SESSION_VALUE_FLAGS: [&str; 6] = [
    "--video",
    "--output",
    "--capture",
    "--instance",
    "--bitrate",
    "--render-node",
];

/// A session flag's value: not empty, not another flag or a CUA command.
fn is_flag_value(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && command_word(value).is_none()
}

/// Whether `cmdline` tries to be a CUA command, even a malformed one that
/// [`parse_exec_command`] refuses: some word starts with `--cua-` or is a
/// bare `cua-status`, `cua-install`, `cua-mcp`, or `cua-stop`. A server
/// answers such a line with an error instead of treating it as a video
/// session request.
pub fn looks_like_cua_command(cmdline: &str) -> bool {
    cmdline
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '`'))
        .map(|word| word.trim_matches(['\'', '"']))
        .any(|word| {
            let word = word.split('=').next().unwrap_or(word);
            word.starts_with("--cua-") || command_word(word).is_some()
        })
}

fn install(version: &str) -> Option<CuaCommand> {
    is_valid_version(version).then(|| CuaCommand::Install {
        version: Some(version.to_owned()),
    })
}

/// The canonical remote command line for `cmd`, safe to pass to a POSIX
/// shell. A leading `~/` in `server_bin` is left unquoted so it expands.
pub fn format_exec_command(server_bin: &str, cmd: &CuaCommand) -> String {
    let bin = match server_bin.strip_prefix("~/") {
        Some(rest) if !rest.is_empty() => format!("~/{}", shell_quote(rest)),
        _ => shell_quote(server_bin),
    };
    let args = match cmd {
        CuaCommand::Status => "--cua-status".to_owned(),
        CuaCommand::Mcp => "--cua-mcp".to_owned(),
        CuaCommand::Stop => "--cua-stop".to_owned(),
        CuaCommand::Install { version: None } => "--cua-install".to_owned(),
        CuaCommand::Install { version: Some(v) } => {
            format!("--cua-install --cua-version {}", shell_quote(v))
        }
    };
    format!("{bin} {args}")
}

/// Whether `v` is an acceptable `--cua-version` value: 1–64 characters from
/// `[0-9A-Za-z._-]`, not starting with `-` or `.`.
pub fn is_valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && !v.starts_with(['-', '.'])
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn command_word(token: &str) -> Option<&'static str> {
    let word = token.strip_prefix("--").unwrap_or(token);
    match word {
        "cua-status" => Some("status"),
        "cua-install" => Some("install"),
        "cua-mcp" => Some("mcp"),
        "cua-stop" => Some("stop"),
        _ => None,
    }
}

fn is_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Split a command line the way a POSIX shell would for the simple cases:
/// whitespace, single quotes, double quotes, and backslash escapes. Anything
/// a shell would act on (operators, substitutions, globs, comments) or an
/// unterminated quote makes the whole line unacceptable.
fn tokenize(line: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = line.chars();

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => cur.push(c),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '\\') => cur.push(c),
                            c => {
                                cur.push('\\');
                                cur.push(c);
                            }
                        },
                        '$' | '`' => return None,
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                in_token = true;
                match chars.next()? {
                    '\n' | '\r' => return None,
                    c => cur.push(c),
                }
            }
            ';' | '|' | '&' | '$' | '`' | '<' | '>' | '(' | ')' | '{' | '}' | '*' | '?' | '['
            | ']' | '!' | '#' | '\n' | '\r' => return None,
            c if c.is_control() => return None,
            c => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token {
        tokens.push(cur);
    }
    Some(tokens)
}

fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b'-' | b':' | b'@' | b'%' | b'+' | b','
                )
        });
    if safe {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Answer to `--cua-status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuaStatus {
    pub enabled: bool,
    pub installed: bool,
    pub driver_path: Option<String>,
    pub driver_version: Option<String>,
    pub running: bool,
    pub permission_mode: PermissionMode,
    pub active_clients: usize,
    pub os: String,
    pub arch: String,
    pub socket_path: String,
    pub notes: Vec<String>,
}

/// Answer to `--cua-install`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuaInstallResult {
    pub ok: bool,
    pub version: String,
    pub path: String,
    pub sha256: String,
    pub message: String,
}

/// Answer to `--cua-stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuaStopResult {
    pub ok: bool,
    pub stopped_daemon: bool,
    pub disconnected_clients: usize,
}

/// Answer to a JSON command that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuaErrorResponse {
    pub ok: bool,
    /// Stable machine-readable reason: `disabled`, `not_installed`, `stopped`, `error`.
    pub code: String,
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(v: Option<&str>) -> CuaCommand {
        CuaCommand::Install {
            version: v.map(str::to_owned),
        }
    }

    #[test]
    fn parses_bare_flags_and_words() {
        assert_eq!(parse_exec_command("--cua-status"), Some(CuaCommand::Status));
        assert_eq!(parse_exec_command("cua-status"), Some(CuaCommand::Status));
        assert_eq!(parse_exec_command("  cua-mcp  "), Some(CuaCommand::Mcp));
        assert_eq!(parse_exec_command("--cua-stop"), Some(CuaCommand::Stop));
        assert_eq!(parse_exec_command("cua-install"), Some(install(None)));
    }

    #[test]
    fn parses_program_paths_and_env_prefixes() {
        for line in [
            "gliff-server --cua-mcp",
            "~/.local/bin/gliff-server --cua-mcp",
            "/usr/bin/gliff-server cua-mcp",
            "env WAYLAND_DISPLAY=wayland-1 gliff-server --cua-mcp",
            "env A=1 B=two ~/.local/bin/gliff-server --cua-mcp",
            "RUST_LOG=debug gliff-server --cua-mcp",
            "env --cua-mcp",
            "'/opt/My Apps/gliff-server' --cua-mcp",
            r#""C:\Program Files\gliff\gliff-win.exe" --cua-mcp"#,
            r"/opt/My\ Apps/gliff-server --cua-mcp",
        ] {
            assert_eq!(parse_exec_command(line), Some(CuaCommand::Mcp), "{line}");
        }
    }

    #[test]
    fn skips_known_session_flags_before_the_cua_flag() {
        for (line, cmd) in [
            (
                "gliff-server --low-bandwidth --cua-status",
                CuaCommand::Status,
            ),
            ("gliff-server --video cpu --cua-mcp", CuaCommand::Mcp),
            (
                "gliff-server --instance sig1 --cua-status",
                CuaCommand::Status,
            ),
            (
                "gliff-server --video=gpu --full-chroma --cua-stop",
                CuaCommand::Stop,
            ),
            (
                "env A=1 ~/.local/bin/gliff-server --headless --bitrate 8000 --cua-mcp",
                CuaCommand::Mcp,
            ),
            (
                "--stdio --render-node /dev/dri/renderD128 --cua-mcp",
                CuaCommand::Mcp,
            ),
            (
                "gliff-server --output DP-1 --capture=shm --cua-install --cua-version 0.73.7",
                install(Some("0.73.7")),
            ),
        ] {
            assert_eq!(parse_exec_command(line), Some(cmd), "{line}");
        }
    }

    #[test]
    fn unknown_flags_and_bad_session_values_are_still_refused() {
        for line in [
            "gliff-server --bogus --cua-status",
            "gliff-server --cua-mcp; rm -rf ~",
            "gliff-server --video --cua-mcp",
            "gliff-server --video= --cua-mcp",
            "gliff-server --video cpu",
            "gliff-server --instance --cua-status --cua-status",
            "gliff-server --low-bandwidth=1 --cua-status",
            "gliff-server --low-bandwidth --cua-status extra",
            "gliff-server --cua-status --low-bandwidth",
            "gliff-server --video cpu gpu --cua-mcp",
            "gliff-server --video $(id) --cua-mcp",
        ] {
            assert_eq!(parse_exec_command(line), None, "{line:?}");
        }
        assert!(looks_like_cua_command("gliff-server --bogus --cua-status"));
        assert!(looks_like_cua_command("gliff-server --cua-mcp; rm -rf ~"));
    }

    #[test]
    fn parses_install_versions() {
        assert_eq!(
            parse_exec_command("gliff-server --cua-install --cua-version 0.73.7"),
            Some(install(Some("0.73.7")))
        );
        assert_eq!(
            parse_exec_command("--cua-install --cua-version=1.0.0-rc.1"),
            Some(install(Some("1.0.0-rc.1")))
        );
        assert_eq!(
            parse_exec_command("cua-install --cua-version 'v0.74.0'"),
            Some(install(Some("v0.74.0")))
        );
    }

    #[test]
    fn rejects_bad_versions() {
        for line in [
            "--cua-install --cua-version",
            "--cua-install --cua-version ''",
            "--cua-install --cua-version '1.0;rm -rf ~'",
            "--cua-install --cua-version '../../etc'",
            "--cua-install --cua-version -1",
            "--cua-install --cua-version=.hidden",
            "--cua-install --cua-version 'a b'",
            "--cua-install --cua-version 1.0 extra",
            "--cua-install --cua-versionX 1.0",
        ] {
            assert_eq!(parse_exec_command(line), None, "{line}");
        }
    }

    #[test]
    fn rejects_shell_metacharacters_and_noise() {
        for line in [
            "--cua-status; rm -rf ~",
            "--cua-status && reboot",
            "--cua-status | nc host 1",
            "--cua-status > /tmp/x",
            "gliff-server --cua-mcp $(id)",
            "gliff-server --cua-mcp `id`",
            "\"$HOME/gliff-server\" --cua-mcp",
            "gliff-server --cua-mcp\nreboot",
            "gliff-server --cua-mcp # comment",
            "gliff-server* --cua-mcp",
            "'unterminated --cua-mcp",
            "gliff-server --cua-mcp --verbose",
            "gliff-server --cua-mcp --cua-stop",
            "gliff-server --cua-status-extra",
            "env -i gliff-server --cua-mcp",
            "--cua-version 1.0 --cua-install",
        ] {
            assert_eq!(parse_exec_command(line), None, "{line:?}");
        }
    }

    #[test]
    fn non_cua_commands_are_none() {
        for line in [
            "",
            "   ",
            "gliff-server",
            "gliff-server --stdio",
            "ls -la",
            "env",
            "env FOO=1",
            "cua-driver mcp",
        ] {
            assert_eq!(parse_exec_command(line), None, "{line:?}");
        }
    }

    #[test]
    fn malformed_cua_lines_are_recognised() {
        for line in [
            "--cua-status; rm -rf ~",
            "gliff-server --cua-mcp --verbose",
            "gliff-server --cua-mcp $(id)",
            "--cua-install --cua-version '1.0;rm -rf ~'",
            "gliff-server --cua-unknown",
            "'cua-mcp'",
            "env A=1 gliff-server cua-stop extra",
            "gliff-server --cua-version=1.0",
        ] {
            assert!(looks_like_cua_command(line), "{line:?}");
        }
        for line in [
            "",
            "gliff-server --stdio",
            "gliff-server --stdio --low-bandwidth",
            "cua-driver mcp",
            "ls -la",
            "gliff-server --allow-cua",
        ] {
            assert!(!looks_like_cua_command(line), "{line:?}");
        }
        // Every line parse_exec_command accepts looks like one.
        assert!(looks_like_cua_command(
            "~/.local/bin/gliff-server --cua-mcp"
        ));
    }

    #[test]
    fn format_is_canonical() {
        assert_eq!(
            format_exec_command("gliff-server", &CuaCommand::Status),
            "gliff-server --cua-status"
        );
        assert_eq!(
            format_exec_command("~/.local/bin/gliff-server", &CuaCommand::Mcp),
            "~/.local/bin/gliff-server --cua-mcp"
        );
        assert_eq!(
            format_exec_command("/opt/My Apps/gliff", &CuaCommand::Stop),
            "'/opt/My Apps/gliff' --cua-stop"
        );
        assert_eq!(
            format_exec_command("~/My Apps/gliff", &CuaCommand::Stop),
            "~/'My Apps/gliff' --cua-stop"
        );
        assert_eq!(
            format_exec_command("gliff", &install(Some("0.73.7"))),
            "gliff --cua-install --cua-version 0.73.7"
        );
    }

    #[test]
    fn format_parse_roundtrip() {
        let cmds = [
            CuaCommand::Status,
            CuaCommand::Mcp,
            CuaCommand::Stop,
            install(None),
            install(Some("0.73.7")),
        ];
        for bin in [
            "gliff-server",
            "~/.local/bin/gliff-server",
            "/opt/it's here/gliff",
            r"C:\Program Files\gliff\gliff-win.exe",
        ] {
            for cmd in &cmds {
                let line = format_exec_command(bin, cmd);
                assert_eq!(parse_exec_command(&line).as_ref(), Some(cmd), "{line}");
            }
        }
    }

    #[test]
    fn responses_are_single_line_json() {
        let status = CuaStatus {
            enabled: true,
            installed: false,
            driver_path: None,
            driver_version: None,
            running: false,
            permission_mode: PermissionMode::Unrestricted,
            active_clients: 0,
            os: "linux".into(),
            arch: "x86_64".into(),
            socket_path: "/run/user/1000/gliff-cua.sock".into(),
            notes: vec!["a\nb".into()],
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains('\n'));
        assert!(json.contains("\"permission_mode\":\"unrestricted\""));
        assert_eq!(serde_json::from_str::<CuaStatus>(&json).unwrap(), status);
    }
}
