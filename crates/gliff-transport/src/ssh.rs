//! Spawn `gliff-server --stdio` over ssh and expose its stdio as a stream,
//! plus the one-shot exec helpers (`gliff-server --cua-status` and friends)
//! that the CLI and the GTK UI share.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// How to reach the server host over ssh.
#[derive(Debug, Clone)]
pub struct SshTarget {
    /// `user@host` or an ssh config alias.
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

/// The spawned ssh process and its piped stdio, joined into one duplex stream.
pub struct SshStream {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

/// Spawn ssh. Compression is off (video is already compressed), the socket
/// asks for low-latency queuing, and an unknown host key is accepted on
/// first connect unless ssh config says otherwise. stderr is inherited so server logs reach the
/// client's terminal.
pub fn spawn_ssh(target: &SshTarget) -> io::Result<SshStream> {
    spawn_piped(ssh_command(target))
}

fn ssh_command(target: &SshTarget) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(base_args(&target.ssh_args, &target.host, true))
        .arg(&target.server_bin)
        .arg("--stdio")
        .args(&target.server_args);
    cmd
}

fn spawn_piped(mut cmd: Command) -> io::Result<SshStream> {
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::inherit());
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    Ok(SshStream {
        child,
        stdin,
        stdout,
    })
}

/// The ssh options every gliff connection uses, ending with `--` and the
/// host, so a host can never be read as an ssh option. `accept_new_keys`
/// allows trust on first use (see below).
fn base_args(ssh_args: &[String], host: &str, accept_new_keys: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.extend(ssh_args.iter().map(OsString::from));
    // No terminal to answer the host-key prompt: trust a host on first
    // connect, as typing "yes" would. A changed key still fails. Only when
    // the user's ssh config leaves the default, since -o would override it.
    if accept_new_keys && host_key_checking_is_default(ssh_args, host) {
        args.push("-o".into());
        args.push("StrictHostKeyChecking=accept-new".into());
    }
    args.push("--".into());
    args.push(host.into());
    args
}

/// How long `ssh -G` may run before it is killed.
const SSH_CONFIG_TIMEOUT: Duration = Duration::from_secs(2);

/// Effective configuration and debug trace from `ssh -G -v`.
struct SshConfigOutput {
    stdout: String,
    stderr: String,
}

/// Whether ssh's effective StrictHostKeyChecking for this host is the default
/// `ask`, i.e. neither ssh config nor ssh_args set it.
fn host_key_checking_is_default(ssh_args: &[String], host: &str) -> bool {
    ssh_config(ssh_args, host)
        .is_some_and(|out| out.stdout.lines().any(|l| l == "stricthostkeychecking ask"))
}

