//! Spawn `gliff-server --stdio` over ssh and expose its stdio as a stream.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// How to reach the server host over ssh.
#[derive(Debug, Clone)]
pub struct SshTarget {
    /// `user@host`, `user@host:port`, `[ipv6]:port`, or an ssh config alias.
    pub host: String,
    /// Remote `gliff-server` path (default: `gliff-server` on PATH).
    pub server_bin: String,
    /// Extra args passed to the server after `--stdio`.
    pub server_args: Vec<String>,
    /// Extra ssh options (e.g. `-J jump`).
    pub ssh_args: Vec<String>,
}

impl SshTarget {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            server_bin: "gliff-server".into(),
            server_args: Vec::new(),
            ssh_args: Vec::new(),
        }
    }
}

/// Maximum trailing bytes of ssh stderr retained for error diagnosis.
const STDERR_CAPTURE_LIMIT: usize = 4096;

/// Captured ssh stderr from [`spawn_ssh`].
pub struct SshStderr {
    buf: Arc<Mutex<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
}

impl SshStderr {
    /// Collect captured ssh stderr, bounded by a short timeout so a lingering
    /// grandchild (such as a `ProxyCommand`) cannot stall error reporting.
    /// Always returns whatever trailing bytes were captured so far.
    pub async fn collect(self) -> String {
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_millis(250), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
        let captured = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&captured).into_owned()
    }
}

/// The spawned ssh process and its piped stdio, joined into one duplex stream.
pub struct SshStream {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: SshStderr,
}

/// A reactive fallback connection on port 2222 (`gliff-win`, `gliff-osx`),
/// produced only after the default port 22 refused the connection.
#[derive(Debug, Clone)]
pub struct SshFallback {
    pub target: SshTarget,
    /// Whether unknown host keys may be trusted on first use. Disabled when
    /// `known_hosts` already has an entry for this host (on port 22), so an
    /// attacker resetting port 22 cannot downgrade a known host to an untrusted
    /// listener on port 2222.
    pub accept_new_host_keys: bool,
}

/// Summary of local SSH keys that OpenSSH can offer for a target, computed
/// lazily only after `Permission denied (publickey)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshAuthInfo {
    /// True if at least one configured/default key file exists, an unexpandable
    /// `IdentityFile` token is present, or the configured SSH agent has keys.
    pub has_any_key: bool,
    /// True if `~/.ssh/id_ed25519` is among the identity files OpenSSH will try
    /// for this target (so generating it would actually be used).
    pub uses_default_ed25519: bool,
}

/// Spawn ssh. Compression is off (video is already compressed), the socket
/// asks for low-latency queuing, an inline port (`user@host:2222`, `[::1]:2222`)
/// is translated to `-p`, and unknown host keys are accepted unless ssh
/// config says otherwise. stderr is forwarded to the client's terminal and
/// its trailing bytes are retained for human-readable connection errors.
pub fn spawn_ssh(target: &SshTarget) -> io::Result<SshStream> {
    spawn_ssh_with_options(target, true)
}

/// Spawn ssh with explicit control over `StrictHostKeyChecking=accept-new`.
pub fn spawn_ssh_with_options(
    target: &SshTarget,
    accept_new_host_keys: bool,
) -> io::Result<SshStream> {
    let mut cmd = ssh_command(target, accept_new_host_keys);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_task = captured.clone();
    let task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut buf = [0u8; 1024];
        while let Ok(n) = stderr.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            let _ = io::Write::write_all(&mut io::stderr(), chunk);
            let mut dst = captured_task.lock().unwrap_or_else(|e| e.into_inner());
            append_bounded_tail(&mut dst, chunk, STDERR_CAPTURE_LIMIT);
        }
    });
    Ok(SshStream {
        child,
        stdin,
        stdout,
        stderr: SshStderr {
            buf: captured,
            task,
        },
    })
}

fn append_bounded_tail(buf: &mut Vec<u8>, chunk: &[u8], limit: usize) {
    if limit == 0 {
        return;
    }
    if chunk.len() >= limit {
        buf.clear();
        buf.extend_from_slice(&chunk[chunk.len() - limit..]);
        return;
    }
    let overflow = (buf.len() + chunk.len()).saturating_sub(limit);
    if overflow > 0 {
        buf.drain(..overflow);
    }
    buf.extend_from_slice(chunk);
}

