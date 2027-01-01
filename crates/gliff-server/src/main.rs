//! gliff-server: captures a Hyprland output, encodes it as Dual420 4:4:4, and
//! serves it to one client over the gliff protocol. `--stdio` (spawned by ssh)
//! or `--listen` (dev, localhost).

#![forbid(unsafe_code)]

mod clipboard;
mod notify;
mod rate;
mod session;
mod writer;

use std::future::Future;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use rustix::fs::{fstat, FileType};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::unix::pipe;
use tokio::net::TcpListener;
use tokio::signal::unix::{signal, SignalKind};

use hypr_wl::Target;

#[derive(Parser)]
#[command(
    name = "gliff-server",
    version,
    about = "Serve a Hyprland session over the gliff protocol"
)]
struct Cli {
    /// Serve over stdin/stdout (spawned by ssh). stdout carries the protocol.
    #[arg(long, conflicts_with = "listen")]
    stdio: bool,
    /// Dev only: listen on a TCP address (no auth; localhost).
    #[arg(long)]
    listen: Option<String>,
    /// Allow an unauthenticated development listener on non-loopback addresses.
    #[arg(long, requires = "listen")]
    allow_remote: bool,
    /// Mirror an existing output: a name like `DP-1`, or `auto` for the
    /// focused one (the default; falls back to a headless output when no
    /// monitor is available).
    #[arg(long, conflicts_with = "headless")]
    output: Option<String>,
    /// Create a dedicated headless output sized and scaled to the client
    /// window instead of mirroring.
    #[arg(long)]
    headless: bool,
    /// Hyprland instance signature (default: newest).
    #[arg(long)]
    instance: Option<String>,
    /// DRM render node for Vulkan and GBM.
    #[arg(long)]
    render_node: Option<PathBuf>,
    /// Single 4:2:0 stream instead of 4:4:4 (lower bandwidth).
    #[arg(long)]
    low_bandwidth: bool,
    /// Maximum bitrate in bits per second (default: derived from size). The
    /// server adapts below it when the link shows queueing.
    #[arg(long)]
    bitrate: Option<u32>,
    /// Video pipeline: `gpu` (Vulkan compute + VA-API, falling back to the
    /// CPU when unavailable) or `cpu` (force OpenH264 on the CPU). Overrides
    /// the GLIFF_VIDEO environment variable.
    #[arg(long, value_parser = ["gpu", "cpu"])]
    video: Option<String>,
    /// Keep dual-stream 4:4:4 colour on the CPU pipeline, which defaults to
    /// a single 4:2:0 stream to halve the encode work.
    #[arg(long)]
    full_chroma: bool,
    /// Capture buffers: `auto` (dmabufs, falling back to wl_shm when the
    /// compositor offers no dmabuf or the render node cannot allocate),
    /// `dmabuf` (never wl_shm) or `shm` (the compositor reads each frame back
    /// into wl_shm; for a dmabuf that allocates but is never filled, such as
    /// a VM's virtio-gpu, and takes the CPU video pipeline). Overrides the
    /// GLIFF_CAPTURE environment variable.
    #[arg(long, value_parser = ["auto", "dmabuf", "shm"])]
    capture: Option<String>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // In --stdio mode stdout IS the protocol: all logs go to stderr.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    if cli.stdio {
        assert_stdout_is_free()?;
    }

    let target = Target {
        display: None,
        instance: cli.instance.clone(),
    };
    let render_node = hypr_capture::render_node_for_target(cli.render_node.as_deref(), &target);
    let cfg = session::Config {
        target,
        output: if cli.headless {
            None
        } else {
            Some(cli.output.clone().unwrap_or_else(|| "auto".into()))
        },
        render_node,
        low_bandwidth: cli.low_bandwidth,
        bitrate: cli.bitrate,
        video: gliff_sw::VideoMode::resolve(cli.video.as_deref()),
        full_chroma: cli.full_chroma,
        capture: hypr_capture::CaptureMode::resolve(cli.capture.as_deref()),
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    let result = local.block_on(&rt, async move {
        if let Some(addr) = cli.listen {
            let addresses: Vec<_> = tokio::net::lookup_host(&addr).await?.collect();
            validate_listen_addresses(&addresses, cli.allow_remote)?;
            let listener = TcpListener::bind(addresses.as_slice())
                .await
                .with_context(|| format!("bind {addr}"))?;
            tracing::info!(%addr, "listening (dev mode, no auth)");
            let (stream, peer) = listener.accept().await?;
            tracing::info!(%peer, "client connected");
            stream.set_nodelay(true)?;
            let (rd, wr) = tokio::io::split(stream);
            serve(rd, wr, cfg).await
        } else {
            let pipes = async_pipes(std::io::stdin().as_fd(), std::io::stdout().as_fd())
                .context("open stdin and stdout")?;
            match pipes {
                Some((rd, wr)) => serve(rd, wr, cfg).await,
                None => serve(tokio::io::stdin(), tokio::io::stdout(), cfg).await,
            }
        }
    });
    drop(local);
    // A stdin that is not a pipe is read on a thread that cannot be
    // cancelled, so dropping the runtime would wait until it closes.
    rt.shutdown_timeout(Duration::from_millis(100));
    result
}

