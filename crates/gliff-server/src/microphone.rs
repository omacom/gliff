//! The optional microphone channel owns a virtual PulseAudio-compatible
//! source for the lifetime of its authenticated SSH stream.
use anyhow::{bail, Context, Result};
use nix::fcntl::{Flock, FlockArg};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{signal, SignalKind};

const PRIME_BYTES: u64 = 28_800; // 300 ms of 48 kHz, mono s16le PCM.

fn pulse(runtime: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("pactl")
        .env("XDG_RUNTIME_DIR", runtime)
        .args(args)
        .output()
        .context("run pactl")?;
    if !output.status.success() {
        bail!(
            "pactl {}: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct Source {
    name: String,
    sink: String,
    previous: String,
    runtime: PathBuf,
    sink_module: Option<String>,
    source_module: Option<String>,
    _lock: Flock<File>,
}

impl Source {
    fn create() -> Result<Self> {
        let runtime = hypr_ipc::runtime_dir()?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(runtime.join("gliff-microphone.lock"))?;
        let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
            anyhow::anyhow!("another microphone session is active: {error}")
        })?;
        let pid = std::process::id();
        let mut source = Self {
            name: format!("gliff_mic_{pid}"),
            sink: format!("gliff_mic_transport_{pid}"),
            previous: pulse(&runtime, &["get-default-source"])
                .context("read previous default input")?,
            runtime,
            sink_module: None,
            source_module: None,
            _lock: lock,
        };
        source.sink_module = Some(pulse(
            &source.runtime,
            &[
                "load-module",
                "module-null-sink",
                &format!("sink_name={}", source.sink),
                "rate=48000",
                "channels=1",
                "channel_map=mono",
                "sink_properties=device.description=Gliff_Mic_Transport",
            ],
        )?);
        source.source_module = Some(pulse(
            &source.runtime,
            &[
                "load-module",
                "module-remap-source",
                &format!("master={}.monitor", source.sink),
                &format!("source_name={}", source.name),
                "channels=1",
                "channel_map=mono",
                "source_properties=device.description=Gliff_Virtual_Microphone",
            ],
        )?);
        pulse(&source.runtime, &["set-default-source", &source.name])?;
        Ok(source)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // Do not override a source explicitly selected while sharing.
        if pulse(&self.runtime, &["get-default-source"])
            .as_deref()
            .ok()
            == Some(&self.name)
        {
            if let Err(error) = pulse(&self.runtime, &["set-default-source", &self.previous]) {
                tracing::warn!(%error, "failed to restore previous microphone");
            }
        }
        for module in [&self.source_module, &self.sink_module]
            .into_iter()
            .flatten()
        {
            if let Err(error) = pulse(&self.runtime, &["unload-module", module]) {
                tracing::warn!(%error, "failed to remove microphone module");
            }
        }
    }
}

pub fn run() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let source = Source::create()?;
        println!("READY");
        std::io::stdout().flush()?;
        tokio::select! {
            result = receive(&source.runtime, &source.sink) => result,
            _ = hangup.recv() => Ok(()),
            _ = terminate.recv() => Ok(()),
            _ = interrupt.recv() => Ok(()),
        }
    });
    // Tokio's stdin reader can still be blocked if a signal interrupted it.
    runtime.shutdown_background();
    result
}

async fn receive(runtime: &Path, sink: &str) -> Result<()> {
    let mut input = tokio::io::stdin();
    let mut prime = Vec::with_capacity(PRIME_BYTES as usize);
    (&mut input)
        .take(PRIME_BYTES)
        .read_to_end(&mut prime)
        .await?;
    if prime.is_empty() {
        return Ok(());
    }
    let mut play = tokio::process::Command::new("pacat")
        .env("XDG_RUNTIME_DIR", runtime)
        .args([
            "--playback",
            "--device",
            sink,
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            "--latency-msec=200",
            "--client-name=Gliff-Mic",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("run pacat")?;
    let mut audio = play.stdin.take().context("pacat stdin")?;
    let transfer = async {
        audio.write_all(&prime).await?;
        tokio::io::copy(&mut input, &mut audio).await?;
        drop(audio);
        Ok::<_, std::io::Error>(())
    };
    tokio::select! {
        biased;
        result = transfer => {
            result?;
            if !play.wait().await?.success() {
                bail!("audio playback exited unsuccessfully");
            }
            Ok(())
        }
        status = play.wait() => {
            bail!("audio playback exited before input ended: {}", status?);
        }
    }
}