fn ssh_command(target: &SshTarget, accept_new_host_keys: bool) -> Command {
    let (host, ssh_args) = target_with_inline_port(target);
    let add_accept_new = accept_new_host_keys && host_key_checking_is_default(&ssh_args, &host);
    let mut cmd = Command::new("ssh");
    cmd.args(build_ssh_args(
        &ssh_args,
        &host,
        &target.server_bin,
        &target.server_args,
        add_accept_new,
    ));
    cmd
}

/// Split any inline `:port` out of `target.host` into `-p PORT`.
fn target_with_inline_port(target: &SshTarget) -> (String, Vec<String>) {
    let (host, inline_port) = split_host_port(&target.host);
    let mut ssh_args = target.ssh_args.clone();
    if let Some(port) = inline_port {
        ssh_args.push("-p".into());
        ssh_args.push(port.to_string());
    }
    (host, ssh_args)
}

/// Pure ssh argument builder (unit-testable without invoking system `ssh`).
/// Ends ssh options with `--` before `host` so a host can never be parsed as
/// an ssh option.
fn build_ssh_args(
    ssh_args: &[String],
    host: &str,
    server_bin: &str,
    server_args: &[String],
    add_accept_new: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.extend(ssh_args.iter().map(OsString::from));
    if add_accept_new {
        args.push("-o".into());
        args.push("StrictHostKeyChecking=accept-new".into());
    }
    args.push("--".into());
    args.push(host.into());
    args.push(server_bin.into());
    args.push("--stdio".into());
    args.extend(server_args.iter().map(OsString::from));
    args
}

/// Check whether `target` should reactively fall back to port 2222 (`gliff-win`
/// / `gliff-osx`) after a pre-handshake `Connection refused` on port 22.
///
/// Only triggers when nothing configured a port (no inline port, no `ssh://`
/// port, no `-p`/`Port` in `ssh_args`, no `ProxyJump`/`ProxyCommand`, and no
/// explicit `Port` in ssh config) and TCP port 2222 accepts connections.
pub fn fallback_ssh_target(target: &SshTarget) -> Option<SshFallback> {
    let (host, inline_port) = split_host_port(&target.host);
    if inline_port.is_some() || ssh_uri_has_port(&target.host) || args_set_port(&target.ssh_args) {
        return None;
    }
    let cfg = ssh_config_verbose(&target.ssh_args, &host)?;
    let mut view = SshConfigView::parse(&cfg.stdout)?;
    if view.port == 22 && config_sets_port(&cfg.stderr, |p| std::fs::read_to_string(p).ok()) {
        view.explicit_port = true;
    }
    if view.proxied || view.explicit_port || view.port != 22 {
        return None;
    }
    if probe_port(&view.hostname, GLIFF_ALT_SSH_PORT, view.address_family) != PortState::Open {
        return None;
    }
    let already_known = host_in_known_hosts(&view.hostname, &view.known_hosts_files);
    let mut fallback = target.clone();
    fallback.host = host;
    fallback.ssh_args.push("-p".into());
    fallback.ssh_args.push(GLIFF_ALT_SSH_PORT.to_string());
    Some(SshFallback {
        target: fallback,
        accept_new_host_keys: !already_known,
    })
}