/// Stdin and stdout as pipes the runtime polls itself, which is what sshd
/// gives us. Tokio's own stdin and stdout hand every read and write to a
/// thread pool. None, with both left untouched, unless both are pipes.
fn async_pipes(
    stdin: BorrowedFd,
    stdout: BorrowedFd,
) -> std::io::Result<Option<(pipe::Receiver, pipe::Sender)>> {
    for fd in [stdin, stdout] {
        if !FileType::from_raw_mode(fstat(fd)?.st_mode).is_fifo() {
            return Ok(None);
        }
    }
    Ok(Some((
        pipe::Receiver::from_owned_fd(stdin.try_clone_to_owned()?)?,
        pipe::Sender::from_owned_fd(stdout.try_clone_to_owned()?)?,
    )))
}

async fn serve<R, W>(rd: R, wr: W, cfg: session::Config) -> Result<()>
where
    R: AsyncRead + Unpin + 'static,
    W: AsyncWrite + Unpin + 'static,
{
    let shutdown = shutdown_signal().context("listen for SIGTERM and SIGINT")?;
    match session::run(rd, wr, cfg, shutdown).await {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::error!(error = %e, "session ended with error");
            Err(e)
        }
    }
}

/// Resolves on the first SIGTERM or SIGINT. The handlers are installed here,
/// so a signal that arrives while the session is still setting up is kept,
/// and they replace the default exit for the rest of the process.
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// In --stdio mode nothing else may hold fd 1, or it would corrupt the wire.
fn assert_stdout_is_free() -> Result<()> {
    // A best-effort check: stdout must be a pipe or socket, not a tty.
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        anyhow::bail!("--stdio requires stdout to be a pipe (it is a terminal)");
    }
    Ok(())
}

fn validate_listen_addresses(addresses: &[std::net::SocketAddr], allow_remote: bool) -> Result<()> {
    anyhow::ensure!(
        !addresses.is_empty(),
        "listen address resolved to no addresses"
    );
    anyhow::ensure!(allow_remote || addresses.iter().all(|a| a.ip().is_loopback()),
        "unauthenticated --listen requires a loopback address; use --allow-remote to expose the desktop to the network");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn stdio_pipes_carry_more_than_a_pipe_holds_and_see_the_end() {
        let (our_in, their_out) = std::io::pipe().unwrap();
        let (their_in, our_out) = std::io::pipe().unwrap();
        let (mut rd, mut wr) = async_pipes(our_in.as_fd(), our_out.as_fd())
            .unwrap()
            .unwrap();
        drop((our_in, our_out));
        // The peer echoes with blocking calls until we close our end.
        let peer = std::thread::spawn(move || {
            let (mut from, mut to) = (their_in, their_out);
            std::io::copy(&mut from, &mut to).unwrap()
        });
        let sent: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let expected = sent.clone();
        let write = async move { wr.write_all(&sent).await.map(|()| drop(wr)) };
        let mut got = Vec::new();
        let (written, read) = tokio::join!(write, rd.read_to_end(&mut got));
        written.unwrap();
        read.unwrap();
        assert_eq!(got, expected);
        assert_eq!(peer.join().unwrap(), expected.len() as u64);
    }

    #[tokio::test]
    async fn a_stdio_that_is_not_all_pipes_is_left_blocking() {
        use rustix::fs::{fcntl_getfl, OFlags};
        let (stdin, _peer) = std::io::pipe().unwrap();
        let stdout = std::fs::File::options()
            .write(true)
            .open("/dev/null")
            .unwrap();
        assert!(async_pipes(stdin.as_fd(), stdout.as_fd())
            .unwrap()
            .is_none());
        assert!(!fcntl_getfl(&stdin).unwrap().contains(OFlags::NONBLOCK));
    }

    #[test]
    fn development_listener_requires_loopback_or_explicit_opt_in() {
        for addr in ["0.0.0.0:9000", "[::]:9000", "192.168.1.2:9000"] {
            let addresses = [addr.parse().unwrap()];
            assert!(validate_listen_addresses(&addresses, false).is_err());
            assert!(validate_listen_addresses(&addresses, true).is_ok());
        }
        let local = [
            "127.0.0.1:9000".parse().unwrap(),
            "[::1]:9000".parse().unwrap(),
        ];
        assert!(validate_listen_addresses(&local, false).is_ok());
        assert!(
            validate_listen_addresses(&[local[0], "0.0.0.0:9000".parse().unwrap()], false).is_err()
        );
        assert!(validate_listen_addresses(&[], false).is_err());
    }
}
