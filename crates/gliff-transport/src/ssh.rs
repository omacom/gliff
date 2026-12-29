//! Spawn `gliff-server --stdio` over ssh and expose its stdio as a stream.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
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
    /// No known-hosts file named this host before the connection, and an
    /// unknown key was going to be accepted.
    pub first_contact: bool,
}

/// What the attempt on the default port showed before a fallback to 2222.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port22 {
    /// Nothing listens there.
    Refused,
    /// The system's own ssh server let us in, but no gliff server started.
    NoServer,
    /// The system's own ssh server turned our keys down. `first_contact`
    /// comes from [`SshStream::first_contact`], never from what ssh printed:
    /// anyone on the network can have it print text of theirs.
    Denied { first_contact: bool },
}

/// A reactive fallback connection on port 2222 (`gliff-win`, `gliff-osx`),
/// produced only after the default port 22 led to no gliff server.
#[derive(Debug, Clone)]
pub struct SshFallback {
    pub target: SshTarget,
    /// Whether unknown host keys may be trusted on first use. Disabled when
    /// `known_hosts` already has an entry for this host, on port 22 or 2222,
    /// so an attacker resetting port 22 cannot downgrade a known host to an
    /// untrusted listener on port 2222.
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
    let (mut cmd, first_contact) = ssh_command(target, accept_new_host_keys);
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
            append_bounded_tail(
                &mut captured_task.lock().unwrap_or_else(|e| e.into_inner()),
                chunk,
                STDERR_CAPTURE_LIMIT,
            );
            let _ = terminal().try_send(chunk.to_vec());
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
        first_contact,
    })
}

/// Where ssh's stderr goes to reach the client's terminal.
fn terminal() -> &'static SyncSender<Vec<u8>> {
    static TERMINAL: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();
    TERMINAL.get_or_init(|| forward_to(io::stderr()))
}

/// Write what is sent to `out` on a thread of its own, so a terminal that
/// takes no output holds up neither the session nor its timers. Output that
/// does not fit in the queue meanwhile is for the sender to drop.
fn forward_to(mut out: impl io::Write + Send + 'static) -> SyncSender<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
    let _ = std::thread::Builder::new()
        .name("gliff-ssh-stderr".into())
        .spawn(move || {
            for chunk in rx {
                let _ = out.write_all(&chunk);
            }
        });
    tx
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

/// The ssh command for `target`, and whether this is the first contact with
/// the host.
fn ssh_command(target: &SshTarget, accept_new_host_keys: bool) -> (Command, bool) {
    let (host, ssh_args) = target_with_inline_port(target);
    let config = ssh_config_brief(&ssh_args, &host).map(|out| out.stdout);
    let policy = if accept_new_host_keys {
        config
            .as_deref()
            .is_some_and(host_key_checking_is_default)
            .then_some("accept-new")
    } else {
        // Whatever the user set, and even if ssh config could not be read:
        // gliff chose to come here, not the user. It also keeps ssh's own
        // `ask` from waiting for an answer in the terminal.
        Some("yes")
    };
    let first_contact = accept_new_host_keys
        && config
            .filter(|c| policy.is_some() || takes_new_host_keys(c))
            .and_then(|c| SshConfigView::parse(&c))
            .is_some_and(|view| !view.host_is_known());
    let mut cmd = Command::new("ssh");
    cmd.args(build_ssh_args(
        &ssh_args,
        &host,
        &target.server_bin,
        &target.server_args,
        policy,
    ));
    (cmd, first_contact)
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
    host_key_policy: Option<&str>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]
        .into_iter()
        .map(OsString::from)
        .collect();
    // Before `ssh_args`, since ssh keeps the first value it is given.
    if let Some(policy) = host_key_policy {
        args.push("-o".into());
        args.push(format!("StrictHostKeyChecking={policy}").into());
    }
    args.extend(ssh_args.iter().map(OsString::from));
    args.push("--".into());
    args.push(host.into());
    args.push(server_bin.into());
    args.push("--stdio".into());
    args.extend(server_args.iter().map(OsString::from));
    args
}