/// Inspect OpenSSH's effective `IdentityFile`s and `IdentityAgent` for `target`
/// (with bounded timeouts). Call lazily only on `Permission denied (publickey)`.
pub fn ssh_auth_probe(target: &SshTarget) -> SshAuthInfo {
    let (host, ssh_args) = target_with_inline_port(target);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let default_ed25519 = home.as_ref().map(|h| h.join(".ssh").join("id_ed25519"));

    if let Some(cfg) = ssh_config_brief(&ssh_args, &host) {
        let parsed = parse_auth_config(&cfg.stdout, home.as_deref());
        let has_file_key =
            parsed.has_unexpandable_token || parsed.identity_files.iter().any(|p| p.is_file());
        let has_agent_key = has_ssh_agent_keys(parsed.identity_agent.as_ref());
        let uses_default_ed25519 = default_ed25519
            .as_ref()
            .is_some_and(|ed| parsed.identity_files.iter().any(|p| p == ed));
        return SshAuthInfo {
            has_any_key: has_file_key || has_agent_key,
            uses_default_ed25519,
        };
    }

    // Fallback when `ssh -G` is unavailable: scan standard key locations and
    // the ambient SSH agent.
    let has_default_file = home.as_ref().is_some_and(|h| {
        let dir = h.join(".ssh");
        [
            "id_ed25519",
            "id_rsa",
            "id_ecdsa",
            "id_ed25519_sk",
            "id_ecdsa_sk",
            "id_mldsa44_ed25519",
        ]
        .iter()
        .any(|name| dir.join(name).is_file())
    });
    SshAuthInfo {
        has_any_key: has_default_file || has_ssh_agent_keys(Some(&IdentityAgent::Env)),
        uses_default_ed25519: default_ed25519.is_some(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IdentityAgent {
    None,
    Env,
    Path(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAuthConfig {
    identity_files: Vec<PathBuf>,
    has_unexpandable_token: bool,
    identity_agent: Option<IdentityAgent>,
}

fn parse_auth_config(ssh_g_stdout: &str, home: Option<&Path>) -> ParsedAuthConfig {
    let mut identity_files = Vec::new();
    let mut has_unexpandable_token = false;
    let mut identity_agent = Some(IdentityAgent::Env);

    for line in ssh_g_stdout.lines() {
        let Some((key, rest)) = line.split_once(' ') else {
            continue;
        };
        let value = rest.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "identityfile" => {
                if value.eq_ignore_ascii_case("none") {
                    continue;
                }
                match expand_ssh_path(value, home) {
                    ExpandedPath::Path(p) => identity_files.push(p),
                    ExpandedPath::Unexpandable => has_unexpandable_token = true,
                }
            }
            "identityagent" => {
                if value.eq_ignore_ascii_case("none") {
                    identity_agent = Some(IdentityAgent::None);
                } else if value == "SSH_AUTH_SOCK" {
                    identity_agent = Some(IdentityAgent::Env);
                } else if let Some(var) = value.strip_prefix('$') {
                    identity_agent =
                        std::env::var_os(var).map(|v| IdentityAgent::Path(PathBuf::from(v)));
                } else {
                    match expand_ssh_path(value, home) {
                        ExpandedPath::Path(p) => identity_agent = Some(IdentityAgent::Path(p)),
                        ExpandedPath::Unexpandable => identity_agent = None,
                    }
                }
            }
            _ => {}
        }
    }

    ParsedAuthConfig {
        identity_files,
        has_unexpandable_token,
        identity_agent,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpandedPath {
    Path(PathBuf),
    Unexpandable,
}

/// Expand leading `~/` and OpenSSH `%d` (home directory) / `%%` tokens.
/// Returns `Unexpandable` for `~user/...` or other `%`-tokens (`%h`, `%r`, …)
/// so callers do not falsely assume a configured key is missing.
fn expand_ssh_path(raw: &str, home: Option<&Path>) -> ExpandedPath {
    let raw = raw.trim_matches('"');
    let home_str = home.and_then(|h| h.to_str());
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    if let Some('~') = chars.peek().copied() {
        chars.next();
        match chars.peek().copied() {
            Some('/') | None => {
                let Some(h) = home_str else {
                    return ExpandedPath::Unexpandable;
                };
                out.push_str(h);
            }
            Some(_) => return ExpandedPath::Unexpandable,
        }
    }

    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('d') => {
                    let Some(h) = home_str else {
                        return ExpandedPath::Unexpandable;
                    };
                    out.push_str(h);
                }
                _ => return ExpandedPath::Unexpandable,
            }
        } else {
            out.push(c);
        }
    }
    ExpandedPath::Path(PathBuf::from(out))
}

fn has_ssh_agent_keys(agent: Option<&IdentityAgent>) -> bool {
    let mut cmd = std::process::Command::new("ssh-add");
    cmd.arg("-L");
    match agent {
        Some(IdentityAgent::None) | None => return false,
        Some(IdentityAgent::Env) => {}
        Some(IdentityAgent::Path(sock)) => {
            cmd.env("SSH_AUTH_SOCK", sock);
        }
    }
    run_cmd_with_timeout(cmd, Duration::from_secs(1))
        .is_some_and(|out| out.status.success() && !out.stdout.is_empty())
}

/// Whether `hostname` already has a key in any of `known_hosts_files` (handles
/// hashed entries via `ssh-keygen -F`). Returns `true` conservatively if
/// `ssh-keygen` fails or times out so fallback never bypasses host verification
/// on tool failure.
fn host_in_known_hosts(hostname: &str, known_hosts_files: &[PathBuf]) -> bool {
    if known_hosts_files.is_empty() {
        let mut cmd = std::process::Command::new("ssh-keygen");
        cmd.arg("-F").arg(hostname);
        return match run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT) {
            Some(out) => out.status.success() && !out.stdout.is_empty(),
            None => true,
        };
    }
    for file in known_hosts_files {
        if !file.is_file() {
            continue;
        }
        let mut cmd = std::process::Command::new("ssh-keygen");
        cmd.arg("-F").arg(hostname).arg("-f").arg(file);
        match run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT) {
            Some(out) if out.status.success() && !out.stdout.is_empty() => return true,
            Some(_) => {}
            None => return true,
        }
    }
    false
}

/// How long `ssh -G` or `ssh-keygen -F` may run before being killed.
const SSH_CONFIG_TIMEOUT: Duration = Duration::from_secs(2);

struct CmdOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run a short subprocess with piped stdout/stderr and a hard wall-clock limit.
fn run_cmd_with_timeout(mut cmd: std::process::Command, timeout: Duration) -> Option<CmdOutput> {
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout_pipe = child.stdout.take()?;
    let mut stderr_pipe = child.stderr.take()?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 1u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(sleep_ms));
                sleep_ms = (sleep_ms * 2).min(10);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out_reader.join().ok()?;
    let stderr = err_reader.join().ok()?;
    status.map(|status| CmdOutput {
        status,
        stdout,
        stderr,
    })
}

