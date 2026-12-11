//! gliff-server: captures a Hyprland output, encodes it as Dual420 4:4:4, and
//! serves it to one client over the gliff protocol. `--stdio` (spawned by ssh)
//! or `--listen` (dev, localhost). The `--cua-*` flags serve computer use
//! instead (see `cua`).

#![forbid(unsafe_code)]

mod clipboard;
mod cua;
mod notify;
mod rate;
mod session;
mod writer;

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::builder::TypedValueParser;
use clap::{ArgGroup, Parser};
use gliff_cua::PermissionMode;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::signal::unix::{signal, SignalKind};

use hypr_wl::Target;

#[derive(Parser)]
#[command(
    name = "gliff-server",
    version,
    about = "Serve a Hyprland session over the gliff protocol"
)]
#[command(group(
    ArgGroup::new("cua")
        .args(["cua_status", "cua_install", "cua_mcp", "cua_stop", "cua_enable", "cua_disable"])
        .conflicts_with_all(["stdio", "listen"])
))]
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
    /// Print the computer-use (CUA) status as one line of JSON and exit.
    #[arg(long, help_heading = "Computer use")]
    cua_status: bool,
    /// Download and install the checksum-verified cua-driver. Over ssh this
    /// is refused while the host has computer use turned off
    /// (--cua-disable); at the host it always works.
    #[arg(long, help_heading = "Computer use")]
    cua_install: bool,
    /// cua-driver release to install: a version such as 0.73.7, or `latest`
    /// for the newest stable release (default: the release gliff was tested
    /// with).
    #[arg(
        long,
        requires = "cua_install",
        conflicts_with_all = ["cua_status", "cua_mcp", "cua_stop", "cua_enable", "cua_disable"],
        value_name = "VER",
        value_parser = parse_cua_version,
        help_heading = "Computer use"
    )]
    cua_version: Option<String>,
    /// Bridge an MCP session to cua-driver over stdin/stdout (spawned by
    /// `gliff mcp`). stdout carries only JSON-RPC.
    #[arg(long, help_heading = "Computer use")]
    cua_mcp: bool,
    /// Kill switch: cut every MCP session and stop every driver daemon of
    /// this user (one per session).
    #[arg(long, help_heading = "Computer use")]
    cua_stop: bool,
    /// Turn computer use back on for this host (it is on by default; saved in
    /// ~/.config/gliff/cua.json).
    #[arg(long, help_heading = "Computer use")]
    cua_enable: bool,
    /// Turn computer use off for this host and stop every session.
    #[arg(long, help_heading = "Computer use")]
    cua_disable: bool,
    /// Enable computer use for this process only, without saving it. Not
    /// accepted over ssh.
    #[arg(
        long,
        requires = "cua",
        conflicts_with = "cua_disable",
        help_heading = "Computer use"
    )]
    allow_cua: bool,
    /// cua-driver permission mode. Saved with --cua-enable; otherwise
    /// applies to this process only, and is not accepted over ssh.
    #[arg(long, value_name = "MODE", requires = "cua",
          conflicts_with_all = ["cua_disable", "cua_stop"],
          value_parser = clap::builder::PossibleValuesParser::new(["standard", "unrestricted"])
              .map(|s| s.parse::<PermissionMode>().expect("a listed mode")),
          help_heading = "Computer use")]
    cua_permission_mode: Option<PermissionMode>,
}

impl Cli {
    /// The computer-use request, when a `--cua-*` action was given.
    fn cua_request(&self) -> Option<cua::Request> {
        let action = if self.cua_status {
            cua::Action::Status
        } else if self.cua_install {
            cua::Action::Install {
                version: self.cua_version.clone(),
            }
        } else if self.cua_mcp {
            cua::Action::Mcp
        } else if self.cua_stop {
            cua::Action::Stop
        } else if self.cua_enable {
            cua::Action::Enable
        } else if self.cua_disable {
            cua::Action::Disable
        } else {
            return None;
        };
        Some(cua::Request {
            action,
            allow: self.allow_cua,
            mode: self.cua_permission_mode,
            instance: self.instance.clone(),
        })
    }
}

fn parse_cua_version(v: &str) -> Result<String, String> {
    if gliff_cua::is_valid_version(v) {
        Ok(v.to_owned())
    } else {
        Err("expected 1-64 characters from [0-9A-Za-z._-], not starting with - or .".into())
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // In --stdio mode stdout IS the protocol: all logs go to stderr.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    if let Some(req) = cli.cua_request() {
        let code = cua::run(req)?;
        std::process::exit(i32::try_from(code).unwrap_or(1));
    }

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
            let rd = tokio::io::stdin();
            let wr = tokio::io::stdout();
            serve(rd, wr, cfg).await
        }
    });
    drop(local);
    // The stdin read blocks a thread that cannot be cancelled, so dropping
    // the runtime would wait until the client closes the pipe.
    rt.shutdown_timeout(Duration::from_millis(100));
    result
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

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("gliff-server").chain(args.iter().copied()))
    }

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn session_invocations_have_no_cua_request() {
        for args in [
            &["--stdio"][..],
            &["--stdio", "--headless"],
            &["--stdio", "--output", "DP-1"],
            &["--listen", "127.0.0.1:9000"],
            &[],
        ] {
            assert!(parse(args).unwrap().cua_request().is_none(), "{args:?}");
        }
    }

    #[test]
    fn cua_flags_select_one_action() {
        let action = |args: &[&str]| parse(args).unwrap().cua_request().unwrap().action;
        assert_eq!(action(&["--cua-status"]), cua::Action::Status);
        assert_eq!(action(&["--cua-mcp"]), cua::Action::Mcp);
        assert_eq!(action(&["--cua-stop"]), cua::Action::Stop);
        assert_eq!(action(&["--cua-enable"]), cua::Action::Enable);
        assert_eq!(action(&["--cua-disable"]), cua::Action::Disable);
        assert_eq!(
            action(&["--cua-install"]),
            cua::Action::Install { version: None }
        );
        assert_eq!(
            action(&["--cua-install", "--cua-version", "0.73.7"]),
            cua::Action::Install {
                version: Some("0.73.7".into())
            }
        );
        let req = parse(&[
            "--cua-mcp",
            "--allow-cua",
            "--cua-permission-mode",
            "unrestricted",
        ])
        .unwrap()
        .cua_request()
        .unwrap();
        assert!(req.allow);
        assert_eq!(req.mode, Some(PermissionMode::Unrestricted));
        let req = parse(&["--cua-enable", "--cua-permission-mode", "standard"])
            .unwrap()
            .cua_request()
            .unwrap();
        assert_eq!(req.mode, Some(PermissionMode::Standard));
    }

    #[test]
    fn cua_flags_reject_bad_combinations() {
        for args in [
            &["--cua-status", "--cua-mcp"][..],
            &["--cua-enable", "--cua-disable"],
            &["--cua-mcp", "--stdio"],
            &["--cua-status", "--listen", "127.0.0.1:9000"],
            &["--cua-version", "0.73.7"],
            &["--cua-status", "--cua-version", "0.73.7"],
            &["--cua-install", "--cua-version", "1.0;reboot"],
            &["--allow-cua"],
            &["--cua-permission-mode", "standard"],
            &["--cua-mcp", "--cua-permission-mode", "root"],
            &["--cua-disable", "--allow-cua"],
            &["--cua-stop", "--cua-permission-mode", "standard"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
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