/// Check whether `target` should reactively fall back to port 2222 (`gliff-win`
/// / `gliff-osx`) after port 22 led to no gliff server.
///
/// Only triggers when nothing configured a port (no inline port, no `ssh://`
/// port, no `-p`/`Port` in `ssh_args`, no `ProxyJump`/`ProxyCommand`, and no
/// explicit `Port` in ssh config) and TCP port 2222 accepts connections. When
/// port 22 did answer, port 2222 must also present itself as gliff-osx or
/// gliff-win, so that an unrelated service there never hides what is wrong
/// on port 22.
///
/// When port 22 let us in, the key of the user's own gliff server is read over
/// that connection and is the only new one trusted.
pub fn fallback_ssh_target(target: &SshTarget, port22: Port22) -> Option<SshFallback> {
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
    let first_contact = match port22 {
        Port22::Refused => {
            if probe_port(&view.hostname, GLIFF_ALT_SSH_PORT, view.address_family)
                != PortState::Open
            {
                return None;
            }
            !view.host_is_known()
        }
        Port22::NoServer => false,
        Port22::Denied { first_contact } => first_contact,
    };
    let mut fallback = target.clone();
    fallback.host = host.clone();
    fallback.ssh_args.push("-p".into());
    fallback.ssh_args.push(GLIFF_ALT_SSH_PORT.to_string());
    if port22 != Port22::Refused {
        let server = gliff_server_on(&view.hostname, GLIFF_ALT_SSH_PORT, view.address_family)?;
        // What ssh already goes by for port 2222 has to decide there: a key on
        // file, or a KnownHostsCommand of the user's that ours would replace.
        if port22 == Port22::NoServer && view.is_new_on_gliff_port() {
            match host_key_of(server, &target.ssh_args, &host)
                .as_deref()
                .and_then(trust_only_for_this_run)
            {
                Some(option) => fallback.ssh_args.extend(["-o".into(), option]),
                None => tracing::debug!("could not read the key of the server on port 2222"),
            }
        }
    }
    Some(SshFallback {
        target: fallback,
        accept_new_host_keys: first_contact && view.is_new_on_gliff_port(),
    })
}

/// A gliff server with an ssh server of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GliffServer {
    Osx,
    Win,
}

impl GliffServer {
    /// Recognise one by the identification string its ssh server opens with.
    fn from_banner(line: &str) -> Option<Self> {
        match line.trim_end().strip_prefix("SSH-2.0-")? {
            "gliff_osx" => Some(Self::Osx),
            "gliff_win" => Some(Self::Win),
            _ => None,
        }
    }

    /// Where it keeps its host key, as seen from the home directory an ssh
    /// login starts in. Other accounts of that machine cannot write to the
    /// first, and `ssh-keygen` refuses a key file others own or can read.
    fn host_key_file(self) -> &'static str {
        match self {
            Self::Osx => "Library/Application Support/gliff-osx/ssh_host_ed25519_key",
            Self::Win => "C:/ProgramData/gliff-win/ssh_host_ed25519_key",
        }
    }
}

/// The gliff server that answers on `host:port`, if one does.
fn gliff_server_on(host: &str, port: u16, family: AddressFamily) -> Option<GliffServer> {
    let addrs = select_probe_addrs((host, port).to_socket_addrs().ok()?, family);
    addrs.iter().find_map(|addr| {
        let mut stream = TcpStream::connect_timeout(addr, PORT_PROBE_TIMEOUT).ok()?;
        let deadline = Instant::now() + BANNER_TIMEOUT;
        let mut line = Vec::new();
        while !line.contains(&b'\n') && line.len() < 256 {
            // Out of time leaves zero, which is refused.
            let left = deadline.saturating_duration_since(Instant::now());
            stream.set_read_timeout(Some(left)).ok()?;
            let mut chunk = [0u8; 256];
            match stream.read(&mut chunk).ok()? {
                0 => return None,
                n => line.extend_from_slice(&chunk[..n]),
            }
        }
        let line = line.split(|&b| b == b'\n').next()?;
        GliffServer::from_banner(std::str::from_utf8(line).ok()?)
    })
}