/// `ssh -G -v`: the effective client configuration and matched config-file
/// trace for `host`, bounded by [`SSH_CONFIG_TIMEOUT`], or `None` when ssh
/// cannot be run or times out.
fn ssh_config(ssh_args: &[String], host: &str) -> Option<SshConfigOutput> {
    let mut child = std::process::Command::new("ssh")
        .arg("-G")
        .arg("-v")
        .args(ssh_args)
        .arg("--")
        .arg(host)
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
    let deadline = Instant::now() + SSH_CONFIG_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out_reader.join().ok()?;
    let stderr = err_reader.join().ok()?;
    status.filter(|s| s.success()).map(|_| SshConfigOutput {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// One command run on a host over ssh exec, such as
/// `gliff-server --cua-status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshExecTarget {
    /// `user@host` or an ssh config alias.
    pub host: String,
    /// The remote command line, already quoted for the remote shell.
    pub command: String,
    /// Extra ssh options (e.g. `-J jump` or `-p 2222`).
    pub ssh_args: Vec<String>,
    /// Accept an unknown host key on first connect, as the video connection
    /// does (`StrictHostKeyChecking=accept-new`, only when ssh config leaves
    /// the default). `false` leaves host-key checking to ssh alone.
    pub accept_new_host_keys: bool,
}

impl SshExecTarget {
    pub fn new(host: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            command: command.into(),
            ssh_args: Vec::new(),
            accept_new_host_keys: true,
        }
    }

    /// A target for a destination as the user typed it: an inline port
    /// (`user@host:2222`) becomes `-p`, and a host with no port configured
    /// falls back to port 2222 (gliff-osx, gliff-win) when port 22 refuses
    /// the connection and 2222 accepts it. A host reached through that
    /// fallback never gets its key trusted on first use: whoever answers on
    /// 2222 was not chosen by the user, so ssh verifies `[host]:2222` against
    /// `known_hosts` as usual. May block for two short TCP probes, so call it
    /// off the UI thread.
    pub fn resolved(
        destination: &str,
        command: impl Into<String>,
        mut ssh_args: Vec<String>,
    ) -> Self {
        let (host, port_args, fallback) = resolve_ssh_destination(destination, &ssh_args);
        ssh_args.extend(port_args);
        Self {
            host,
            command: command.into(),
            ssh_args,
            accept_new_host_keys: !fallback,
        }
    }
}

/// The full argv (starting with `ssh`) that runs `target`, with the same
/// hardening as the video connection. Shared by [`spawn_ssh_exec`] and
/// callers that spawn processes their own way, such as `gio::Subprocess`.
/// Runs `ssh -G` once to read the host-key policy.
pub fn ssh_exec_argv(target: &SshExecTarget) -> Vec<OsString> {
    let mut argv = vec![OsString::from("ssh")];
    argv.extend(base_args(
        &target.ssh_args,
        &target.host,
        target.accept_new_host_keys,
    ));
    argv.push(OsString::from(&target.command));
    argv
}

/// Spawn [`ssh_exec_argv`] with piped stdin and stdout and inherited stderr.
pub fn spawn_ssh_exec(target: &SshExecTarget) -> io::Result<SshStream> {
    let argv = ssh_exec_argv(target);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    spawn_piped(cmd)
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

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&p| p != 0)
}

/// The ssh host and the port arguments for a destination as the user typed
/// it: an inline port becomes `-p PORT`; otherwise see
/// [`resolve_ssh_port_args`]. The flag says the port is the 2222 fallback.
fn resolve_ssh_destination(destination: &str, ssh_args: &[String]) -> (String, Vec<String>, bool) {
    match split_host_port(destination) {
        (host, Some(port)) => (host, vec!["-p".into(), port.to_string()], false),
        (host, None) => {
            let args = resolve_ssh_port_args(&host, ssh_args);
            let fallback = !args.is_empty();
            (host, args, fallback)
        }
    }
}

