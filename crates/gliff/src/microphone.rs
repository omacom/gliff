//! Optional microphone capture for the foreground SSH session. No recording
//! is written to disk; dropping the handle ends the capture and SSH stream.
use anyhow::{bail, Context, Result};
use gliff_transport::{spawn_microphone_ssh, SshStream, SshTarget};
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

const CONNECTING: u8 = 0;
const SHARING: u8 = 1;
const FAILED: u8 = 2;
const STOPPED: u8 = 3;

pub struct Microphone {
    pub host: String,
    state: Arc<AtomicU8>,
    stop: Option<oneshot::Sender<()>>,
}

impl Microphone {
    pub fn start(target: SshTarget, source: Option<String>) -> Self {
        let host = target.host.clone();
        let state = Arc::new(AtomicU8::new(CONNECTING));
        let (stop, stopped) = oneshot::channel();
        let worker_state = state.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                rt.block_on(forward(target, source, stopped, &worker_state))
            })();
            let status = match result {
                Ok(()) => STOPPED,
                Err(error) => {
                    tracing::warn!(%error, "microphone forwarding failed");
                    FAILED
                }
            };
            worker_state.store(status, Ordering::Relaxed);
        });
        Self {
            host,
            state,
            stop: Some(stop),
        }
    }

    pub fn stop(&mut self) {
        self.stop.take();
    }

    pub fn is_stopping(&self) -> bool {
        self.stop.is_none()
    }

    pub fn ended(&self) -> bool {
        matches!(self.state.load(Ordering::Relaxed), FAILED | STOPPED)
    }

    pub fn label(&self) -> &'static str {
        if self.is_stopping() {
            return "Stopping microphone…";
        }
        match self.state.load(Ordering::Relaxed) {
            SHARING => "Microphone sharing",
            FAILED => "Microphone unavailable",
            _ => "Connecting microphone…",
        }
    }
}

async fn forward(
    target: SshTarget,
    source: Option<String>,
    stopped: oneshot::Receiver<()>,
    state: &AtomicU8,
) -> Result<()> {
    let ssh = spawn_microphone_ssh(&target).context("open microphone SSH channel")?;
    forward_channel(ssh, source, stopped, state).await
}

async fn forward_channel(
    mut ssh: SshStream,
    source: Option<String>,
    stopped: oneshot::Receiver<()>,
    state: &AtomicU8,
) -> Result<()> {
    let result = share(&mut ssh, source, stopped, state).await;
    // Even a cancelled handshake must wait for the receiver's lease to be
    // released before the UI can start a replacement channel.
    drop(ssh.stdin);
    match tokio::time::timeout(Duration::from_secs(5), ssh.child.wait()).await {
        Ok(wait) => result.and(wait.context("wait for microphone receiver").map(|_| ())),
        Err(_) => {
            let _ = ssh.child.kill().await;
            result.and(Err(anyhow::anyhow!(
                "microphone receiver shutdown timed out"
            )))
        }
    }
}

async fn share(
    ssh: &mut SshStream,
    source: Option<String>,
    mut stopped: oneshot::Receiver<()>,
    state: &AtomicU8,
) -> Result<()> {
    let mut ready = [0; 6];
    tokio::select! {
        _ = &mut stopped => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(10), ssh.stdout.read_exact(&mut ready)) => {
            result.context("microphone handshake timed out")??;
        }
    }
    if &ready != b"READY\n" {
        bail!("remote server does not support microphone forwarding");
    }
    let source = if let Some(source) = source {
        source
    } else {
        let mut query = tokio::process::Command::new("pactl");
        query.arg("get-default-source").kill_on_drop(true);
        let output = tokio::select! {
            _ = &mut stopped => return Ok(()),
            result = tokio::time::timeout(Duration::from_secs(3), query.output()) => {
                result.context("local microphone query timed out")?.context("find local microphone")?
            }
        };
        if !output.status.success() {
            bail!("no local microphone");
        }
        String::from_utf8(output.stdout)?.trim().to_owned()
    };
    if !is_microphone_source(&source) {
        bail!("no microphone selected; refusing to capture a speaker monitor");
    }
    let mut capture = tokio::process::Command::new("parec")
        .args([
            "--device",
            &source,
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            "--latency-msec=50",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start microphone capture")?;
    let mut audio = capture.stdout.take().context("capture stdout")?;
    state.store(SHARING, Ordering::Relaxed);
    let result = tokio::select! {
        _ = &mut stopped => Ok(()),
        result = tokio::io::copy(&mut audio, &mut ssh.stdin) => {
            match result {
                Ok(_) => Err(anyhow::anyhow!("microphone capture ended")),
                Err(error) => Err(error).context("forward microphone data"),
            }
        }
    };
    drop(capture);
    result
}

fn is_microphone_source(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('@') && !name.ends_with(".monitor")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_handshake_waits_for_receiver_cleanup() {
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "cat >/dev/null; sleep 0.2"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let ssh = SshStream {
            stdin: child.stdin.take().unwrap(),
            stdout: child.stdout.take().unwrap(),
            child,
        };
        let (stop, stopped) = oneshot::channel();
        drop(stop);
        let start = std::time::Instant::now();
        forward_channel(ssh, None, stopped, &AtomicU8::new(CONNECTING))
            .await
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn capture_requires_a_named_non_monitor_source() {
        assert!(is_microphone_source("alsa_input.usb-microphone"));
        for source in [
            "",
            "alsa_output.speaker.monitor",
            "@DEFAULT_MONITOR@",
            "@DEFAULT_SOURCE@",
        ] {
            assert!(!is_microphone_source(source), "{source}");
        }
    }
}