/// Read the public half of the gliff server's host key over port 22, whose
/// own key ssh has just verified. Reading the user's file, rather than asking
/// whatever listens on port 2222, keeps other accounts of a shared machine
/// from passing off a server of theirs.
fn host_key_of(server: GliffServer, ssh_args: &[String], host: &str) -> Option<String> {
    let mut cmd = std::process::Command::new("ssh");
    for option in [
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        "ForwardAgent=no",
        "ClearAllForwardings=yes",
    ] {
        cmd.args(["-o", option]);
    }
    cmd.arg("-T")
        .args(ssh_args)
        .arg("--")
        .arg(host)
        .arg(format!("ssh-keygen -y -f \"{}\"", server.host_key_file()));
    let out = run_cmd_with_timeout(cmd, HOST_KEY_TIMEOUT)?;
    out.status
        .success()
        .then(|| ed25519_public_key(&String::from_utf8_lossy(&out.stdout)))?
}

/// The Ed25519 key in the output of `ssh-keygen -y` as `ssh-ed25519 BASE64`.
/// Nothing but a well-formed one passes, since it goes into an ssh option.
fn ed25519_public_key(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let key = line
            .strip_prefix("ssh-ed25519 ")?
            .split_whitespace()
            .next()?;
        let well_formed = key.len() == 68
            && key.starts_with("AAAAC3NzaC1lZDI1NTE5AAAAI")
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
        well_formed.then(|| format!("ssh-ed25519 {key}"))
    })
}

/// The ssh option that makes `key` a known one for a single run, without
/// writing to the user's `known_hosts`.
fn trust_only_for_this_run(key: &str) -> Option<String> {
    let echo = ["/usr/bin/echo", "/bin/echo"]
        .into_iter()
        .find(|p| Path::new(p).is_file())?;
    Some(format!("KnownHostsCommand={echo} * {key}"))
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

/// Run a short subprocess with piped stdout/stderr and a hard wall-clock limit,
/// which covers the pipes as well as the process.
fn run_cmd_with_timeout(mut cmd: std::process::Command, timeout: Duration) -> Option<CmdOutput> {
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = drain(child.stdout.take()?);
    let stderr = drain(child.stderr.take()?);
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
    let status = status?;
    let pipes_by = Instant::now() + PIPE_GRACE;
    Some(CmdOutput {
        status,
        stdout: stdout.take(pipes_by),
        stderr: stderr.take(pipes_by),
    })
}

/// How long the pipes of a command that ended may stay open. A helper it left
/// running, such as one a `Match exec` started, can hold them for good.
const PIPE_GRACE: Duration = Duration::from_millis(250);

/// How much of a command's output is kept; the rest is read and dropped.
const MOST_OUTPUT: usize = 1 << 20;

/// A pipe being read to its end on a thread of its own.
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    ended: mpsc::Receiver<()>,
}

fn drain(mut pipe: impl Read + Send + 'static) -> Drain {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (done, ended) = mpsc::channel();
    let into = buf.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut into = into.lock().unwrap_or_else(|e| e.into_inner());
            if into.len() < MOST_OUTPUT {
                into.extend_from_slice(&chunk[..n]);
            }
        }
        let _ = done.send(());
    });
    Drain { buf, ended }
}