/// Extra ssh arguments that pick the port for `host`: `-p 2222` when
/// nothing chose a port (no `-p`/`Port` in `ssh_args`, and `ssh -G` reports
/// the default 22 with no proxy), port 22 refuses the connection, and port
/// [`GLIFF_ALT_SSH_PORT`] accepts it. Otherwise empty, and ssh connects as
/// it would on its own. Probes take at most a few hundred milliseconds.
fn resolve_ssh_port_args(host: &str, ssh_args: &[String]) -> Vec<String> {
    if args_set_port(ssh_args) {
        return Vec::new();
    }
    let Some(cfg) = ssh_config(ssh_args, host) else {
        return Vec::new();
    };
    let Some(mut view) = SshConfigView::parse(&cfg.stdout) else {
        return Vec::new();
    };
    if view.port == 22 && config_sets_port(&cfg.stderr, |p| std::fs::read_to_string(p).ok()) {
        view.explicit_port = true;
    }
    match fallback_port(&view, probe_port) {
        Some(port) => vec!["-p".into(), port.to_string()],
        None => Vec::new(),
    }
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

/// Inspect `ssh -G -v` stderr to detect whether any applied ssh_config
/// preamble or matched `Host`/`Match` block explicitly configured `Port`
/// (including `Port 22`), which `ssh -G` stdout cannot distinguish from the
/// default port 22.
fn config_sets_port(stderr: &str, read_file: impl Fn(&Path) -> Option<String>) -> bool {
    let mut cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        let (path, start_line) = if let Some(path) =
            line.strip_prefix("debug1: Reading configuration data ")
        {
            (Path::new(path.trim()), 0usize)
        } else {
            let Some(rest) = line.strip_prefix("debug1: ") else {
                continue;
            };
            let Some((path_str, after_line)) = rest.rsplit_once(" line ") else {
                continue;
            };
            let Some((num_str, action)) = after_line.split_once(": ") else {
                continue;
            };
            if !(action.starts_with("Applying options for ") || action.starts_with("Matched ")) {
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
}

impl SshConfigView {
    fn parse(output: &str) -> Option<Self> {
        let (mut hostname, mut port, mut proxied) = (None, None, false);
        for line in output.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let value = value.trim();
            match key {
                "hostname" => hostname = Some(value.to_owned()),
                "port" => port = value.parse().ok(),
                "proxyjump" | "proxycommand" => proxied |= !value.eq_ignore_ascii_case("none"),
                _ => {}
            }
        }
        Some(Self {
            hostname: hostname.filter(|h| !h.is_empty())?,
            port: port?,
            explicit_port: false,
            proxied,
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

fn fallback_port(view: &SshConfigView, probe: impl Fn(&str, u16) -> PortState) -> Option<u16> {
    if view.proxied || view.explicit_port || view.port != 22 {
        return None;
    }
    if probe(&view.hostname, 22) != PortState::Refused {
        return None;
    }
    (probe(&view.hostname, GLIFF_ALT_SSH_PORT) == PortState::Open).then_some(GLIFF_ALT_SSH_PORT)
}

/// TCP-connect to `host:port`, trying at most two of its addresses.
fn probe_port(host: &str, port: u16) -> PortState {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return PortState::Unknown;
    };
    let addrs: Vec<SocketAddr> = addrs.take(2).collect();
    probe_addrs(&addrs, PORT_PROBE_TIMEOUT)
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
        let target = SshTarget::new("-oProxyCommand=touch /tmp/unwanted");
        let cmd = ssh_command(&target);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        let host = args.iter().position(|a| *a == target.host).unwrap();
        assert_eq!(args[host - 1], "--");
    }

    #[test]
    fn exec_host_cannot_supply_ssh_options() {
        let target = SshExecTarget::new("-oProxyCommand=touch /tmp/unwanted", "true");
        let argv: Vec<_> = ssh_exec_argv(&target)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(argv[0], "ssh");
        assert_eq!(
            &argv[1..6],
            ["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]
        );
        let host = argv.iter().position(|a| *a == target.host).unwrap();
        assert_eq!(argv[host - 1], "--");
        // The command is the one argument after the host.
        assert_eq!(argv[host + 1..], ["true"]);
    }

    #[test]
    fn exec_keeps_extra_ssh_args_before_the_host() {
        let mut target = SshExecTarget::new("box", "gliff-server --cua-status");
        target.ssh_args = vec!["-p".into(), "2222".into()];
        let argv: Vec<_> = ssh_exec_argv(&target)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let p = argv.iter().position(|a| a == "-p").unwrap();
        let dashes = argv.iter().position(|a| a == "--").unwrap();
        assert!(p < dashes);
        assert_eq!(argv[p + 1], "2222");
        assert_eq!(argv[dashes + 1..], ["box", "gliff-server --cua-status"]);
    }

    #[test]
    fn the_port_fallback_never_trusts_a_new_host_key() {
        let argv = |target: &SshExecTarget| -> Vec<String> {
            ssh_exec_argv(target)
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect()
        };
        let mut target = SshExecTarget::new("box", "true");
        // A fresh ssh config leaves StrictHostKeyChecking at its default.
        target.ssh_args = vec!["-F".into(), "/dev/null".into()];
        let chosen = argv(&target);
        target.accept_new_host_keys = false;
        let fallback = argv(&target);
        assert!(!fallback.iter().any(|a| a.contains("StrictHostKeyChecking")));
        // Where ssh runs at all, the user's own choice keeps trust on first use.
        if ssh_config(&target.ssh_args, "box").is_some() {
            assert!(chosen
                .iter()
                .any(|a| a == "StrictHostKeyChecking=accept-new"));
        }
        // An inline port is the user's choice too.
        let inline = SshExecTarget::resolved("box:2222", "true", Vec::new());
        assert!(inline.accept_new_host_keys);
        assert_eq!(inline.ssh_args, ["-p", "2222"]);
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
        let out =
            "user me\nhostname mac.local\nport 22\nproxycommand none\nstricthostkeychecking ask\n";
        assert_eq!(
            SshConfigView::parse(out),
            Some(SshConfigView {
                hostname: "mac.local".into(),
                port: 22,
                explicit_port: false,
                proxied: false,
            })
        );
        let jumped = "hostname 10.0.0.2\nport 22\nproxyjump bastion\n";
        assert!(SshConfigView::parse(jumped).unwrap().proxied);
        assert_eq!(SshConfigView::parse("port 22\n"), None);
        assert_eq!(SshConfigView::parse("hostname h\nport x\n"), None);
    }

    fn view(port: u16, proxied: bool) -> SshConfigView {
        SshConfigView {
            hostname: "mac".into(),
            port,
            explicit_port: false,
            proxied,
        }
    }

    fn fake(p22: PortState, p2222: PortState) -> impl Fn(&str, u16) -> PortState {
        move |host, port| {
            assert_eq!(host, "mac");
            match port {
                22 => p22,
                2222 => p2222,
                _ => panic!("probed port {port}"),
            }
        }
    }

    #[test]
    fn falls_back_to_2222_only_when_22_refuses_and_2222_answers() {
        use PortState::*;
        assert_eq!(
            fallback_port(&view(22, false), fake(Refused, Open)),
            Some(2222)
        );
        assert_eq!(fallback_port(&view(22, false), fake(Open, Open)), None);
        assert_eq!(fallback_port(&view(22, false), fake(Unknown, Open)), None);
        assert_eq!(
            fallback_port(&view(22, false), fake(Refused, Refused)),
            None
        );
        assert_eq!(
            fallback_port(&view(22, false), fake(Refused, Unknown)),
            None
        );
    }

    #[test]
    fn configured_ports_and_proxies_are_never_probed() {
        let never = |_: &str, _: u16| -> PortState { panic!("must not probe") };
        assert_eq!(fallback_port(&view(2200, false), never), None);
        assert_eq!(fallback_port(&view(22, true), never), None);
        let explicit_22 = SshConfigView {
            explicit_port: true,
            ..view(22, false)
        };
        assert_eq!(fallback_port(&explicit_22, never), None);
    }

    #[test]
    fn explicit_port_22_in_config_is_detected() {
        let cfg = "\
Host test22
  HostName 127.0.0.1
  Port 22
Host testdef
  HostName 127.0.0.1
  # Port 22
Host *
  ServerAliveInterval 60
";
        let read = |p: &Path| (p == Path::new("/tmp/ssh_config")).then(|| cfg.to_owned());
        let stderr_22 = "\
debug1: Reading configuration data /tmp/ssh_config
debug1: /tmp/ssh_config line 1: Applying options for test22
debug1: /tmp/ssh_config line 7: Applying options for *
";
        assert!(config_sets_port(stderr_22, read));

        let stderr_def = "\
debug1: Reading configuration data /tmp/ssh_config
debug1: /tmp/ssh_config line 4: Applying options for testdef
debug1: /tmp/ssh_config line 7: Applying options for *
";
        assert!(!config_sets_port(stderr_def, read));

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
        // A just-released port has nothing listening on it, unless a test
        // running in parallel took it in the meantime: try a few ports.
        let refused = (0..10).any(|_| {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .unwrap();
            probe_addrs(&[port], PORT_PROBE_TIMEOUT) == PortState::Refused
                && probe_port("127.0.0.1", port.port()) == PortState::Refused
        });
        assert!(refused, "no released port was refused");
    }
}