/// Effective configuration and debug trace from `ssh -G`.
struct SshConfigOutput {
    stdout: String,
    stderr: String,
}

/// Whether ssh's effective StrictHostKeyChecking for this host is the default
/// `ask`, i.e. neither ssh config nor ssh_args set it.
fn host_key_checking_is_default(ssh_args: &[String], host: &str) -> bool {
    ssh_config_brief(ssh_args, host)
        .is_some_and(|out| out.stdout.lines().any(|l| l == "stricthostkeychecking ask"))
}

fn ssh_config_brief(ssh_args: &[String], host: &str) -> Option<SshConfigOutput> {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-G").args(ssh_args).arg("--").arg(host);
    let out = run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT)?;
    out.status.success().then(|| SshConfigOutput {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// `ssh -G -vvv -oLogLevel=DEBUG3`: effective config plus matched `Host` and
/// `Match` trace (even when `ssh_args` includes `-q`).
fn ssh_config_verbose(ssh_args: &[String], host: &str) -> Option<SshConfigOutput> {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-G")
        .arg("-vvv")
        .arg("-oLogLevel=DEBUG3")
        .args(ssh_args)
        .arg("--")
        .arg(host);
    let out = run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT)?;
    out.status.success().then(|| SshConfigOutput {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// The port gliff-osx and gliff-win serve ssh on when port 22 is taken by
/// the system's own server, or not available to a user app.
const GLIFF_ALT_SSH_PORT: u16 = 2222;
/// How long one TCP probe of a candidate port may take.
const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(400);

/// Split an inline port off a destination: `user@host:2222` gives
/// `("user@host", Some(2222))` and `[::1]:2222` gives `("::1", Some(2222))`.
/// A bare IPv6 address, an `ssh://` URI (which ssh parses itself), or
/// anything else without a valid port is returned unchanged.
fn split_host_port(destination: &str) -> (String, Option<u16>) {
    let unchanged = || (destination.to_owned(), None);
    if destination.starts_with("ssh://") {
        return unchanged();
    }
    let (user, host) = match destination.rfind('@') {
        Some(at) => destination.split_at(at + 1),
        None => ("", destination),
    };
    if let Some(bracketed) = host.strip_prefix('[') {
        let Some((addr, rest)) = bracketed.split_once(']') else {
            return unchanged();
        };
        let port = match rest {
            "" => None,
            _ => match rest.strip_prefix(':').and_then(parse_port) {
                Some(port) => Some(port),
                None => return unchanged(),
            },
        };
        return (format!("{user}{addr}"), port);
    }
    match host.split_once(':') {
        Some((name, port)) if !name.is_empty() && !port.contains(':') => match parse_port(port) {
            Some(port) => (format!("{user}{name}"), Some(port)),
            None => unchanged(),
        },
        _ => unchanged(),
    }
}

/// Whether an `ssh://` URI specifies an explicit port (`ssh://user@host:22` or
/// `ssh://[::1]:22`).
fn ssh_uri_has_port(destination: &str) -> bool {
    let Some(rest) = destination.strip_prefix("ssh://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if let Some(bracketed) = hostport.strip_prefix('[') {
        bracketed
            .split_once(']')
            .and_then(|(_, tail)| tail.strip_prefix(':'))
            .and_then(parse_port)
            .is_some()
    } else {
        hostport
            .split_once(':')
            .filter(|(h, p)| !h.is_empty() && !p.contains(':'))
            .and_then(|(_, p)| parse_port(p))
            .is_some()
    }
}

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&p| p != 0)
}

/// Return the keyword of an ssh_config directive line, skipping blank lines
/// and `#` comments.
fn ssh_config_keyword(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == '=')
        .next()
        .filter(|k| !k.is_empty())
}

/// Whether the ssh_config section starting at 0-based `start_line` sets `Port`
/// before the next `Host` or `Match` block.
fn section_sets_port(lines: &[String], start_line: usize) -> bool {
    for line in lines.iter().skip(start_line) {
        let Some(kw) = ssh_config_keyword(line) else {
            continue;
        };
        if kw.eq_ignore_ascii_case("host") || kw.eq_ignore_ascii_case("match") {
            break;
        }
        if kw.eq_ignore_ascii_case("port") {
            return true;
        }
    }
    false
}

/// Inspect `ssh -G -vvv` stderr to detect whether any applied ssh_config
/// preamble or matched `Host`/`Match` block explicitly configured `Port`
/// (including `Port 22`), which `ssh -G` stdout cannot distinguish from the
/// default port 22.
fn config_sets_port(stderr: &str, read_file: impl Fn(&Path) -> Option<String>) -> bool {
    let mut cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        let (path, start_line) =
            if let Some(path) = line.strip_prefix("debug1: Reading configuration data ") {
                (Path::new(path.trim()), 0usize)
            } else {
                let Some(rest) = line
                    .strip_prefix("debug1: ")
                    .or_else(|| line.strip_prefix("debug3: "))
                else {
                    continue;
                };
                let Some((path_str, after_line)) = rest.rsplit_once(" line ") else {
                    continue;
                };
                let Some((num_str, action)) = after_line.split_once(": ") else {
                    continue;
                };
                let matched = action.starts_with("Applying options for ")
                    || action.starts_with("Matched ")
                    || action.starts_with("matched ");
                if !matched {
                    continue;
                }
                let Ok(line_no) = num_str.parse::<usize>() else {
                    continue;
                };
                // `line_no` is 1-based and points at the `Host`/`Match` header;
                // scan directives starting on the following line (`line_no`).
                (Path::new(path_str.trim()), line_no)
            };
        let lines = cache.entry(path.to_path_buf()).or_insert_with(|| {
            read_file(path).map(|text| text.lines().map(str::to_owned).collect())
        });
        if lines
            .as_deref()
            .is_some_and(|l| section_sets_port(l, start_line))
        {
            return true;
        }
    }
    false
}