impl Drain {
    /// What the pipe gave until its end, or until `deadline`.
    fn take(self, deadline: Instant) -> Vec<u8> {
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = self.ended.recv_timeout(left);
        std::mem::take(&mut self.buf.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Effective configuration and debug trace from `ssh -G`.
struct SshConfigOutput {
    stdout: String,
    stderr: String,
}

/// Whether ssh's effective StrictHostKeyChecking in `ssh -G` output is the
/// default `ask`, i.e. neither ssh config nor ssh_args set it.
fn host_key_checking_is_default(config: &str) -> bool {
    config.lines().any(|l| l == "stricthostkeychecking ask")
}

/// Whether the user set ssh to take unknown host keys by itself. `ssh -G`
/// prints `no` and `off` as `false`.
fn takes_new_host_keys(config: &str) -> bool {
    config.lines().any(|l| {
        matches!(
            l,
            "stricthostkeychecking accept-new" | "stricthostkeychecking false"
        )
    })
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
/// How long the host may take to report the key of its gliff server.
const HOST_KEY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the server on port 2222 may take to identify itself.
const BANNER_TIMEOUT: Duration = Duration::from_secs(1);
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

/// `destination` with the port gliff-osx and gliff-win serve in place of its
/// own, in a form that can be typed; `None` when it already names that port.
pub fn on_gliff_port(destination: &str) -> Option<String> {
    let plain = destination
        .strip_prefix("ssh://")
        .map_or(destination, |rest| rest.split('/').next().unwrap_or(rest));
    let (host, port) = split_host_port(plain);
    if port == Some(GLIFF_ALT_SSH_PORT) {
        return None;
    }
    let (user, host) = host.split_at(host.rfind('@').map_or(0, |at| at + 1));
    Some(if host.contains(':') {
        format!("{user}[{host}]:{GLIFF_ALT_SSH_PORT}")
    } else {
        format!("{user}{host}:{GLIFF_ALT_SSH_PORT}")
    })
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
    let mut files: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let sets_port = |files: &HashMap<PathBuf, Vec<String>>, path: &Path, start: usize| {
        files.get(path).is_some_and(|l| section_sets_port(l, start))
    };
    // The criteria of the `Match` being tried. ssh reports each one it meets,
    // and only then whether all of them did.
    let mut trying: Option<&str> = None;
    for line in stderr.lines().map(str::trim) {
        if let Some(path) = line.strip_prefix("debug1: Reading configuration data ") {
            let path = Path::new(path.trim());
            if let Some(text) = read_file(path) {
                files.insert(path.into(), text.lines().map(str::to_owned).collect());
            }
            if sets_port(&files, path, 0) {
                return true;
            }
        } else if let Some(rest) = line.strip_prefix("debug2: checking match for '") {
            trying = rest.rsplit_once("' host ").map(|(criteria, _)| criteria);
        } else if line == "debug2: match not found" {
            trying = None;
        } else if line == "debug2: match found" {
            // The trace names no line for some criteria, such as `all`, so
            // the block is found by its text.
            let Some(criteria) = trying.take() else {
                continue;
            };
            let found = files.values().any(|lines| {
                lines.iter().enumerate().any(|(i, l)| {
                    match_criteria(l).is_some_and(|c| same_words(c, criteria))
                        && section_sets_port(lines, i + 1)
                })
            });
            if found {
                return true;
            }
        } else if let Some((path, number)) = line
            .strip_prefix("debug1: ")
            .and_then(|l| l.split_once(": Applying options for "))
            .and_then(|(at, _)| at.rsplit_once(" line "))
        {
            // The number is 1-based and points at the `Host` header, so the
            // section starts at that index.
            let Ok(start) = number.parse::<usize>() else {
                continue;
            };
            if sets_port(&files, Path::new(path), start) {
                return true;
            }
        }
    }
    false
}

/// What follows `Match` on a line that has one.
fn match_criteria(line: &str) -> Option<&str> {
    let keyword = ssh_config_keyword(line)?;
    keyword
        .eq_ignore_ascii_case("match")
        .then(|| line.trim()[keyword.len()..].trim_start_matches([' ', '\t', '=']))
}

fn same_words(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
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
    /// Every file the known-hosts options may name; see [`known_hosts_paths`].
    known_hosts_files: Vec<PathBuf>,
    /// Known hosts may also be somewhere this cannot look.
    known_hosts_elsewhere: bool,
    /// The name ssh files this host's key under in place of its own.
    host_key_alias: Option<String>,
}

impl SshConfigView {
    /// Whether ssh may already know a key for this host on the port in use.
    fn host_is_known(&self) -> bool {
        self.key_is_known(self.port)
    }

    /// Whether a new key may be accepted on port 2222. One on file has to
    /// match, even if the user's own `StrictHostKeyChecking no` would go on.
    fn is_new_on_gliff_port(&self) -> bool {
        !self.key_is_known(GLIFF_ALT_SSH_PORT)
    }

    /// Whether ssh may already know a key for this host on `port`. An alias
    /// is one name for every port.
    fn key_is_known(&self, port: u16) -> bool {
        let name = match (&self.host_key_alias, port) {
            (Some(alias), _) => alias.clone(),
            (None, 22) => self.hostname.clone(),
            (None, port) => format!("[{}]:{port}", self.hostname),
        };
        self.known_hosts_elsewhere || host_in_known_hosts(&name, &self.known_hosts_files)
    }

    fn parse(output: &str) -> Option<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::parse_with_home(output, home.as_deref())
    }

    fn parse_with_home(output: &str, home: Option<&Path>) -> Option<Self> {
        let (mut hostname, mut port, mut proxied) = (None, None, false);
        let mut address_family = AddressFamily::Any;
        let mut known_hosts_files = Vec::new();
        let mut known_hosts_elsewhere = false;
        let mut host_key_alias = None;
        for line in output.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let value = value.trim();
            match key {
                "hostname" => hostname = Some(value.to_owned()),
                "port" => port = value.parse().ok(),
                "hostkeyalias" => host_key_alias = Some(value.to_owned()),
                "proxyjump" | "proxycommand" => proxied |= !value.eq_ignore_ascii_case("none"),
                "addressfamily" => {
                    address_family = match value {
                        "inet" => AddressFamily::Inet,
                        "inet6" => AddressFamily::Inet6,
                        _ => AddressFamily::Any,
                    };
                }
                "userknownhostsfile" | "globalknownhostsfile" => {
                    match known_hosts_paths(value, home) {
                        Some(paths) => known_hosts_files.extend(paths),
                        None => known_hosts_elsewhere = true,
                    }
                }
                "knownhostscommand" => {
                    known_hosts_elsewhere |= !value.eq_ignore_ascii_case("none");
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
            known_hosts_elsewhere,
            host_key_alias,
        })
    }
}

/// The files a known-hosts option of `ssh -G` may name, or `None` when that
/// cannot be told. ssh prints the paths unquoted with a space between them,
/// so a path with spaces looks like several: every run of neighbouring words
/// is a candidate. One that is no file does no harm, and the real paths are
/// always among them, relative ones included: ssh runs in this directory too.
fn known_hosts_paths(value: &str, home: Option<&Path>) -> Option<Vec<PathBuf>> {
    const MOST_WORDS: usize = 16;
    let words: Vec<&str> = value.split(' ').collect();
    if words.len() > MOST_WORDS {
        return None;
    }
    let mut paths = Vec::new();
    for from in 0..words.len() {
        for to in from..words.len() {
            match expand_ssh_path(&words[from..=to].join(" "), home) {
                ExpandedPath::Path(p) => paths.push(p),
                ExpandedPath::Unexpandable => return None,
            }
        }
    }
    Some(paths)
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
        let args: Vec<_> = build_ssh_args(&[], host, "gliff-server", &[], None)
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
        let args: Vec<_> = build_ssh_args(&ssh_args, &host, &target.server_bin, &[], None)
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
                    PathBuf::from("/home/me/.ssh/known_hosts /etc/ssh/kh"),
                    PathBuf::from("/etc/ssh/kh"),
                ],
                known_hosts_elsewhere: false,
                host_key_alias: None,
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
debug2: checking match for 'host match22' host match22 originally match22
debug3: /tmp/ssh_config line 7: matched 'host \"match22\"'
debug2: match found
debug1: /tmp/ssh_config line 9: Applying options for *
";
        assert!(config_sets_port(stderr_match, read));

        // One criterion that holds is not the whole block.
        let stderr_partial = "\
debug1: Reading configuration data /tmp/ssh_config
debug2: checking match for 'host match22' host match22 originally match22
debug3: /tmp/ssh_config line 7: matched 'host \"match22\"'
debug2: match not found
";
        assert!(!config_sets_port(stderr_partial, read));

        let global_cfg = "Port=22\nHost foo\n  HostName 127.0.0.1\n";
        let stderr_global = "debug1: Reading configuration data /tmp/global_cfg\n";
        assert!(config_sets_port(stderr_global, |p| {
            (p == Path::new("/tmp/global_cfg")).then(|| global_cfg.to_owned())
        }));
    }

    /// The build machines do not all have OpenSSH.
    fn installed(program: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
    }

    /// What the real ssh reports, rather than a copy of its trace.
    #[test]
    fn only_match_blocks_that_apply_choose_the_port() {
        if !installed("ssh") {
            return;
        }
        let sets_port = |config: &str| {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            io::Write::write_all(&mut file, config.as_bytes()).unwrap();
            let args = ["-F", file.path().to_str().unwrap(), "-l", "me"].map(String::from);
            let out = ssh_config_verbose(&args, "box").expect("ssh -G");
            config_sets_port(&out.stderr, |p| std::fs::read_to_string(p).ok())
        };
        assert!(sets_port("Match host box user me\n  Port 22\n"));
        assert!(sets_port("Match all\n  Port 22\n"));
        assert!(!sets_port("Match host * user bob\n  Port 22\n"));
        assert!(!sets_port(
            "Match host box exec \"false\"\n  Port 22\nMatch host box\n  Compression no\n"
        ));
    }

    #[test]
    fn known_hosts_paths_with_spaces_are_looked_in() {
        if !installed("ssh-keygen") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known hosts");
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
        std::fs::write(&file, format!("box {key}\n")).unwrap();
        // As `ssh -G` prints two files, the first with a space in its name.
        let config = format!(
            "hostname box\nport 22\nuserknownhostsfile {} /nonexistent/kh2\n",
            file.display()
        );
        let view = SshConfigView::parse(&config).unwrap();
        assert!(!view.known_hosts_elsewhere);
        assert!(host_in_known_hosts("box", &view.known_hosts_files));
        assert!(!host_in_known_hosts("other", &view.known_hosts_files));

        let elsewhere = |line: &str| {
            SshConfigView::parse(&format!("hostname box\nport 22\n{line}\n"))
                .unwrap()
                .known_hosts_elsewhere
        };
        assert!(elsewhere("userknownhostsfile /keys/%h"));
        let mixed = known_hosts_paths("known_hosts /etc/ssh/kh", None).unwrap();
        assert!(mixed.contains(&PathBuf::from("known_hosts")));
        assert!(mixed.contains(&PathBuf::from("/etc/ssh/kh")));
        assert!(elsewhere("knownhostscommand /usr/bin/keys %H"));
        assert!(!elsewhere("userknownhostsfile none"));
    }

    #[test]
    fn a_helper_left_behind_does_not_hold_a_command_up() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; sleep 5 &"]);
        let started = Instant::now();
        let out = run_cmd_with_timeout(cmd, Duration::from_secs(4)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
    }

    #[test]
    fn a_terminal_that_takes_nothing_does_not_hold_the_session_up() {
        struct Stuck(mpsc::Receiver<()>);
        impl io::Write for Stuck {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let _ = self.0.recv();
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (_hold, held) = mpsc::channel();
        let terminal = forward_to(Stuck(held));
        let sent = (0..1000)
            .filter(|_| terminal.try_send(vec![b'x']).is_ok())
            .count();
        assert!((64..=65).contains(&sent), "{sent}");
    }

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";

    #[test]
    fn only_a_well_formed_host_key_is_taken() {
        let commented = format!("{KEY} me@mac\r\n");
        assert_eq!(ed25519_public_key(&commented).as_deref(), Some(KEY));
        for bad in [
            String::new(),
            "zsh: command not found: ssh-keygen".into(),
            "ssh-ed25519".into(),
            KEY.replace("ssh-ed25519", "ssh-rsa"),
            format!("{KEY}AAAA"),
            KEY.replace("Hh4f", "%h4f").replace("HR4f", "%R4f"),
        ] {
            assert_eq!(ed25519_public_key(&bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_gliff_server_is_recognised_on_the_alternative_port() {
        let answer = |banner: &'static str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                io::Write::write_all(&mut stream, banner.as_bytes()).unwrap();
            });
            let found = gliff_server_on("127.0.0.1", port, AddressFamily::Inet);
            server.join().unwrap();
            found
        };
        assert_eq!(answer("SSH-2.0-gliff_osx\r\n"), Some(GliffServer::Osx));
        assert_eq!(answer("SSH-2.0-gliff_win\r\n"), Some(GliffServer::Win));
        assert_eq!(answer("SSH-2.0-OpenSSH_10.6\r\n"), None);
        assert_eq!(answer("HTTP/1.1 400 Bad Request\r\n"), None);
        assert_eq!(answer(""), None);
    }

    /// Ask the real ssh about a known host: its name on either port and an
    /// alias must count, whatever the attempt on port 22 printed.
    #[test]
    fn a_known_host_never_gets_a_new_key_accepted() {
        if !installed("ssh") || !installed("ssh-keygen") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let known = dir.path().join("known_hosts");
        std::fs::write(&known, format!("box,[box]:2222,alias {KEY}\n")).unwrap();
        let command = |host: &str, extra: &[&str], accept_new: bool| {
            let mut target = SshTarget::new(host);
            target.ssh_args = [
                "-F",
                "/dev/null",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
            ]
            .map(String::from)
            .to_vec();
            target
                .ssh_args
                .push(format!("UserKnownHostsFile={}", known.display()));
            target.ssh_args.extend(extra.iter().map(|a| a.to_string()));
            let (cmd, first_contact) = ssh_command(&target, accept_new);
            let policy = cmd
                .as_std()
                .get_args()
                .filter_map(|a| a.to_str()?.strip_prefix("StrictHostKeyChecking="))
                .map(str::to_owned)
                .next();
            (policy, first_contact)
        };
        let new = Some("accept-new".to_owned());
        assert_eq!(command("other", &[], true), (new.clone(), true));
        assert_eq!(command("box", &[], true), (new.clone(), false));
        assert_eq!(command("box:2222", &[], true), (new.clone(), false));
        assert_eq!(command("box:2200", &[], true), (new.clone(), true));
        assert_eq!(
            command("other", &["-o", "HostKeyAlias=alias"], true),
            (new, false)
        );
        // Without a new key to accept, ssh must refuse rather than ask.
        assert_eq!(command("other", &[], false), (Some("yes".into()), false));
        // What the user set stays, and nothing is added to it. It is a first
        // contact only if that takes a new key.
        for (setting, takes_new) in [("accept-new", true), ("no", true), ("yes", false)] {
            let option = format!("StrictHostKeyChecking={setting}");
            for (host, unknown) in [("other", true), ("box", false)] {
                assert_eq!(
                    command(host, &["-o", &option], true),
                    (Some(setting.to_owned()), takes_new && unknown),
                    "{host} {setting}"
                );
            }
        }
    }

    /// Ask the real ssh what the fallback's arguments come to, with the user's
    /// own setting in ssh config and on the command line.
    #[test]
    fn a_fallback_without_a_trusted_key_is_always_strict() {
        if !installed("ssh") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for setting in ["accept-new", "no", "ask"] {
            let config = dir.path().join(setting);
            std::fs::write(&config, format!("StrictHostKeyChecking {setting}\n")).unwrap();
            for extra in [None, Some(format!("StrictHostKeyChecking={setting}"))] {
                let mut target = SshTarget::new("box");
                target.ssh_args = vec!["-F".into(), config.display().to_string()];
                if let Some(extra) = extra {
                    target.ssh_args.extend(["-o".into(), extra]);
                }
                let (cmd, _) = ssh_command(&target, false);
                let out = std::process::Command::new("ssh")
                    .arg("-G")
                    .args(cmd.as_std().get_args())
                    .output()
                    .unwrap();
                let effective = String::from_utf8_lossy(&out.stdout).into_owned();
                assert!(
                    effective.lines().any(|l| l == "stricthostkeychecking true"),
                    "{setting}: {effective}"
                );
            }
        }
        // ssh config that cannot be read must not loosen it either.
        let mut broken = SshTarget::new("box");
        broken.ssh_args = vec!["-F".into(), "/nonexistent/config".into()];
        let (cmd, first_contact) = ssh_command(&broken, false);
        assert!(cmd
            .as_std()
            .get_args()
            .any(|a| a == "StrictHostKeyChecking=yes"));
        assert!(!first_contact);
    }

    #[test]
    fn a_key_is_looked_up_under_the_name_ssh_uses() {
        if !installed("ssh-keygen") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        std::fs::write(&file, format!("alias,[stale]:2222 {KEY}\n")).unwrap();
        let known = |lines: &str| {
            let config = format!("port 22\nuserknownhostsfile {}\n{lines}", file.display());
            SshConfigView::parse(&config).unwrap().key_is_known(2222)
        };
        assert!(known("hostname stale\n"));
        assert!(!known("hostname box\n"));
        assert!(known("hostname box\nhostkeyalias alias\n"));
        // Known on port 2222 only: new on port 22, but not for the fallback.
        let config = format!(
            "port 22\nhostname stale\nuserknownhostsfile {}\n",
            file.display()
        );
        let view = SshConfigView::parse(&config).unwrap();
        assert!(!view.host_is_known());
        assert!(!view.is_new_on_gliff_port());
        // With an alias, ssh does not look at the host's own name.
        assert!(!known("hostname stale\nhostkeyalias other\n"));
        // A command of the user's may know the key, and ours would replace it.
        assert!(known("hostname box\nknownhostscommand /usr/bin/keys %H\n"));
    }

    #[test]
    fn destinations_move_to_the_gliff_port() {
        let at = |d: &str| on_gliff_port(d);
        assert_eq!(at("me@mac").as_deref(), Some("me@mac:2222"));
        assert_eq!(at("mac:22").as_deref(), Some("mac:2222"));
        assert_eq!(at("::1").as_deref(), Some("[::1]:2222"));
        assert_eq!(at("me@[fe80::1]:22").as_deref(), Some("me@[fe80::1]:2222"));
        assert_eq!(at("ssh://me@mac:22/").as_deref(), Some("me@mac:2222"));
        assert_eq!(at("ssh://[::1]").as_deref(), Some("[::1]:2222"));
        assert_eq!(at("mac:2222"), None);
        for d in ["me@mac", "::1", "me@[fe80::1]:22"] {
            assert_eq!(split_host_port(&at(d).unwrap()).1, Some(2222), "{d}");
        }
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
