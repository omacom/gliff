//! Spawn `gliff-server --stdio` over ssh and expose its stdio as a stream.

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
/// asks for low-latency queuing, and unknown host keys are accepted unless
/// ssh config says otherwise. stderr is inherited so server logs reach the
/// client's terminal.
pub fn spawn_ssh(target: &SshTarget) -> std::io::Result<SshStream> {
    let mut cmd = ssh_command(target);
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

fn ssh_command(target: &SshTarget) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-T")
        .arg("-o")
        .arg("Compression=no")
        .arg("-o")
        .arg("IPQoS=lowdelay")
        .args(&target.ssh_args);
    // No terminal to answer the host-key prompt: trust a host on first
    // connect, as typing "yes" would. A changed key still fails. Only when
    // the user's ssh config leaves the default, since -o would override it.
    if host_key_checking_is_default(&target.host, &target.ssh_args) {
        cmd.arg("-o").arg("StrictHostKeyChecking=accept-new");
    }
    cmd.arg("--")
        .arg(&target.host)
        .arg(&target.server_bin)
        .arg("--stdio")
        .args(&target.server_args);
    cmd
}

/// Build the `ssh -G` probe command used to inspect effective SSH options
/// for `host`.
pub fn host_key_probe_command(host: &str, ssh_args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-G")
        .args(ssh_args)
        .arg("--")
        .arg(host)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd
}

/// Whether `ssh -G` stdout reports the default `StrictHostKeyChecking ask`
/// policy, i.e. neither ssh config nor `ssh_args` overrode it.
pub fn host_key_checking_is_default_output(stdout: &[u8]) -> bool {
    String::from_utf8_lossy(stdout)
        .lines()
        .any(|l| l == "stricthostkeychecking ask")
}

/// Whether ssh's effective StrictHostKeyChecking for this host is the default
/// `ask`, i.e. neither ssh config nor `ssh_args` set it.
pub fn host_key_checking_is_default(host: &str, ssh_args: &[String]) -> bool {
    let Ok(out) = host_key_probe_command(host, ssh_args).output() else {
        return false;
    };
    host_key_checking_is_default_output(&out.stdout)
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
    fn host_key_probe_command_guards_host_and_parses_policy() {
        let cmd = host_key_probe_command("-oProxyCommand=evil", &["-F".into(), "/dev/null".into()]);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        let host = args
            .iter()
            .position(|a| a == "-oProxyCommand=evil")
            .unwrap();
        assert_eq!(args[host - 1], "--");

        assert!(host_key_checking_is_default_output(
            b"user alice\nstricthostkeychecking ask\n"
        ));
        assert!(!host_key_checking_is_default_output(
            b"stricthostkeychecking accept-new\n"
        ));
        assert!(!host_key_checking_is_default_output(
            b"stricthostkeychecking yes\n"
        ));
        assert!(!host_key_checking_is_default_output(
            b"stricthostkeychecking no\n"
        ));
        assert!(!host_key_checking_is_default_output(b""));
    }
}