/// Whether `ssh_args` choose a port: `-p N`, `-pN`, `-o Port=N` or `-oPort N`.
fn args_set_port(args: &[String]) -> bool {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "-p" || arg.strip_prefix("-p").and_then(parse_port).is_some() {
            return true;
        }
        let option = if arg == "-o" {
            it.next().map(String::as_str)
        } else {
            arg.strip_prefix("-o")
        };
        let key = option.and_then(|o| o.split(['=', ' ', '\t']).next());
        if key.is_some_and(|k| k.eq_ignore_ascii_case("port")) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddressFamily {
    Any,
    Inet,
    Inet6,
}

/// The parts of `ssh -G` output the port fallback looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SshConfigView {
    hostname: String,
    port: u16,
    /// An explicit `Port` directive matched in ssh config (even `Port 22`).
    explicit_port: bool,
    /// A ProxyJump or ProxyCommand is set: the host may not be reachable
    /// from here directly, so probing it means nothing.
    proxied: bool,
    address_family: AddressFamily,
    known_hosts_files: Vec<PathBuf>,
}

impl SshConfigView {
    fn parse(output: &str) -> Option<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::parse_with_home(output, home.as_deref())
    }

    fn parse_with_home(output: &str, home: Option<&Path>) -> Option<Self> {
        let (mut hostname, mut port, mut proxied) = (None, None, false);
        let mut address_family = AddressFamily::Any;
        let mut known_hosts_files = Vec::new();
        for line in output.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let value = value.trim();
            match key {
                "hostname" => hostname = Some(value.to_owned()),
                "port" => port = value.parse().ok(),
                "proxyjump" | "proxycommand" => proxied |= !value.eq_ignore_ascii_case("none"),
                "addressfamily" => {
                    address_family = match value {
                        "inet" => AddressFamily::Inet,
                        "inet6" => AddressFamily::Inet6,
                        _ => AddressFamily::Any,
                    };
                }
                "userknownhostsfile" | "globalknownhostsfile" => {
                    for token in value.split_whitespace() {
                        if token.eq_ignore_ascii_case("none") {
                            continue;
                        }
                        if let ExpandedPath::Path(p) = expand_ssh_path(token, home) {
                            known_hosts_files.push(p);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(Self {
            hostname: hostname.filter(|h| !h.is_empty())?,
            port: port?,
            explicit_port: false,
            proxied,
            address_family,
            known_hosts_files,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortState {
    Open,
    Refused,
    /// Timed out, unreachable, or the name did not resolve.
    Unknown,
}

/// Select candidate addresses to probe, honoring `AddressFamily` and ensuring
/// dual-stack hosts with multiple IPv6 records still try IPv4 (since
/// `gliff-win` and `gliff-osx` bind IPv4 by default).
fn select_probe_addrs(
    addrs: impl IntoIterator<Item = SocketAddr>,
    family: AddressFamily,
) -> Vec<SocketAddr> {
    match family {
        AddressFamily::Inet => addrs.into_iter().filter(|a| a.is_ipv4()).take(2).collect(),
        AddressFamily::Inet6 => addrs.into_iter().filter(|a| a.is_ipv6()).take(2).collect(),
        AddressFamily::Any => {
            let mut first_v4 = None;
            let mut first_v6 = None;
            let mut order = Vec::with_capacity(2);
            for addr in addrs {
                if addr.is_ipv4() && first_v4.is_none() {
                    first_v4 = Some(addr);
                    order.push(addr);
                } else if addr.is_ipv6() && first_v6.is_none() {
                    first_v6 = Some(addr);
                    order.push(addr);
                }
                if first_v4.is_some() && first_v6.is_some() {
                    break;
                }
            }
            order
        }
    }
}

/// TCP-connect to `host:port`, trying at most one IPv6 and one IPv4 address
/// (or up to two addresses of the configured `AddressFamily`).
fn probe_port(host: &str, port: u16, family: AddressFamily) -> PortState {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return PortState::Unknown;
    };
    let selected = select_probe_addrs(addrs, family);
    probe_addrs(&selected, PORT_PROBE_TIMEOUT)
}

fn probe_addrs(addrs: &[SocketAddr], timeout: Duration) -> PortState {
    let mut state = PortState::Unknown;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(_) => return PortState::Open,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => state = PortState::Refused,
            Err(_) => {}
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_cannot_supply_ssh_options() {
        let host = "-oProxyCommand=touch /tmp/unwanted";
        let args: Vec<_> = build_ssh_args(&[], host, "gliff-server", &[], true)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let pos = args.iter().position(|a| a == host).unwrap();
        assert_eq!(args[pos - 1], "--");
        assert_eq!(args[pos + 1..], ["gliff-server", "--stdio"]);
    }

    #[test]
    fn inline_ports_split_off() {
        let split = |d: &str| split_host_port(d);
        assert_eq!(split("user@mac:2222"), ("user@mac".into(), Some(2222)));
        assert_eq!(split("mac:22"), ("mac".into(), Some(22)));
        assert_eq!(split("[::1]:2222"), ("::1".into(), Some(2222)));
        assert_eq!(
            split("me@[fe80::1]:2200"),
            ("me@fe80::1".into(), Some(2200))
        );
        assert_eq!(split("me@[fe80::1]"), ("me@fe80::1".into(), None));
        for unchanged in [
            "user@host",
            "host",
            "::1",
            "me@fe80::1",
            "host:",
            "host:0",
            "host:65536",
            "host:22x",
            ":22",
            "[::1",
            "[::1]x",
            "ssh://me@host:2222",
        ] {
            assert_eq!(split(unchanged), (unchanged.into(), None), "{unchanged}");
        }
    }

    #[test]
    fn ssh_uri_ports_are_detected() {
        assert!(ssh_uri_has_port("ssh://me@host:22"));
        assert!(ssh_uri_has_port("ssh://me@host:2222/"));
        assert!(ssh_uri_has_port("ssh://[::1]:22"));
        assert!(!ssh_uri_has_port("ssh://me@host"));
        assert!(!ssh_uri_has_port("ssh://[::1]"));
        assert!(!ssh_uri_has_port("me@host:22"));
    }

    #[test]
    fn inline_port_translates_to_dash_p() {
        let target = SshTarget::new("2@192.168.1.75:2222");
        let (host, ssh_args) = target_with_inline_port(&target);
        let args: Vec<_> = build_ssh_args(&ssh_args, &host, &target.server_bin, &[], false)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let p_pos = args.iter().position(|a| a == "-p").expect("has -p");
        assert_eq!(args[p_pos + 1], "2222");
        let sep = args.iter().position(|a| a == "--").expect("has --");
        assert_eq!(args[sep + 1], "2@192.168.1.75");
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking")));
    }

    #[test]
    fn explicit_ports_in_args_are_found() {
        let set =
            |args: &[&str]| args_set_port(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert!(set(&["-p", "2200"]));
        assert!(set(&["-p2200"]));
        assert!(set(&["-o", "Port=2200"]));
        assert!(set(&["-o", "port 2200"]));
        assert!(set(&["-oPort=2200"]));
        assert!(set(&["-J", "jump", "-o", "PORT=1"]));
        assert!(!set(&[]));
        assert!(!set(&["-J", "jump"]));
        assert!(!set(&["-o", "ProxyJump=jump"]));
        assert!(!set(&["-o", "Portable=yes"]));
        assert!(!set(&["-pfoo"]));
    }

    #[test]
    fn ssh_g_output_is_parsed() {
        let out = "user me\nhostname mac.local\nport 22\nproxycommand none\n\
                   addressfamily inet\nuserknownhostsfile ~/.ssh/known_hosts /etc/ssh/kh\n";
        assert_eq!(
            SshConfigView::parse_with_home(out, Some(Path::new("/home/me"))),
            Some(SshConfigView {
                hostname: "mac.local".into(),
                port: 22,
                explicit_port: false,
                proxied: false,
                address_family: AddressFamily::Inet,
                known_hosts_files: vec![
                    PathBuf::from("/home/me/.ssh/known_hosts"),
                    PathBuf::from("/etc/ssh/kh"),
                ],
            })
        );
        let jumped = "hostname 10.0.0.2\nport 22\nproxyjump bastion\n";
        assert!(SshConfigView::parse(jumped).unwrap().proxied);
        assert_eq!(SshConfigView::parse("port 22\n"), None);
        assert_eq!(SshConfigView::parse("hostname h\nport x\n"), None);
    }

    #[test]
    fn auth_config_parses_identity_files_tokens_and_agent() {
        let out = "identityfile ~/.ssh/id_ed25519\n\
                   identityfile %d/.ssh/custom\n\
                   identityfile none\n\
                   identityagent ~/.1password/agent.sock\n";
        let parsed = parse_auth_config(out, Some(Path::new("/home/alice")));
        assert!(!parsed.has_unexpandable_token);
        assert_eq!(
            parsed.identity_files,
            vec![
                PathBuf::from("/home/alice/.ssh/id_ed25519"),
                PathBuf::from("/home/alice/.ssh/custom"),
            ]
        );
        assert_eq!(
            parsed.identity_agent,
            Some(IdentityAgent::Path(PathBuf::from(
                "/home/alice/.1password/agent.sock"
            )))
        );

        let tokenized = "identityfile ~/.ssh/%h_key\nidentityagent none\n";
        let parsed = parse_auth_config(tokenized, Some(Path::new("/home/alice")));
        assert!(parsed.has_unexpandable_token);
        assert_eq!(parsed.identity_agent, Some(IdentityAgent::None));
    }

    #[test]
    fn bounded_tail_keeps_most_recent_stderr_bytes() {
        let mut buf = Vec::new();
        append_bounded_tail(&mut buf, b"hello ", 8);
        append_bounded_tail(&mut buf, b"world!", 8);
        assert_eq!(&buf, b"o world!");
        append_bounded_tail(&mut buf, b"0123456789", 8);
        assert_eq!(&buf, b"23456789");
    }

    #[tokio::test]
    async fn stderr_collect_returns_captured_text_even_when_reader_times_out() {
        let buf = Arc::new(Mutex::new(b"Permission denied (publickey).\n".to_vec()));
        let task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let stderr = SshStderr { buf, task };
        assert_eq!(stderr.collect().await, "Permission denied (publickey).\n");
    }

    #[test]
    fn probe_addrs_selection_includes_ipv4_on_dual_stack_hosts() {
        let v6_a: SocketAddr = "[2001:db8::1]:2222".parse().unwrap();
        let v6_b: SocketAddr = "[fd00::1]:2222".parse().unwrap();
        let v4: SocketAddr = "192.168.1.75:2222".parse().unwrap();
        assert_eq!(
            select_probe_addrs([v6_a, v6_b, v4], AddressFamily::Any),
            vec![v6_a, v4]
        );
        assert_eq!(
            select_probe_addrs([v6_a, v6_b, v4], AddressFamily::Inet),
            vec![v4]
        );
        assert_eq!(
            select_probe_addrs([v6_a, v6_b, v4], AddressFamily::Inet6),
            vec![v6_a, v6_b]
        );
    }

    #[test]
    fn explicit_port_22_in_host_and_match_blocks_is_detected() {
        let cfg = "\
Host test22
  HostName 127.0.0.1
  Port 22
Host testdef
  HostName 127.0.0.1
  # Port 22
Match host match22
  Port 22
Host *
  ServerAliveInterval 60
";
        let read = |p: &Path| (p == Path::new("/tmp/ssh_config")).then(|| cfg.to_owned());
        let stderr_22 = "\
debug1: Reading configuration data /tmp/ssh_config
debug1: /tmp/ssh_config line 1: Applying options for test22
debug1: /tmp/ssh_config line 9: Applying options for *
";
        assert!(config_sets_port(stderr_22, read));

        let stderr_def = "\
debug1: Reading configuration data /tmp/ssh_config
debug1: /tmp/ssh_config line 4: Applying options for testdef
debug1: /tmp/ssh_config line 9: Applying options for *
";
        assert!(!config_sets_port(stderr_def, read));

        let stderr_match = "\
debug1: Reading configuration data /tmp/ssh_config
debug3: /tmp/ssh_config line 7: matched 'host \"match22\"'
debug1: /tmp/ssh_config line 9: Applying options for *
";
        assert!(config_sets_port(stderr_match, read));

        let global_cfg = "Port=22\nHost foo\n  HostName 127.0.0.1\n";
        let stderr_global = "debug1: Reading configuration data /tmp/global_cfg\n";
        assert!(config_sets_port(stderr_global, |p| {
            (p == Path::new("/tmp/global_cfg")).then(|| global_cfg.to_owned())
        }));
    }

    #[test]
    fn probe_tells_open_from_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        assert_eq!(probe_addrs(&[open], PORT_PROBE_TIMEOUT), PortState::Open);
        assert_eq!(probe_addrs(&[], PORT_PROBE_TIMEOUT), PortState::Unknown);
        drop(listener);
        let refused = (0..10).any(|_| {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .unwrap();
            probe_addrs(&[port], PORT_PROBE_TIMEOUT) == PortState::Refused
                && probe_port("127.0.0.1", port.port(), AddressFamily::Inet) == PortState::Refused
        });
        assert!(refused, "no released port was refused");
    }
}
