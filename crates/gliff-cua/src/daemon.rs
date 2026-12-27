//! The host-owned driver daemon, the MCP bridge, and the kill switch.
//!
//! One [`CuaManager`] per server process owns a private `cua-driver serve
//! --embedded` daemon on an endpoint of its own (`p-<pid>.sock` in a private
//! directory on Unix, an unguessable `\\.\pipe\gliff-cua-<pid>-<nonce>` on
//! Windows) and bridges each `--cua-mcp` session to its own `cua-driver mcp
//! --embedded` proxy. It never adopts a daemon it did not start.
//! [`CuaManager::stop`] (or disabling CUA) cuts every bridge at once, and
//! each bridge re-reads the config every second, so turning computer use off
//! or changing the mode from another process cuts it too. On Windows the
//! live daemon's pipe is recorded in `.cua-endpoint` next to `cua.json`, so
//! another process can stop it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{watch, Mutex};
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::config::{
    create_private_dir, ensure_private_dir, write_atomic, CuaConfig, CuaPaths, PermissionMode,
    DEFAULT_CUA_DRIVER_VERSION,
};
use crate::download::{
    install_driver, is_pinned_version, resolve_driver_binary_with_trust, verify_managed_driver,
};
use crate::protocol::{
    CuaCommand, CuaErrorResponse, CuaInstallResult, CuaStatus, CuaStopResult, EXIT_DISABLED,
    EXIT_ERROR, EXIT_NOT_INSTALLED, EXIT_OK, EXIT_STOPPED,
};

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const READY_POLL: Duration = Duration::from_millis(50);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the proxy may keep answering after the client closed its input.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const DISCONNECT_WAIT: Duration = Duration::from_secs(2);
/// How long a client that stopped reading may hold up the end of its session.
const CLIENT_FLUSH_WAIT: Duration = Duration::from_millis(500);
/// How long a proxy that closed its stdout gets to report its exit status.
const PROXY_EXIT_WAIT: Duration = Duration::from_secs(1);
const STDERR_TAIL: usize = 20;
/// The line-delimited JSON request that asks a cua-driver daemon to exit.
const SHUTDOWN_REQUEST: &[u8] = b"{\"method\":\"shutdown\"}\n";
/// How long an owned daemon gets to exit after a shutdown request (so its
/// helpers, such as `cua-driver-uia.exe` and the cursor overlay, clean up)
/// before it is killed.
const GRACEFUL_STOP: Duration = Duration::from_millis(500);
/// How often a running MCP bridge re-reads the config, so turning computer
/// use off (or changing the mode) from another process cuts it.
const CONFIG_WATCH: Duration = Duration::from_secs(1);
/// On Windows, the file in the config directory naming the live daemon's
/// private pipe, so another process (`gliff-win --disable-cua`) can stop it.
const ENDPOINT_RECORD: &str = ".cua-endpoint";
/// Cross-process lock file inside `bin/` serializing driver installs and
/// daemon spawns across separate server processes.
const INSTALL_LOCK_FILE: &str = "cua-install.lock";
/// Cross-process stop generation file so `--cua-stop` aborts daemons that are
/// still starting up and have not opened their socket yet.
const STOP_GEN_FILE: &str = "cua-stop-gen";
/// How long an install or daemon startup waits for another process's install
/// lock before giving up.
const INSTALL_LOCK_WAIT: Duration = Duration::from_secs(60);
/// How long a settings change waits for another process's change to finish.
const CONFIG_LOCK_WAIT: Duration = Duration::from_secs(5);
/// Every daemon pipe this crate creates starts with this.
const PIPE_PREFIX: &str = r"\\.\pipe\gliff-cua-";

/// What the embedding server knows about its host.
///
/// Build it with [`HostOptions::new`] and change the fields you need; new
/// fields get defaults there, so struct-update construction keeps working.
#[derive(Debug, Clone)]
pub struct HostOptions {
    pub paths: CuaPaths,
    /// Bundle id the daemon reports, so macOS TCC grants follow the host app.
    /// The config file's `host_bundle_id` takes precedence.
    pub host_bundle_id: Option<String>,
    /// Extra environment for the daemon, such as the compositor session
    /// variables a server spawned by sshd does not inherit.
    pub extra_env: Vec<(String, String)>,
    /// Forces `enabled` regardless of the config file (a CLI flag).
    pub override_enabled: Option<bool>,
    /// Forces the permission mode regardless of the config file.
    pub override_mode: Option<PermissionMode>,
    /// The server runs with more privileges than the users who can write to
    /// its config or `PATH` (the gliff-win service runs as SYSTEM): the
    /// driver is only taken from the managed install or from next to the
    /// server's executable (see [`resolve_driver_binary_with_trust`]), a
    /// managed driver only runs if it matches the install's SHA-256 manifest
    /// (see [`verify_managed_driver`]), and remote installs are limited to
    /// the pinned [`DEFAULT_CUA_DRIVER_VERSION`]. Default `false`.
    pub privileged_host: bool,
    /// Several server processes run CUA side by side, one per ssh connection
    /// (`gliff-server` on Linux). Each still owns only its own daemon, so one
    /// session ending never touches another; [`CuaManager::stop`] also asks
    /// every peer daemon in [`CuaPaths::endpoint_dir`] to shut down, and
    /// [`CuaManager::status`] counts them. Default `false`.
    pub per_process_endpoint: bool,
    /// Stop the daemon as soon as the last MCP session ends, so no idle
    /// daemon keeps the host's screen and input grants. Default `true`.
    pub stop_when_idle: bool,
}

impl HostOptions {
    pub fn new(paths: CuaPaths) -> Self {
        Self {
            paths,
            host_bundle_id: None,
            extra_env: Vec::new(),
            override_enabled: None,
            override_mode: None,
            privileged_host: false,
            per_process_endpoint: false,
            stop_when_idle: true,
        }
    }
}

/// Refusals with a stable code and exit status of their own.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CuaError {
    #[error(
        "computer use is disabled on this host; the host owner must enable it in the gliff \
         settings or in {}",
        config.display()
    )]
    Disabled { config: PathBuf },
    #[error("cua-driver is not installed on this host; install it with --cua-install")]
    NotInstalled,
    #[error("computer use was stopped by the host")]
    Stopped,
}

impl CuaError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled { .. } => "disabled",
            Self::NotInstalled => "not_installed",
            Self::Stopped => "stopped",
        }
    }

    pub fn exit_code(&self) -> u32 {
        match self {
            Self::Disabled { .. } => EXIT_DISABLED,
            Self::NotInstalled => EXIT_NOT_INSTALLED,
            Self::Stopped => EXIT_STOPPED,
        }
    }
}

/// The exec exit status for a failed CUA operation.
pub fn exit_code_for(err: &anyhow::Error) -> u32 {
    err.downcast_ref::<CuaError>()
        .map_or(EXIT_ERROR, CuaError::exit_code)
}

/// The JSON a failed CUA command prints.
pub fn error_response(err: &anyhow::Error) -> CuaErrorResponse {
    CuaErrorResponse {
        ok: false,
        code: err
            .downcast_ref::<CuaError>()
            .map_or("error", CuaError::code)
            .to_owned(),
        error: format!("{err:#}"),
    }
}

struct Daemon {
    child: Child,
    mode: PermissionMode,
    /// The daemon's stdin, held open for its lifetime: with
    /// `CUA_DRIVER_PARENT_LIVENESS_STDIN` the driver exits when it closes,
    /// so the daemon never outlives this process, however it ends.
    _liveness_stdin: Option<ChildStdin>,
}

type Tail = Arc<StdMutex<VecDeque<String>>>;

struct Inner {
    opts: HostOptions,
    /// This process's own daemon endpoint.
    endpoint: PathBuf,
    daemon: Mutex<Option<Daemon>>,
    /// Serialises installs, so two never replace the driver at once.
    install_lock: Mutex<()>,
    /// Bumped by [`CuaManager::stop`]; every bridge and startup watches it.
    kill: watch::Sender<u64>,
    active: Arc<AtomicUsize>,
}

/// Shared CUA state for one server process. Cloning is cheap.
#[derive(Clone)]
pub struct CuaManager {
    inner: Arc<Inner>,
}

impl CuaManager {
    pub fn new(opts: HostOptions) -> Self {
        let endpoint = own_endpoint(&opts.paths);
        Self {
            inner: Arc::new(Inner {
                opts,
                endpoint,
                daemon: Mutex::new(None),
                install_lock: Mutex::new(()),
                kill: watch::channel(0).0,
                active: Arc::new(AtomicUsize::new(0)),
            }),
        }
    }

    pub fn options(&self) -> &HostOptions {
        &self.inner.opts
    }

    pub fn paths(&self) -> &CuaPaths {
        &self.inner.opts.paths
    }

    /// The endpoint this process's daemon listens on: `p-<pid>.sock` in
    /// [`CuaPaths::endpoint_dir`] on Unix, a pipe name with the pid and a
    /// random nonce on Windows.
    pub fn endpoint(&self) -> &Path {
        &self.inner.endpoint
    }

    /// The effective configuration: the config file as it is now, with the
    /// host's overrides applied. Re-read on every call, so a toggle in the
    /// tray or the file takes effect without restarting the server.
    pub fn config(&self) -> Result<CuaConfig> {
        CuaConfig::load(&self.paths().config_file).map(|cfg| self.apply_overrides(cfg))
    }

    /// Number of MCP sessions currently bridged (or starting) in this process.
    pub fn active_clients(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Persist the host setting. Disabling first stops the daemon and every
    /// session, whatever the config file holds, and replaces a config file
    /// that cannot be read with a disabled default one.
    pub async fn set_enabled(&self, enabled: bool) -> Result<CuaConfig> {
        if enabled {
            self.update_config(|cfg| cfg.enabled = true).await?;
            return self.config();
        }
        self.stop().await;
        {
            let _lock = self.lock_config().await?;
            let path = &self.paths().config_file;
            let cfg = match CuaConfig::load(path) {
                Ok(cfg) => CuaConfig {
                    enabled: false,
                    ..cfg
                },
                Err(e) => {
                    tracing::warn!("cua: replacing an unreadable config while disabling: {e:#}");
                    CuaConfig {
                        enabled: false,
                        ..CuaConfig::default()
                    }
                }
            };
            cfg.save(path)?;
        }
        // A session that started between the stop and the save is cut too.
        if self.active_clients() > 0 || self.inner.daemon.lock().await.is_some() {
            self.stop().await;
        }
        self.config()
    }

    /// Persist the permission mode. The driver fixes the mode for a daemon's
    /// lifetime, so when the mode changes every session is cut and the
    /// daemon stopped (see [`CuaManager::stop`]); the next session starts
    /// one in the new mode. No idle daemon is started for it.
    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<CuaConfig> {
        let before = self.update_config(|cfg| cfg.permission_mode = mode).await?;
        let before = self.apply_overrides(before).permission_mode;
        let cfg = self.config()?;
        let stale = self
            .inner
            .daemon
            .lock()
            .await
            .as_ref()
            .is_some_and(|d| d.mode != cfg.permission_mode);
        if stale || before != cfg.permission_mode {
            self.stop().await;
        }
        Ok(cfg)
    }

    pub async fn status(&self) -> CuaStatus {
        let mut notes = Vec::new();
        let config = self.config();
        let unreadable = config.is_err();
        // Sessions and remote installs refuse a config that cannot be read,
        // so it counts as disabled here, whatever the overrides say.
        let cfg = config.unwrap_or_else(|e| {
            notes.push(format!("computer use is off until this is fixed: {e:#}"));
            CuaConfig {
                enabled: false,
                ..self.apply_overrides(CuaConfig::default())
            }
        });
        let paths = self.paths();
        if let Some(bin) = cfg.driver_bin.as_deref().filter(|p| !p.is_file()) {
            notes.push(format!(
                "configured driver_bin {} does not exist",
                bin.display()
            ));
        }
        let driver = self.resolve_driver(&cfg);
        if let Some(bin) = cfg.driver_bin.as_deref() {
            if self.inner.opts.privileged_host && bin.is_file() && driver.as_deref() != Some(bin) {
                notes.push(format!(
                    "configured driver_bin {} is ignored: this host only runs a driver from {} \
                     or next to its own executable",
                    bin.display(),
                    paths
                        .managed_bin
                        .parent()
                        .unwrap_or(&paths.managed_bin)
                        .display()
                ));
            }
        }
        // A disabled host runs nothing, not even `cua-driver --version`,
        // and a privileged one nothing that fails its integrity check.
        let driver_version = match &driver {
            Some(path) if cfg.enabled => match self.check_driver(path) {
                Ok(()) => driver_version(path).await,
                Err(e) => {
                    notes.push(format!("{e:#}"));
                    None
                }
            },
            _ => None,
        };
        if !cfg.enabled && !unreadable {
            notes.push(
                CuaError::Disabled {
                    config: paths.config_file.clone(),
                }
                .to_string(),
            );
        }
        if driver.is_none() {
            notes.push(CuaError::NotInstalled.to_string());
        }
        if cfg.permission_mode == PermissionMode::Unrestricted {
            notes.push("unrestricted mode: cua-driver approvals are bypassed".into());
        }
        if cfg!(target_os = "macos") && cfg.enabled {
            notes
                .push("macOS asks for Accessibility and Screen Recording for the gliff app".into());
        }

        let own_running = endpoint_ready(self.endpoint()).await;
        let peers = self.live_peers().await;
        let recorded = self.live_recorded_peer().await;
        let socket_path = if own_running {
            self.endpoint()
        } else {
            peers
                .first()
                .or(recorded.as_ref())
                .map_or(self.endpoint(), PathBuf::as_path)
        };
        CuaStatus {
            enabled: cfg.enabled,
            installed: driver.is_some(),
            driver_path: driver.map(|p| p.display().to_string()),
            driver_version,
            running: own_running || !peers.is_empty() || recorded.is_some(),
            permission_mode: cfg.permission_mode,
            // Each peer is one session in another server process.
            active_clients: self.active_clients() + peers.len(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            socket_path: socket_path.display().to_string(),
            notes,
        }
    }

    /// Download and install the driver (see [`install_driver`]). This does not
    /// check the host setting, so the host's own UI can install before enabling.
    /// Installs are serialised, and the daemon is stopped first so the
    /// driver being replaced is not running (Windows cannot replace a
    /// running executable).
    pub async fn install(&self, version: Option<&str>) -> Result<CuaInstallResult> {
        let _installing = self.inner.install_lock.lock().await;
        let _cross_lock = acquire_install_lock(self.paths(), INSTALL_LOCK_WAIT, None).await?;
        self.stop().await;
        let paths = self.paths().clone();
        let version = version.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            install_driver(&paths, version.as_deref(), |msg| {
                tracing::info!("cua: {msg}")
            })
        })
        .await
        .context("install task panicked")?
    }

    /// Start this process's private daemon unless it is already running, and
    /// return the driver executable. [`CuaManager::stop`] aborts a startup.
    pub async fn ensure_daemon_running(&self) -> Result<PathBuf> {
        let mut kill = self.inner.kill.subscribe();
        kill.borrow_and_update();
        self.start_daemon(&mut kill)
            .await
            .map(|(driver, _, _)| driver)
    }

    /// Start (or reuse) the daemon; returns the driver, the mode the daemon
    /// runs in, and the cross-process stop generation observed before launch.
    async fn start_daemon(
        &self,
        kill: &mut watch::Receiver<u64>,
    ) -> Result<(PathBuf, PermissionMode, u64)> {
        let start_stop_gen = read_stop_generation(self.paths());
        let cfg = self.config()?;
        self.check_enabled(&cfg)?;
        let endpoint = self.endpoint();

        let mut daemon = self.inner.daemon.lock().await;
        if let Some(d) = daemon.as_mut() {
            if is_alive(&mut d.child)
                && d.mode == cfg.permission_mode
                && endpoint_ready(endpoint).await
            {
                let driver = self.resolve_driver(&cfg).ok_or(CuaError::NotInstalled)?;
                return Ok((driver, d.mode, start_stop_gen));
            }
        }
        // A dead daemon, or one in another mode, is replaced.
        if let Some(mut stale) = daemon.take() {
            shutdown_child(&mut stale.child, endpoint).await;
            wait_quiet(endpoint, Instant::now() + DISCONNECT_WAIT).await;
            self.forget_endpoint_record();
        }
        prepare_endpoint(endpoint).await?;

        // Coordinate with any concurrent `--cua-install` in another process so
        // we never verify or spawn half-replaced driver/helper/manifest files.
        let install_lock =
            acquire_install_lock(self.paths(), INSTALL_LOCK_WAIT, Some(kill)).await?;
        if read_stop_generation(self.paths()) != start_stop_gen {
            return Err(CuaError::Stopped.into());
        }
        let cfg = self.config()?;
        self.check_enabled(&cfg)?;
        let driver = self.resolve_driver(&cfg).ok_or(CuaError::NotInstalled)?;
        self.check_driver(&driver)?;

        let mode = cfg.permission_mode;
        let mut cmd = Command::new(&driver);
        cmd.args(["serve", "--embedded", "--socket"])
            .arg(endpoint)
            .args(["--permission-mode", mode.as_str()]);
        if mode == PermissionMode::Unrestricted {
            cmd.arg("--dangerously-bypass-approvals");
        }
        cmd.env("CUA_DRIVER_EMBEDDED", "1")
            .env("CUA_DRIVER_PARENT_LIVENESS_STDIN", "1");
        no_telemetry(&mut cmd);
        if let Some(id) = &cfg.host_bundle_id {
            cmd.env("CUA_DRIVER_HOST_BUNDLE_ID", id);
        }
        cmd.envs(self.inner.opts.extra_env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hide_windows_console(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {} serve", driver.display()))?;
        drop(install_lock);
        let liveness = child.stdin.take();
        let tail: Tail = Arc::default();
        let stderr = log_stderr(&mut child, "serve", Some(tail.clone()));

        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if read_stop_generation(self.paths()) != start_stop_gen {
                let _ = child.kill().await;
                return Err(CuaError::Stopped.into());
            }
            if let Some(status) = child.try_wait()? {
                if let Some(task) = stderr {
                    let _ = timeout(Duration::from_millis(500), task).await;
                }
                bail!(
                    "cua-driver serve exited ({status}) before it was ready{}",
                    tail_detail(&tail)
                );
            }
            if endpoint_ready(endpoint).await {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill().await;
                bail!(
                    "cua-driver serve did not open {} within {}s",
                    endpoint.display(),
                    READY_TIMEOUT.as_secs()
                );
            }
            tokio::select! {
                _ = sleep(READY_POLL) => {}
                changed = kill.changed() => if changed.is_ok() {
                    let _ = child.kill().await;
                    return Err(CuaError::Stopped.into());
                },
            }
        }
        // The host may have turned computer use off, changed the mode, or
        // pulled the kill switch from another process while the daemon was
        // starting: never hand out a daemon that is no longer allowed.
        let still_allowed = if read_stop_generation(self.paths()) != start_stop_gen {
            Err(CuaError::Stopped.into())
        } else {
            self.config().and_then(|now| {
                self.check_enabled(&now)?;
                if now.permission_mode == mode {
                    Ok(())
                } else {
                    Err(CuaError::Stopped.into())
                }
            })
        };
        if let Err(e) = still_allowed {
            shutdown_child(&mut child, endpoint).await;
            wait_quiet(endpoint, Instant::now() + DISCONNECT_WAIT).await;
            return Err(e);
        }
        tracing::info!("cua: daemon ready on {} ({mode} mode)", endpoint.display());
        if TRACK_ENDPOINT {
            if let Err(e) = write_endpoint_record(self.paths(), endpoint) {
                tracing::warn!("cua: cannot record the daemon endpoint: {e:#}");
            }
        }
        *daemon = Some(Daemon {
            child,
            mode,
            _liveness_stdin: liveness,
        });
        Ok((driver, mode, start_stop_gen))
    }

    /// Bridge one MCP session: `reader` feeds a `cua-driver mcp` proxy's
    /// stdin and its stdout goes to `writer`. Returns when either side
    /// closes (with an error if the proxy failed), or with
    /// [`CuaError::Stopped`] when the host pulls the kill switch. With
    /// [`HostOptions::stop_when_idle`], the last session to end stops the
    /// daemon.
    pub async fn run_mcp_bridge<R, W>(&self, reader: R, writer: W) -> Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut kill = self.inner.kill.subscribe();
        kill.borrow_and_update();
        // Counted from the start, so an idle stop never races a session
        // that is still starting its daemon.
        let client = ClientGuard::new(self.clone());
        let mut config_cut = false;
        let outcome = self
            .bridge(&mut kill, reader, writer, &mut config_cut)
            .await;
        client.finish().await;
        if config_cut {
            // Turned off, switched mode, or stopped elsewhere: clean up only
            // this process's own daemon without bumping the shared stop
            // generation or signaling peers, so a session that started after
            // the original kill switch is never disconnected.
            self.stop_local_only().await;
        }
        outcome
    }

    async fn bridge<R, W>(
        &self,
        kill: &mut watch::Receiver<u64>,
        mut reader: R,
        mut writer: W,
        config_cut: &mut bool,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let (driver, running_mode, start_stop_gen) = self.start_daemon(kill).await?;
        self.check_driver(&driver)?;

        let mut mcp_cmd = Command::new(&driver);
        mcp_cmd
            .args(["mcp", "--embedded", "--socket"])
            .arg(self.endpoint())
            .env("CUA_DRIVER_EMBEDDED", "1");
        no_telemetry(&mut mcp_cmd);
        mcp_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hide_windows_console(&mut mcp_cmd);
        let mut child = mcp_cmd
            .spawn()
            .with_context(|| format!("starting {} mcp", driver.display()))?;
        let tail: Tail = Arc::default();
        let stderr = log_stderr(&mut child, "mcp", Some(tail.clone()));
        let stdin = child.stdin.take().context("mcp proxy stdin")?;
        let mut stdout = child.stdout.take().context("mcp proxy stdout")?;

        enum End {
            /// The client closed its input and the proxy had its grace.
            Drained,
            /// The proxy closed its output, or exited with a client that did
            /// not take the rest of it.
            ProxyClosed,
        }
        let outcome = {
            let to_proxy = async {
                let mut stdin = stdin;
                let copied = tokio::io::copy(&mut reader, &mut stdin).await;
                let _ = stdin.shutdown().await;
                copied
            };
            let from_proxy = async {
                let copied = tokio::io::copy(&mut stdout, &mut writer).await;
                let _ = writer.flush().await;
                copied
            };
            tokio::pin!(to_proxy, from_proxy);
            let mut drain_until: Option<Instant> = None;
            let mut proxy_exited = false;
            let mut config_tick = tokio::time::interval(CONFIG_WATCH);
            config_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            config_tick.tick().await;
            loop {
                tokio::select! {
                    copied = &mut to_proxy, if drain_until.is_none() => match copied {
                        Ok(_) => drain_until = Some(Instant::now() + DRAIN_GRACE),
                        Err(e) => break Err(anyhow::Error::new(e).context("reading the MCP client")),
                    },
                    copied = &mut from_proxy => {
                        break copied
                            .map(|_| End::ProxyClosed)
                            .context("writing to the MCP client");
                    }
                    _ = kill.changed() => break Err(CuaError::Stopped.into()),
                    _ = config_tick.tick() => {
                        if !self.still_allowed(running_mode)
                            || read_stop_generation(self.paths()) != start_stop_gen
                        {
                            *config_cut = true;
                            break Err(CuaError::Stopped.into());
                        }
                    }
                    // A client that stopped reading would keep `from_proxy`
                    // from ever seeing the end of a proxy that is gone.
                    _ = child.wait(), if !proxy_exited => {
                        proxy_exited = true;
                        drain_until.get_or_insert_with(|| Instant::now() + DRAIN_GRACE);
                    }
                    _ = sleep_until(drain_until.unwrap_or_else(Instant::now)),
                        if drain_until.is_some() => {
                        break Ok(if proxy_exited { End::ProxyClosed } else { End::Drained });
                    }
                }
            }
        };
        let outcome = match outcome {
            Ok(End::ProxyClosed) => match timeout(PROXY_EXIT_WAIT, child.wait()).await {
                Ok(Ok(status)) if !status.success() => {
                    if let Some(task) = stderr {
                        let _ = timeout(Duration::from_millis(500), task).await;
                    }
                    if self.daemon_died().await {
                        Err(CuaError::Stopped.into())
                    } else {
                        Err(anyhow!(
                            "cua-driver mcp exited ({status}){}",
                            tail_detail(&tail)
                        ))
                    }
                }
                _ => Ok(()),
            },
            Ok(End::Drained) => Ok(()),
            Err(e) => Err(e),
        };
        let _ = child.kill().await;
        // The caller stops the daemon after this returns, so a client that no
        // longer reads must not keep it here, least of all once the session
        // was cut.
        if outcome.is_ok() {
            let _ = timeout(CLIENT_FLUSH_WAIT, writer.flush()).await;
        }
        outcome
    }

    /// Whether this process's daemon was running and has exited, as when
    /// another process's kill switch shut it down.
    async fn daemon_died(&self) -> bool {
        let mut daemon = self.inner.daemon.lock().await;
        daemon.as_mut().is_some_and(|d| !is_alive(&mut d.child))
    }

    /// Whether the config, read now, still allows a session on a daemon
    /// running in `mode`. An unreadable config does not.
    fn still_allowed(&self, mode: PermissionMode) -> bool {
        match self.config() {
            Ok(cfg) => cfg.enabled && cfg.permission_mode == mode,
            Err(e) => {
                tracing::warn!("cua: cutting the session, the config cannot be read: {e:#}");
                false
            }
        }
    }

    /// Stop the daemon if no session uses it any more.
    async fn stop_if_idle(&self) {
        let mut daemon = self.inner.daemon.lock().await;
        if self.active_clients() > 0 {
            return;
        }
        let Some(mut d) = daemon.take() else {
            return;
        };
        shutdown_child(&mut d.child, self.endpoint()).await;
        wait_quiet(self.endpoint(), Instant::now() + DISCONNECT_WAIT).await;
        self.forget_endpoint_record();
        #[cfg(unix)]
        remove_stale_socket(self.endpoint()).await;
        tracing::info!("cua: last session ended; daemon stopped");
    }

    /// Stop only this process's own daemon and local sessions, without bumping
    /// the cross-process stop generation or signaling peer daemons. Used when
    /// cleaning up after an external config change or kill switch so an old
    /// session finishing late cannot disconnect a newer session.
    async fn stop_local_only(&self) {
        self.inner
            .kill
            .send_modify(|gen| *gen = gen.wrapping_add(1));
        let deadline = Instant::now() + DISCONNECT_WAIT;
        let endpoint = self.endpoint();
        if let Some(mut d) = self.inner.daemon.lock().await.take() {
            shutdown_child(&mut d.child, endpoint).await;
            wait_quiet(endpoint, deadline).await;
            self.forget_endpoint_record();
        }
        #[cfg(unix)]
        remove_stale_socket(endpoint).await;
        while self.active_clients() > 0 && Instant::now() < deadline {
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// The kill switch: cut every MCP session and stop this process's
    /// daemon, with [`HostOptions::per_process_endpoint`] every peer daemon,
    /// and on Windows the daemon another process recorded in the config
    /// directory. A daemon counts as stopped only once its endpoint went
    /// quiet.
    pub async fn stop(&self) -> CuaStopResult {
        let local_clients = self.active_clients();
        self.inner
            .kill
            .send_modify(|gen| *gen = gen.wrapping_add(1));
        bump_stop_generation(self.paths());
        let deadline = Instant::now() + DISCONNECT_WAIT;
        let endpoint = self.endpoint();

        let mut stopped_daemon = false;
        let own = self.inner.daemon.lock().await.take();
        if let Some(mut d) = own {
            let alive = is_alive(&mut d.child);
            shutdown_child(&mut d.child, endpoint).await;
            // Wait for the endpoint to go quiet, so a restart cannot mistake
            // the dying daemon for a live one.
            stopped_daemon = wait_quiet(endpoint, deadline).await && alive;
            self.forget_endpoint_record();
        }

        // Daemons of other processes: ask each live one to shut down, then
        // wait for them together.
        let peers = self.live_peers().await;
        let recorded = self.live_recorded_peer().await;
        let targets: Vec<PathBuf> = peers.iter().cloned().chain(recorded.clone()).collect();
        for target in &targets {
            request_remote_shutdown(target).await;
        }
        let mut peers_stopped = 0;
        for target in &targets {
            if wait_quiet(target, deadline).await {
                stopped_daemon = true;
                peers_stopped += usize::from(peers.contains(target));
                if recorded.as_ref() == Some(target) {
                    remove_endpoint_record(self.paths(), Some(target));
                }
            } else {
                tracing::warn!(
                    "cua: the daemon on {} did not stop when asked",
                    target.display()
                );
            }
        }

        #[cfg(unix)]
        {
            remove_stale_socket(endpoint).await;
            for target in &targets {
                remove_stale_socket(target).await;
            }
            if self.inner.opts.per_process_endpoint {
                for path in peer_endpoints(&self.paths().endpoint_dir(), endpoint) {
                    remove_stale_socket(&path).await;
                }
            }
        }
        while self.active_clients() > 0 && Instant::now() < deadline {
            sleep(Duration::from_millis(10)).await;
        }
        let disconnected_clients = local_clients + peers_stopped;
        if stopped_daemon || disconnected_clients > 0 {
            tracing::info!("cua: stopped ({disconnected_clients} session(s) cut)");
        }
        CuaStopResult {
            ok: true,
            stopped_daemon,
            disconnected_clients,
        }
    }

    /// Serve one exec request. JSON commands write one line to `writer` (a
    /// [`CuaErrorResponse`] on failure) and return the exit status. `Mcp`
    /// streams the session; if it cannot start or is stopped, the error is
    /// returned for the host to print on stderr, exiting with
    /// [`exit_code_for`]. Remote installs require the host setting to be on.
    pub async fn handle_exec_command<R, W>(
        &self,
        cmd: CuaCommand,
        reader: R,
        mut writer: W,
    ) -> Result<u32>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let response = match cmd {
            CuaCommand::Mcp => return self.run_mcp_bridge(reader, writer).await.map(|()| EXIT_OK),
            CuaCommand::Status => Ok(json_line(&self.status().await)),
            CuaCommand::Stop => Ok(json_line(&self.stop().await)),
            CuaCommand::Install { version } => self.remote_install(version.as_deref()).await,
        };
        let (line, code) = match response {
            Ok(line) => (line, EXIT_OK),
            Err(e) => (json_line(&error_response(&e)), exit_code_for(&e)),
        };
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;
        Ok(code)
    }

    async fn remote_install(&self, version: Option<&str>) -> Result<String> {
        self.check_enabled(&self.config()?)?;
        // Only the release whose hashes are compiled in: a client must not
        // pick what a privileged host installs and runs.
        if self.inner.opts.privileged_host && !is_pinned_version(version) {
            bail!(
                "this host only installs the pinned cua-driver {DEFAULT_CUA_DRIVER_VERSION} over \
                 ssh; the host owner can install another release locally"
            );
        }
        Ok(json_line(&self.install(version).await?))
    }

    /// On a privileged host, refuse a managed driver that fails its
    /// integrity check (see [`verify_managed_driver`]). Called before every
    /// spawn of the driver.
    fn check_driver(&self, driver: &Path) -> Result<()> {
        if self.inner.opts.privileged_host {
            verify_managed_driver(self.paths(), driver)?;
        }
        Ok(())
    }

    fn check_enabled(&self, cfg: &CuaConfig) -> Result<()> {
        if cfg.enabled {
            Ok(())
        } else {
            Err(CuaError::Disabled {
                config: self.paths().config_file.clone(),
            }
            .into())
        }
    }

    fn resolve_driver(&self, cfg: &CuaConfig) -> Option<PathBuf> {
        resolve_driver_binary_with_trust(cfg, self.paths(), self.inner.opts.privileged_host)
    }

    /// On Windows, the live daemon endpoint another process of this host
    /// recorded. A record whose daemon no longer answers is removed.
    async fn live_recorded_peer(&self) -> Option<PathBuf> {
        if !TRACK_ENDPOINT {
            return None;
        }
        let path = read_endpoint_record(self.paths())?;
        if path == self.endpoint() {
            return None;
        }
        if endpoint_ready(&path).await {
            Some(path)
        } else {
            remove_endpoint_record(self.paths(), Some(&path));
            None
        }
    }

    /// Remove the endpoint record if it names this process's daemon.
    fn forget_endpoint_record(&self) {
        if TRACK_ENDPOINT {
            remove_endpoint_record(self.paths(), Some(self.endpoint()));
        }
    }

    /// The other server processes' daemons that answer, with
    /// [`HostOptions::per_process_endpoint`].
    async fn live_peers(&self) -> Vec<PathBuf> {
        if !self.inner.opts.per_process_endpoint {
            return Vec::new();
        }
        let mut live = Vec::new();
        for path in peer_endpoints(&self.paths().endpoint_dir(), self.endpoint()) {
            if endpoint_ready(&path).await {
                live.push(path);
            }
        }
        live
    }

    fn apply_overrides(&self, mut cfg: CuaConfig) -> CuaConfig {
        let opts = &self.inner.opts;
        if let Some(enabled) = opts.override_enabled {
            cfg.enabled = enabled;
        }
        if let Some(mode) = opts.override_mode {
            cfg.permission_mode = mode;
        }
        if cfg.host_bundle_id.is_none() {
            cfg.host_bundle_id = opts.host_bundle_id.clone();
        }
        cfg
    }

    /// Apply `change` to the config file and return what it held before.
    async fn update_config(&self, change: impl FnOnce(&mut CuaConfig)) -> Result<CuaConfig> {
        let _lock = self.lock_config().await?;
        let path = &self.paths().config_file;
        let before = CuaConfig::load(path)?;
        let mut cfg = before.clone();
        change(&mut cfg);
        cfg.save(path)?;
        Ok(before)
    }

    /// Hold off every other change to the config file, in this process or
    /// another, so a read-modify-write never saves over one it did not see.
    async fn lock_config(&self) -> Result<CrossProcessLock> {
        let path = config_lock_path(self.paths());
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        acquire_lock(
            &path,
            "computer use settings change",
            CONFIG_LOCK_WAIT,
            None,
        )
        .await
    }
}

/// Counts a bridged session for as long as it lives. The last one to end
/// stops an idle daemon, also when the bridge future is dropped mid-session.
struct ClientGuard {
    manager: CuaManager,
    armed: bool,
}

impl ClientGuard {
    fn new(manager: CuaManager) -> Self {
        manager.inner.active.fetch_add(1, Ordering::SeqCst);
        Self {
            manager,
            armed: true,
        }
    }

    /// Whether this was the last session and the daemon should stop.
    fn release(&mut self) -> bool {
        self.armed = false;
        let last = self.manager.inner.active.fetch_sub(1, Ordering::SeqCst) == 1;
        last && self.manager.inner.opts.stop_when_idle
    }

    async fn finish(mut self) {
        if self.release() {
            self.manager.stop_if_idle().await;
        }
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if self.armed && self.release() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let manager = self.manager.clone();
                handle.spawn(async move { manager.stop_if_idle().await });
            }
        }
    }
}

/// This process's daemon endpoint for `paths`. The first manager of a
/// process gets `p-<pid>.sock`, later ones `p-<pid>-<n>.sock`. On Windows,
/// where any user can create a pipe name first, a random nonce keeps the
/// name from being predicted and squatted.
fn own_endpoint(paths: &CuaPaths) -> PathBuf {
    static MANAGERS: AtomicU64 = AtomicU64::new(0);
    let n = MANAGERS.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let id = if n == 0 {
        pid.to_string()
    } else {
        format!("{pid}-{n}")
    };
    if cfg!(windows) {
        PathBuf::from(format!(
            "{}-{id}-{:016x}",
            paths.socket_path.display(),
            random_nonce()
        ))
    } else {
        paths.endpoint_dir().join(format!("p-{id}.sock"))
    }
}

/// 64 unpredictable bits from std's randomly keyed hasher.
fn random_nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    hasher.write_u128(now.as_nanos());
    hasher.write_u32(std::process::id());
    hasher.finish()
}

/// Whether daemon endpoints are recorded in [`ENDPOINT_RECORD`]: on
/// Windows, where pipes cannot be listed, so another process can find and
/// stop the live daemon.
const TRACK_ENDPOINT: bool = cfg!(windows);

fn endpoint_record_path(paths: &CuaPaths) -> Option<PathBuf> {
    paths
        .config_file
        .parent()
        .map(|dir| dir.join(ENDPOINT_RECORD))
}

/// Whether `endpoint` is a daemon pipe name this crate creates:
/// [`PIPE_PREFIX`] and then only digits, hex digits, and dashes.
fn is_daemon_pipe(endpoint: &str) -> bool {
    endpoint.len() <= 128
        && endpoint.strip_prefix(PIPE_PREFIX).is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        })
}

/// Record `endpoint` as the live daemon, atomically.
fn write_endpoint_record(paths: &CuaPaths, endpoint: &Path) -> Result<()> {
    let record = endpoint_record_path(paths).context("the config file has no directory")?;
    let mut line = endpoint.display().to_string();
    line.push('\n');
    write_atomic(&record, line.as_bytes(), false)
}

/// The recorded daemon endpoint, if the record holds a valid pipe name.
fn read_endpoint_record(paths: &CuaPaths) -> Option<PathBuf> {
    let text = std::fs::read_to_string(endpoint_record_path(paths)?).ok()?;
    let endpoint = text.trim();
    is_daemon_pipe(endpoint).then(|| PathBuf::from(endpoint))
}

/// Remove the endpoint record, only if it still names `expected` (any
/// record with `None`), so a newer daemon's record is never lost.
fn remove_endpoint_record(paths: &CuaPaths, expected: Option<&Path>) {
    let Some(record) = endpoint_record_path(paths) else {
        return;
    };
    let matches = match expected {
        None => true,
        Some(expected) => {
            std::fs::read_to_string(&record).is_ok_and(|text| Path::new(text.trim()) == expected)
        }
    };
    if matches {
        let _ = std::fs::remove_file(&record);
    }
}

/// Stop an owned daemon: ask it to shut down on `endpoint` so it can clean
/// up its helpers, wait up to [`GRACEFUL_STOP`] for it to exit, and kill it
/// if it has not.
async fn shutdown_child(child: &mut Child, endpoint: &Path) {
    if is_alive(child) {
        let graceful = timeout(GRACEFUL_STOP, async {
            if send_shutdown(endpoint).await {
                let _ = child.wait().await;
                true
            } else {
                false
            }
        })
        .await;
        if graceful == Ok(true) {
            return;
        }
    }
    let _ = child.kill().await;
}

/// The `p-*.sock` sockets in `dir` other than `own`. Nothing on Windows,
/// whose pipes cannot be listed this way.
fn peer_endpoints(dir: &Path, own: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with("p-")
                    && name.ends_with(".sock")
                    && e.file_type().is_ok_and(|t| t.is_socket())
            })
            .map(|e| e.path())
            .filter(|p| p != own)
            .collect();
        found.sort();
        found
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, own);
        Vec::new()
    }
}

/// Make `endpoint` ready for a daemon of ours: a private directory on Unix,
/// and nobody listening there. A listener we did not start is never adopted:
/// it is asked to shut down, and if it does not, the start fails.
async fn prepare_endpoint(endpoint: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(dir) = endpoint.parent() {
        ensure_private_dir(dir)?;
    }
    #[cfg(not(unix))]
    let _ = ensure_private_dir;
    if endpoint_ready(endpoint).await {
        request_remote_shutdown(endpoint).await;
        if !wait_quiet(endpoint, Instant::now() + DISCONNECT_WAIT).await {
            bail!(
                "{} is already in use by a daemon this process did not start; refusing to use it",
                endpoint.display()
            );
        }
    }
    #[cfg(unix)]
    remove_stale_socket(endpoint).await;
    Ok(())
}

fn json_line<T: Serialize>(value: &T) -> String {
    let mut line = serde_json::to_string(value).expect("CUA responses always serialize");
    line.push('\n');
    line
}

fn is_alive(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

/// Opt every driver process out of telemetry.
fn no_telemetry(cmd: &mut Command) {
    cmd.env("CUA_TELEMETRY", "0").env("DO_NOT_TRACK", "1");
}

fn tail_detail(tail: &Tail) -> String {
    let tail = tail
        .lock()
        .map(|t| Vec::from(t.clone()))
        .unwrap_or_default();
    if tail.is_empty() {
        String::new()
    } else {
        format!(": {}", tail.join(" | "))
    }
}

/// Forward a child's stderr to the log, keeping the last lines in `tail`.
/// Lines need not be UTF-8 (a localized Windows console is not).
fn log_stderr(
    child: &mut Child,
    role: &'static str,
    tail: Option<Tail>,
) -> Option<tokio::task::JoinHandle<()>> {
    let stderr = child.stderr.take()?;
    Some(tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            tracing::debug!("cua-driver {role}: {line}");
            if let Some(tail) = &tail {
                if let Ok(mut tail) = tail.lock() {
                    if tail.len() == STDERR_TAIL {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            }
        }
    }))
}

async fn driver_version(driver: &Path) -> Option<String> {
    let mut cmd = Command::new(driver);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    no_telemetry(&mut cmd);
    hide_windows_console(&mut cmd);
    let output = cmd.output();
    let output = timeout(VERSION_TIMEOUT, output).await.ok()?.ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let version = line
        .strip_prefix("cua-driver")
        .map_or(line, str::trim_start);
    Some(version.to_owned()).filter(|v| !v.is_empty())
}

/// Whether the daemon endpoint accepts connections.
async fn endpoint_ready(path: &Path) -> bool {
    timeout(PROBE_TIMEOUT, probe(path)).await.unwrap_or(false)
}

/// Wait until `endpoint` stops accepting connections, or `deadline`.
/// Returns whether it went quiet.
async fn wait_quiet(endpoint: &Path, deadline: Instant) -> bool {
    loop {
        if !endpoint_ready(endpoint).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
async fn probe(path: &Path) -> bool {
    tokio::net::UnixStream::connect(path).await.is_ok()
}

#[cfg(windows)]
async fn probe(path: &Path) -> bool {
    const ERROR_PIPE_BUSY: i32 = 231;
    match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(ERROR_PIPE_BUSY),
    }
}

#[cfg(not(any(unix, windows)))]
async fn probe(_: &Path) -> bool {
    false
}

/// Ask a daemon this process did not start (another `gliff-server --cua-mcp`
/// on Linux, or the gliff-win service's from a CLI process) to shut down,
/// using cua-driver's line-delimited JSON protocol on its endpoint.
async fn request_remote_shutdown(path: &Path) -> bool {
    timeout(PROBE_TIMEOUT, send_shutdown(path))
        .await
        .unwrap_or(false)
}

#[cfg(unix)]
async fn send_shutdown(path: &Path) -> bool {
    let Ok(mut stream) = tokio::net::UnixStream::connect(path).await else {
        return false;
    };
    if stream.write_all(SHUTDOWN_REQUEST).await.is_err() {
        return false;
    }
    let _ = stream.flush().await;
    let mut reply = Vec::new();
    let _ = BufReader::new(stream).read_until(b'\n', &mut reply).await;
    true
}

#[cfg(windows)]
async fn send_shutdown(path: &Path) -> bool {
    let Ok(mut pipe) = tokio::net::windows::named_pipe::ClientOptions::new().open(path) else {
        return false;
    };
    if pipe.write_all(SHUTDOWN_REQUEST).await.is_err() {
        return false;
    }
    let _ = pipe.flush().await;
    let mut reply = Vec::new();
    let _ = BufReader::new(pipe).read_until(b'\n', &mut reply).await;
    true
}

#[cfg(not(any(unix, windows)))]
async fn send_shutdown(_: &Path) -> bool {
    false
}

/// Prevent Windows from flashing a visible console window when spawning
/// `cua-driver.exe` from the `GliffWin` background service.
#[cfg(windows)]
fn hide_windows_console(cmd: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_windows_console(_cmd: &mut Command) {}

/// The lock beside the config file. The file itself cannot be locked: every
/// save replaces it.
fn config_lock_path(paths: &CuaPaths) -> PathBuf {
    paths.config_file.with_extension("json.lock")
}

fn install_lock_path(paths: &CuaPaths) -> PathBuf {
    paths
        .managed_bin
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(INSTALL_LOCK_FILE)
}

fn stop_gen_path(paths: &CuaPaths) -> PathBuf {
    #[cfg(unix)]
    {
        paths.endpoint_dir().join(STOP_GEN_FILE)
    }
    #[cfg(not(unix))]
    {
        paths
            .managed_bin
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(STOP_GEN_FILE)
    }
}

fn read_stop_generation(paths: &CuaPaths) -> u64 {
    std::fs::read_to_string(stop_gen_path(paths))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn bump_stop_generation(paths: &CuaPaths) -> u64 {
    let path = stop_gen_path(paths);
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let _ = ensure_private_dir(dir);
    }
    let next = read_stop_generation(paths).saturating_add(1);
    let _ = write_atomic(&path, format!("{next}\n").as_bytes(), false);
    next
}

/// Kernel-enforced cross-process exclusive file lock (`flock` on Unix,
/// `FILE_SHARE_NONE` on Windows). Held until dropped — or released immediately
/// by the OS kernel if the process exits or crashes, so there are never stale
/// locks or unlink races.
struct CrossProcessLock {
    _file: std::fs::File,
}

#[cfg(unix)]
fn try_lock_exclusive(path: &Path) -> std::io::Result<Option<CrossProcessLock>> {
    use rustix::fs::{flock, FlockOperation};
    use rustix::io::Errno;

    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(CrossProcessLock { _file: file })),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(std::io::Error::from(e)),
    }
}

#[cfg(windows)]
fn try_lock_exclusive(path: &Path) -> std::io::Result<Option<CrossProcessLock>> {
    use std::os::windows::fs::OpenOptionsExt;

    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(path)
    {
        Ok(file) => Ok(Some(CrossProcessLock { _file: file })),
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock_exclusive(path: &Path) -> std::io::Result<Option<CrossProcessLock>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    Ok(Some(CrossProcessLock { _file: file }))
}

/// Acquire a kernel-backed exclusive lock on `bin/cua-install.lock` so
/// concurrent installs and daemon launches across separate server processes
/// never interleave writes or spawn half-replaced binaries.
async fn acquire_install_lock(
    paths: &CuaPaths,
    wait: Duration,
    kill: Option<&mut watch::Receiver<u64>>,
) -> Result<CrossProcessLock> {
    let lock_path = install_lock_path(paths);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    acquire_lock(&lock_path, "cua-driver install", wait, kill).await
}

/// Wait up to `wait` for the exclusive lock on `lock_path`, whose directory
/// exists. `holder` names what holds it, for the error.
async fn acquire_lock(
    lock_path: &Path,
    holder: &str,
    wait: Duration,
    mut kill: Option<&mut watch::Receiver<u64>>,
) -> Result<CrossProcessLock> {
    let deadline = Instant::now() + wait;
    loop {
        match try_lock_exclusive(lock_path)
            .with_context(|| format!("acquiring {}", lock_path.display()))?
        {
            Some(lock) => return Ok(lock),
            None => {
                if Instant::now() >= deadline {
                    bail!(
                        "timed out waiting for another {holder} ({})",
                        lock_path.display()
                    );
                }
                if let Some(ref mut rx) = kill {
                    tokio::select! {
                        _ = sleep(READY_POLL) => {}
                        changed = rx.changed() => if changed.is_ok() {
                            return Err(CuaError::Stopped.into());
                        }
                    }
                } else {
                    sleep(READY_POLL).await;
                }
            }
        }
    }
}

/// Remove a leftover socket file that nobody listens on: only a socket
/// (never another kind of file), and only when connecting to it is refused.
/// One that answers, or cannot be probed, is left alone.
#[cfg(unix)]
async fn remove_stale_socket(path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        return;
    }
    let refused = matches!(
        timeout(PROBE_TIMEOUT, tokio::net::UnixStream::connect(path)).await,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused
    );
    if refused {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(dir: &Path, cfg: Option<CuaConfig>) -> CuaManager {
        let paths = CuaPaths {
            config_file: dir.join("cua.json"),
            managed_bin: dir.join("bin/no-such-driver"),
            socket_path: dir.join("cua.sock"),
        };
        if let Some(cfg) = cfg {
            cfg.save(&paths.config_file).unwrap();
        }
        CuaManager::new(HostOptions::new(paths))
    }

    async fn exec(mgr: &CuaManager, cmd: CuaCommand) -> (Result<u32>, String) {
        let mut out = Vec::new();
        let code = mgr
            .handle_exec_command(cmd, tokio::io::empty(), &mut out)
            .await;
        (code, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn disabled_refuses_mcp_and_install() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(
            dir.path(),
            Some(CuaConfig {
                enabled: false,
                ..CuaConfig::default()
            }),
        );

        let (code, out) = exec(&mgr, CuaCommand::Mcp).await;
        let err = code.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<CuaError>(),
            Some(CuaError::Disabled { .. })
        ));
        assert_eq!(exit_code_for(&err), EXIT_DISABLED);
        assert!(out.is_empty());
        assert_eq!(mgr.active_clients(), 0);
        assert!(mgr.ensure_daemon_running().await.is_err());

        let (code, out) = exec(&mgr, CuaCommand::Install { version: None }).await;
        assert_eq!(code.unwrap(), EXIT_DISABLED);
        let resp: CuaErrorResponse = serde_json::from_str(&out).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.code, "disabled");
        assert!(!dir.path().join("bin").exists());
    }

    #[tokio::test]
    async fn status_and_stop_work_while_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(
            dir.path(),
            Some(CuaConfig {
                enabled: false,
                ..CuaConfig::default()
            }),
        );

        let (code, out) = exec(&mgr, CuaCommand::Status).await;
        assert_eq!(code.unwrap(), EXIT_OK);
        assert!(out.ends_with('\n') && out.trim_end().lines().count() == 1);
        let status: CuaStatus = serde_json::from_str(&out).unwrap();
        assert!(!status.enabled);
        assert!(!status.running);
        assert_eq!(status.permission_mode, PermissionMode::Standard);
        assert_eq!(status.os, std::env::consts::OS);
        assert!(status.notes.iter().any(|n| n.contains("disabled")));

        let (code, out) = exec(&mgr, CuaCommand::Stop).await;
        assert_eq!(code.unwrap(), EXIT_OK);
        let stop: CuaStopResult = serde_json::from_str(&out).unwrap();
        assert_eq!(
            stop,
            CuaStopResult {
                ok: true,
                stopped_daemon: false,
                disconnected_clients: 0
            }
        );
    }

    #[tokio::test]
    async fn status_while_disabled_runs_no_driver() {
        let dir = tempfile::tempdir().unwrap();
        // A "driver" that would leave a mark if it were ever run.
        let marker = dir.path().join("ran");
        let script = dir.path().join("cua-driver");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntouch '{}'\necho cua-driver 1\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mgr = manager(
            dir.path(),
            Some(CuaConfig {
                enabled: false,
                driver_bin: Some(script.clone()),
                ..CuaConfig::default()
            }),
        );
        let status = mgr.status().await;
        assert!(status.installed);
        assert_eq!(status.driver_path, Some(script.display().to_string()));
        assert_eq!(status.driver_version, None);
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn disabling_fixes_a_malformed_config() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(dir.path(), None);
        std::fs::write(&mgr.paths().config_file, "{ not json").unwrap();
        assert!(mgr.config().is_err());
        // Enabling cannot guess what the owner meant…
        assert!(mgr.set_enabled(true).await.is_err());
        // …but turning it off always works.
        let cfg = mgr.set_enabled(false).await.unwrap();
        assert!(!cfg.enabled);
        assert_eq!(
            CuaConfig::load(&mgr.paths().config_file).unwrap(),
            CuaConfig {
                enabled: false,
                ..CuaConfig::default()
            }
        );
    }

    #[tokio::test]
    async fn status_counts_an_unreadable_config_as_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = manager(dir.path(), None).options().clone();
        opts.override_enabled = Some(true);
        for mgr in [manager(dir.path(), None), CuaManager::new(opts)] {
            std::fs::write(&mgr.paths().config_file, "{ not json").unwrap();
            let status = mgr.status().await;
            assert!(!status.enabled);
            assert_eq!(status.driver_version, None);
            let note = &status.notes[0];
            assert!(note.contains("cua.json"), "{note}");
            // The host owner did not turn it off, so no note says so.
            assert!(!status.notes.iter().any(|n| n.contains("is disabled")));
        }
    }

    /// Two managers on one config file stand in for two server processes.
    #[tokio::test]
    async fn changes_from_two_processes_keep_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(dir.path(), None);
        let path = &mgr.paths().config_file;
        let expected = CuaConfig {
            enabled: false,
            permission_mode: PermissionMode::Unrestricted,
            ..CuaConfig::default()
        };
        let hold = || try_lock_exclusive(&config_lock_path(mgr.paths())).unwrap();
        let brief = Duration::from_millis(300);

        // A mode change waits for the other process to finish disabling.
        let lock = hold().expect("nobody else holds it");
        let change = mgr.set_permission_mode(PermissionMode::Unrestricted);
        tokio::pin!(change);
        assert!(timeout(brief, &mut change).await.is_err());
        let disabled = CuaConfig {
            enabled: false,
            ..CuaConfig::default()
        };
        disabled.save(path).unwrap();
        drop(lock);
        change.await.unwrap();
        assert_eq!(CuaConfig::load(path).unwrap(), expected);

        // Disabling keeps a mode the other process is saving.
        CuaConfig::default().save(path).unwrap();
        let lock = hold().expect("nobody else holds it");
        let disable = mgr.set_enabled(false);
        tokio::pin!(disable);
        assert!(timeout(brief, &mut disable).await.is_err());
        let unrestricted = CuaConfig {
            enabled: true,
            ..expected.clone()
        };
        unrestricted.save(path).unwrap();
        drop(lock);
        disable.await.unwrap();
        assert_eq!(CuaConfig::load(path).unwrap(), expected);
    }

    #[test]
    fn endpoints_are_per_process_and_never_the_shared_one() {
        let dir = tempfile::tempdir().unwrap();
        let a = manager(dir.path(), None);
        let b = manager(dir.path(), None);
        assert_ne!(a.endpoint(), a.paths().socket_path);
        assert_ne!(a.endpoint(), b.endpoint());
        let pid = std::process::id().to_string();
        for mgr in [&a, &b] {
            if cfg!(windows) {
                let name = mgr.endpoint().display().to_string();
                let base = mgr.paths().socket_path.display();
                assert!(name.starts_with(&format!("{base}-{pid}-")), "{name}");
                continue;
            }
            let name = mgr.endpoint().file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with(&format!("p-{pid}")) && name.ends_with(".sock"),
                "{name}"
            );
            assert_eq!(
                mgr.endpoint().parent(),
                Some(dir.path().join("cua").as_path())
            );
        }
        let opts = HostOptions::new(a.paths().clone());
        assert!(!opts.privileged_host && !opts.per_process_endpoint && opts.stop_when_idle);
    }

    #[tokio::test]
    async fn config_is_live_and_overridable() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(dir.path(), None);
        assert!(mgr.config().unwrap().enabled);

        // An edit made behind the manager's back is seen on the next call.
        let disabled = CuaConfig {
            enabled: false,
            ..CuaConfig::default()
        };
        disabled.save(&mgr.paths().config_file).unwrap();
        assert!(!mgr.config().unwrap().enabled);

        let cfg = mgr.set_enabled(true).await.unwrap();
        assert!(cfg.enabled);
        assert!(CuaConfig::load(&mgr.paths().config_file).unwrap().enabled);

        let cfg = mgr.set_enabled(false).await.unwrap();
        assert!(!cfg.enabled);
        assert!(!CuaConfig::load(&mgr.paths().config_file).unwrap().enabled);

        let cfg = mgr
            .set_permission_mode(PermissionMode::Unrestricted)
            .await
            .unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::Unrestricted);

        let mut opts = mgr.options().clone();
        opts.override_enabled = Some(true);
        opts.override_mode = Some(PermissionMode::Standard);
        opts.host_bundle_id = Some("com.omacom.gliff".into());
        let forced = CuaManager::new(opts).config().unwrap();
        assert!(forced.enabled);
        assert_eq!(forced.permission_mode, PermissionMode::Standard);
        assert_eq!(forced.host_bundle_id.as_deref(), Some("com.omacom.gliff"));
    }

    #[test]
    fn endpoint_records_hold_only_daemon_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(dir.path(), None);
        let paths = mgr.paths();
        let record = dir.path().join(ENDPOINT_RECORD);
        let pipe = Path::new(r"\\.\pipe\gliff-cua-1234-00ff00ff00ff00ff");

        write_endpoint_record(paths, pipe).unwrap();
        assert_eq!(read_endpoint_record(paths).as_deref(), Some(pipe));
        // Only the daemon it names removes it.
        remove_endpoint_record(paths, Some(Path::new(r"\\.\pipe\gliff-cua-9-1")));
        assert!(record.exists());
        remove_endpoint_record(paths, Some(pipe));
        assert!(!record.exists());

        for bad in [
            r"\\.\pipe\gliff-cua",
            r"\\.\pipe\gliff-cua-",
            r"\\.\pipe\other-1234",
            r"\\.\pipe\gliff-cua-12\..\x",
            r"\\.\pipe\gliff-cua-1 2",
            "/tmp/gliff-cua-1234",
        ] {
            std::fs::write(&record, format!("{bad}\n")).unwrap();
            assert_eq!(read_endpoint_record(paths), None, "{bad}");
        }
        remove_endpoint_record(paths, None);
        assert!(!record.exists());
    }

    #[test]
    fn error_codes() {
        let err = anyhow::Error::from(CuaError::NotInstalled).context("starting");
        assert_eq!(exit_code_for(&err), EXIT_NOT_INSTALLED);
        assert_eq!(error_response(&err).code, "not_installed");
        let err = anyhow::anyhow!("boom");
        assert_eq!(exit_code_for(&err), EXIT_ERROR);
        assert_eq!(error_response(&err).code, "error");
        assert_eq!(exit_code_for(&CuaError::Stopped.into()), EXIT_STOPPED);
    }

    /// Process-level tests with a shell script standing in for cua-driver.
    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixListener;

        /// Serialises the tests that spawn processes, so no concurrent fork
        /// can hold a script open for writing while another test runs it.
        static SPAWN_LOCK: Mutex<()> = Mutex::const_new(());

        const FAKE_DRIVER: &str = r#"#!/bin/sh
case "$1" in
    --version) echo "cua-driver 9.9.9-test" ;;
    serve)
        if [ -n "$FAKE_SERVE_FAIL" ]; then
            printf 'boom: no \377compositor\n' >&2
            exit 7
        fi
        echo "$*" > "$0.args"
        env > "$0.env"
        echo $$ > "$4.pid.tmp" && mv "$4.pid.tmp" "$4.pid"
        exec sleep 30
        ;;
    mcp)
        env > "$0.mcp-env"
        if [ -e "$0.mcp-fail" ]; then
            echo "mcp: lost the daemon" >&2
            exit 3
        fi
        exec cat
        ;;
esac
"#;

        struct Fixture {
            dir: tempfile::TempDir,
            mgr: CuaManager,
            script: PathBuf,
            daemons: Vec<tokio::task::JoinHandle<()>>,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                for daemon in &self.daemons {
                    daemon.abort();
                }
            }
        }

        impl Fixture {
            /// Another manager on the same paths, as another server
            /// process would have, with a fake socket of its own.
            fn peer(&mut self, change: impl FnOnce(&mut HostOptions)) -> CuaManager {
                let mut opts = self.mgr.options().clone();
                change(&mut opts);
                let mgr = CuaManager::new(opts);
                self.daemons
                    .push(tokio::spawn(fake_socket(mgr.endpoint().to_path_buf())));
                mgr
            }
        }

        fn fixture(mode: PermissionMode, extra_env: Vec<(String, String)>) -> Fixture {
            fixture_with(mode, |opts| opts.extra_env = extra_env)
        }

        fn fixture_with(mode: PermissionMode, change: impl FnOnce(&mut HostOptions)) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("cua-driver");
            std::fs::write(&script, FAKE_DRIVER).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mgr = manager(
                dir.path(),
                Some(CuaConfig {
                    enabled: true,
                    permission_mode: mode,
                    driver_bin: Some(script.clone()),
                    host_bundle_id: Some("com.omacom.gliff".into()),
                }),
            );
            let mut opts = mgr.options().clone();
            change(&mut opts);
            let mgr = CuaManager::new(opts);
            let daemon = tokio::spawn(fake_socket(mgr.endpoint().to_path_buf()));
            Fixture {
                dir,
                mgr,
                script,
                daemons: vec![daemon],
            }
        }

        /// The script cannot listen on a socket itself, so this does it on
        /// behalf of each fake `serve` process for as long as it lives, and
        /// answers a shutdown request by ending that process.
        async fn fake_socket(socket: PathBuf) {
            let mut pid_file = socket.clone().into_os_string();
            pid_file.push(".pid");
            let pid_file = PathBuf::from(pid_file);
            loop {
                let Ok(pid) = std::fs::read_to_string(&pid_file) else {
                    sleep(Duration::from_millis(10)).await;
                    continue;
                };
                std::fs::remove_file(&pid_file).unwrap();
                let pid = pid.trim().to_owned();
                let listener = UnixListener::bind(&socket).unwrap();
                let alive = || {
                    std::process::Command::new("kill")
                        .args(["-0", &pid])
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                };
                // A real daemon closes its socket as it shuts down, before
                // its parent reaps it.
                let shut = Arc::new(std::sync::atomic::AtomicBool::new(false));
                while alive() && !shut.load(Ordering::SeqCst) {
                    let Ok(Ok((stream, _))) =
                        timeout(Duration::from_millis(20), listener.accept()).await
                    else {
                        continue;
                    };
                    let pid = pid.clone();
                    let shut = shut.clone();
                    let marker = shutdown_marker(&socket);
                    tokio::spawn(async move {
                        let mut line = String::new();
                        let mut reader = tokio::io::BufReader::new(stream);
                        let read = timeout(Duration::from_secs(1), reader.read_line(&mut line));
                        if read.await.is_ok() && line.contains("\"shutdown\"") {
                            let _ = std::fs::write(marker, b"");
                            shut.store(true, Ordering::SeqCst);
                            let _ = std::process::Command::new("kill").arg(&pid).status();
                        }
                    });
                }
                drop(listener);
                let _ = std::fs::remove_file(&socket);
            }
        }

        /// Left by [`fake_socket`] when its daemon was asked to shut down.
        fn shutdown_marker(socket: &Path) -> PathBuf {
            socket.with_extension("shutdown-requested")
        }

        /// A bridged session over a duplex pipe whose input stays open,
        /// checked to echo once.
        async fn open_session(
            mgr: &CuaManager,
        ) -> (
            tokio::task::JoinHandle<Result<u32>>,
            tokio::io::DuplexStream,
        ) {
            let (mut client, server) = tokio::io::duplex(4096);
            let (server_r, server_w) = tokio::io::split(server);
            let bridged = mgr.clone();
            let bridge = tokio::spawn(async move {
                bridged
                    .handle_exec_command(CuaCommand::Mcp, server_r, server_w)
                    .await
            });
            client.write_all(b"ping\n").await.unwrap();
            let mut echoed = [0u8; 5];
            timeout(
                Duration::from_secs(10),
                tokio::io::AsyncReadExt::read_exact(&mut client, &mut echoed),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&echoed, b"ping\n");
            (bridge, client)
        }

        async fn wait_until_quiet(endpoint: &Path) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while endpoint_ready(endpoint).await {
                assert!(Instant::now() < deadline, "daemon still listening");
                sleep(Duration::from_millis(20)).await;
            }
        }

        fn serve_args(script: &Path) -> String {
            std::fs::read_to_string(script.with_extension("args")).unwrap()
        }

        #[tokio::test]
        async fn bridge_echoes_and_kill_switch_cuts_it() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(
                PermissionMode::Standard,
                vec![("WAYLAND_DISPLAY".into(), "wayland-test".into())],
            );
            let (client, server) = tokio::io::duplex(4096);
            let (server_r, server_w) = tokio::io::split(server);
            let mgr = fx.mgr.clone();
            let bridge = tokio::spawn(async move {
                mgr.handle_exec_command(CuaCommand::Mcp, server_r, server_w)
                    .await
            });

            let (client_r, mut client_w) = tokio::io::split(client);
            let mut client_r = tokio::io::BufReader::new(client_r);
            let request = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
            client_w.write_all(request.as_bytes()).await.unwrap();
            let mut echoed = String::new();
            timeout(Duration::from_secs(10), client_r.read_line(&mut echoed))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(echoed, request);

            let args = serve_args(&fx.script);
            let socket = fx.mgr.endpoint().display().to_string();
            assert_ne!(fx.mgr.endpoint(), fx.mgr.paths().socket_path);
            assert_eq!(
                args.trim(),
                format!("serve --embedded --socket {socket} --permission-mode standard")
            );
            let env = std::fs::read_to_string(fx.script.with_extension("env")).unwrap();
            for var in [
                "CUA_DRIVER_EMBEDDED=1",
                "CUA_DRIVER_PARENT_LIVENESS_STDIN=1",
                "CUA_TELEMETRY=0",
                "DO_NOT_TRACK=1",
            ] {
                assert!(env.lines().any(|l| l == var), "{var}");
            }
            let mcp_env = std::fs::read_to_string(fx.script.with_extension("mcp-env")).unwrap();
            assert!(mcp_env.lines().any(|l| l == "CUA_TELEMETRY=0"));
            assert!(mcp_env.lines().any(|l| l == "DO_NOT_TRACK=1"));
            assert!(env
                .lines()
                .any(|l| l == "CUA_DRIVER_HOST_BUNDLE_ID=com.omacom.gliff"));
            assert!(env.lines().any(|l| l == "WAYLAND_DISPLAY=wayland-test"));

            let status = fx.mgr.status().await;
            assert!(status.enabled && status.installed && status.running);
            assert_eq!(status.active_clients, 1);
            assert_eq!(status.driver_version.as_deref(), Some("9.9.9-test"));
            assert_eq!(status.socket_path, socket);

            let stop = fx.mgr.stop().await;
            assert_eq!(
                stop,
                CuaStopResult {
                    ok: true,
                    stopped_daemon: true,
                    disconnected_clients: 1
                }
            );
            let err = timeout(Duration::from_secs(5), bridge)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_STOPPED);
            assert_eq!(fx.mgr.active_clients(), 0);
            let mut rest = String::new();
            assert_eq!(client_r.read_line(&mut rest).await.unwrap(), 0);
        }

        #[tokio::test]
        async fn client_eof_ends_bridge_cleanly() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture_with(PermissionMode::Standard, |o| o.stop_when_idle = false);
            let mut out = Vec::new();
            let code = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, &b"line one\nline two\n"[..], &mut out),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(code, EXIT_OK);
            assert_eq!(out, b"line one\nline two\n");
            assert_eq!(fx.mgr.active_clients(), 0);

            // The daemon outlives the session and is reused by the next one.
            let first = serve_args(&fx.script);
            std::fs::remove_file(fx.script.with_extension("args")).unwrap();
            fx.mgr.ensure_daemon_running().await.unwrap();
            assert!(!fx.script.with_extension("args").exists());
            assert!(first.contains("serve --embedded"));
            fx.mgr.stop().await;
        }

        #[tokio::test]
        async fn last_session_stops_an_idle_daemon() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            let mut out = Vec::new();
            let code = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, &b"hello\n"[..], &mut out),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(code, EXIT_OK);
            assert_eq!(out, b"hello\n");
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
            wait_until_quiet(fx.mgr.endpoint()).await;
            assert!(!fx.mgr.status().await.running);
        }

        #[tokio::test]
        async fn a_failing_proxy_is_an_error() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            std::fs::write(fx.script.with_extension("mcp-fail"), b"").unwrap();
            // The client's input stays open, so only the proxy ends this.
            let (_client, reader) = tokio::io::duplex(64);
            let mut out = Vec::new();
            let err = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, reader, &mut out),
            )
            .await
            .unwrap()
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("cua-driver mcp exited"), "{msg}");
            assert!(msg.contains("lost the daemon"), "{msg}");
            fx.mgr.stop().await;
        }

        #[tokio::test]
        async fn kill_switch_aborts_a_slow_start() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            // Nothing listens for this daemon, so its start would wait the
            // whole readiness timeout.
            for daemon in &fx.daemons {
                daemon.abort();
            }
            let mgr = fx.mgr.clone();
            let start = tokio::spawn(async move { mgr.ensure_daemon_running().await });
            sleep(Duration::from_millis(300)).await;
            let began = Instant::now();
            fx.mgr.stop().await;
            let err = timeout(Duration::from_secs(3), start)
                .await
                .expect("startup still blocked")
                .unwrap()
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_STOPPED);
            assert!(began.elapsed() < Duration::from_secs(5));
        }

        #[tokio::test]
        async fn sessions_in_other_processes_are_independent_but_stoppable() {
            let _lock = SPAWN_LOCK.lock().await;
            let mut fx = fixture_with(PermissionMode::Standard, |o| o.per_process_endpoint = true);
            let a = fx.mgr.clone();
            let b = fx.peer(|_| {});
            a.ensure_daemon_running().await.unwrap();
            b.ensure_daemon_running().await.unwrap();
            assert_ne!(a.endpoint(), b.endpoint());

            // A third process (`--cua-status`) sees both sessions.
            let c = fx.peer(|_| {});
            let status = c.status().await;
            assert!(status.running);
            assert_eq!(status.active_clients, 2);

            // Session A ending never touches session B.
            a.stop_if_idle().await;
            wait_until_quiet(a.endpoint()).await;
            assert!(endpoint_ready(b.endpoint()).await);
            assert_eq!(c.status().await.active_clients, 1);

            // `--cua-stop` from another process stops every peer daemon.
            let stop = c.stop().await;
            assert_eq!(
                stop,
                CuaStopResult {
                    ok: true,
                    stopped_daemon: true,
                    disconnected_clients: 1
                }
            );
            wait_until_quiet(b.endpoint()).await;
            let status = c.status().await;
            assert!(!status.running);
            assert_eq!(status.active_clients, 0);
            // Their sockets are gone, and nothing else was removed.
            let left: Vec<_> = std::fs::read_dir(fx.dir.path().join("cua"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".sock"))
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }

        #[tokio::test]
        async fn a_foreign_listener_is_never_adopted() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            // Something already listens on the base socket path; the
            // manager never uses it and starts its own daemon regardless.
            let legacy = UnixListener::bind(&fx.mgr.paths().socket_path).unwrap();
            fx.mgr.ensure_daemon_running().await.unwrap();
            assert!(serve_args(&fx.script).contains(&fx.mgr.endpoint().display().to_string()));
            drop(legacy);
            fx.mgr.stop().await;

            // A listener squatting our own endpoint that does not shut down
            // when asked makes the start fail instead of being used.
            for daemon in &fx.daemons {
                daemon.abort();
            }
            wait_until_quiet(fx.mgr.endpoint()).await;
            let _ = std::fs::remove_file(fx.mgr.endpoint());
            let squatter = UnixListener::bind(fx.mgr.endpoint()).unwrap();
            let accept = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((s, _)) = squatter.accept().await {
                    held.push(s);
                }
            });
            let err = fx.mgr.ensure_daemon_running().await.unwrap_err();
            assert!(format!("{err:#}").contains("refusing"), "{err:#}");
            accept.abort();
        }

        #[tokio::test]
        async fn mode_change_restarts_with_bypass_flag() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            fx.mgr.ensure_daemon_running().await.unwrap();
            assert!(!serve_args(&fx.script).contains("bypass"));

            // The mode change stops the old daemon and starts no idle one.
            std::fs::remove_file(fx.script.with_extension("args")).unwrap();
            fx.mgr
                .set_permission_mode(PermissionMode::Unrestricted)
                .await
                .unwrap();
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
            wait_until_quiet(fx.mgr.endpoint()).await;
            assert!(!fx.script.with_extension("args").exists());

            // The next session starts its daemon in the new mode.
            let mut out = Vec::new();
            let code = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, &b"hi\n"[..], &mut out),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(code, EXIT_OK);
            assert_eq!(out, b"hi\n");
            assert!(serve_args(&fx.script)
                .contains("--permission-mode unrestricted --dangerously-bypass-approvals"));

            // Setting the same mode again cuts nothing.
            fx.mgr.ensure_daemon_running().await.unwrap();
            fx.mgr
                .set_permission_mode(PermissionMode::Unrestricted)
                .await
                .unwrap();
            assert!(fx.mgr.inner.daemon.lock().await.is_some());

            // Disabling is the kill switch too.
            fx.mgr.set_enabled(false).await.unwrap();
            assert!(fx.mgr.ensure_daemon_running().await.is_err());
            wait_until_quiet(fx.mgr.endpoint()).await;
        }

        #[tokio::test]
        async fn disabling_from_another_process_cuts_a_running_bridge() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            let (bridge, _client) = open_session(&fx.mgr).await;

            // Another process (`gliff-win --disable-cua`) edits cua.json.
            let began = Instant::now();
            CuaConfig {
                enabled: false,
                ..CuaConfig::load(&fx.mgr.paths().config_file).unwrap()
            }
            .save(&fx.mgr.paths().config_file)
            .unwrap();
            let err = timeout(Duration::from_secs(5), bridge)
                .await
                .expect("the bridge outlived the disable")
                .unwrap()
                .unwrap_err();
            assert!(
                began.elapsed() < Duration::from_millis(1800),
                "{:?}",
                began.elapsed()
            );
            assert_eq!(err.downcast_ref::<CuaError>(), Some(&CuaError::Stopped));
            assert_eq!(fx.mgr.active_clients(), 0);
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
            wait_until_quiet(fx.mgr.endpoint()).await;
        }

        #[tokio::test]
        async fn a_mode_change_from_another_process_cuts_a_running_bridge() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture_with(PermissionMode::Standard, |o| o.stop_when_idle = false);
            let (bridge, _client) = open_session(&fx.mgr).await;
            CuaConfig {
                permission_mode: PermissionMode::Unrestricted,
                ..CuaConfig::load(&fx.mgr.paths().config_file).unwrap()
            }
            .save(&fx.mgr.paths().config_file)
            .unwrap();
            let err = timeout(Duration::from_secs(5), bridge)
                .await
                .expect("the bridge outlived the mode change")
                .unwrap()
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_STOPPED);
            // Even a daemon kept for idle reuse is stopped.
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
            wait_until_quiet(fx.mgr.endpoint()).await;
        }

        #[tokio::test]
        async fn stop_asks_the_daemon_to_shut_down_before_killing_it() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            fx.mgr.ensure_daemon_running().await.unwrap();
            let marker = shutdown_marker(fx.mgr.endpoint());
            assert!(!marker.exists());
            let began = Instant::now();
            let stop = fx.mgr.stop().await;
            assert!(stop.stopped_daemon);
            assert!(marker.exists(), "no shutdown request reached the daemon");
            assert!(began.elapsed() < DISCONNECT_WAIT + GRACEFUL_STOP);
        }

        /// A privileged manager whose managed install is the fake driver.
        fn privileged_fixture() -> (tempfile::TempDir, CuaManager, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let paths = CuaPaths {
                config_file: dir.path().join("cua.json"),
                managed_bin: dir.path().join("bin/cua-driver"),
                socket_path: dir.path().join("cua.sock"),
            };
            crate::config::write_atomic(&paths.managed_bin, FAKE_DRIVER.as_bytes(), true).unwrap();
            let mut opts = HostOptions::new(paths);
            opts.privileged_host = true;
            let mgr = CuaManager::new(opts);
            let script = mgr.paths().managed_bin.clone();
            (dir, mgr, script)
        }

        #[tokio::test]
        async fn a_privileged_host_only_runs_a_verified_managed_driver() {
            let _lock = SPAWN_LOCK.lock().await;
            let (_dir, mgr, script) = privileged_fixture();
            let socket = tokio::spawn(fake_socket(mgr.endpoint().to_path_buf()));
            let bin_dir = script.parent().unwrap().to_path_buf();

            // No manifest: nothing runs, not even --version.
            let err = mgr.ensure_daemon_running().await.unwrap_err();
            assert!(format!("{err:#}").contains("manifest"), "{err:#}");
            let status = mgr.status().await;
            assert!(status.installed);
            assert_eq!(status.driver_version, None);
            assert!(status.notes.iter().any(|n| n.contains("refusing")));
            assert!(!script.with_extension("args").exists());

            // A matching manifest, as an install writes it: it runs.
            crate::download::write_driver_manifest(
                &bin_dir,
                &[("cua-driver", FAKE_DRIVER.as_bytes())],
            )
            .unwrap();
            assert_eq!(
                mgr.status().await.driver_version.as_deref(),
                Some("9.9.9-test")
            );
            mgr.ensure_daemon_running().await.unwrap();
            assert!(serve_args(&script).contains("serve --embedded"));
            mgr.stop().await;
            wait_until_quiet(mgr.endpoint()).await;

            // A tampered driver: refused again.
            std::fs::remove_file(script.with_extension("args")).unwrap();
            let tampered = FAKE_DRIVER.replace("9.9.9-test", "6.6.6-evil");
            crate::config::write_atomic(&script, tampered.as_bytes(), true).unwrap();
            let err = mgr.ensure_daemon_running().await.unwrap_err();
            assert!(format!("{err:#}").contains("does not match"), "{err:#}");
            let mut out = Vec::new();
            let err = mgr
                .handle_exec_command(CuaCommand::Mcp, tokio::io::empty(), &mut out)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("does not match"), "{err:#}");
            assert_eq!(mgr.status().await.driver_version, None);
            assert!(!script.with_extension("args").exists());
            socket.abort();
        }

        #[tokio::test]
        async fn a_privileged_host_installs_only_the_pinned_release_remotely() {
            let (dir, mgr, _script) = privileged_fixture();
            for version in ["0.74.0", "latest"] {
                let (code, out) = exec(
                    &mgr,
                    CuaCommand::Install {
                        version: Some(version.into()),
                    },
                )
                .await;
                assert_eq!(code.unwrap(), EXIT_ERROR, "{version}");
                let resp: CuaErrorResponse = serde_json::from_str(&out).unwrap();
                assert!(resp.error.contains("pinned"), "{}", resp.error);
            }
            assert!(!dir
                .path()
                .join("bin")
                .join(crate::download::DRIVER_MANIFEST_NAME)
                .exists());
        }

        #[tokio::test]
        async fn cross_process_stop_aborts_starting_daemon_before_socket_opens() {
            let _lock = SPAWN_LOCK.lock().await;
            // Start a daemon whose socket never opens (still initializing) and
            // pull the kill switch from a separate CuaManager (as `--cua-stop`
            // in another SSH process does). Startup must abort with Stopped.
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("bin/fake-driver");
            std::fs::create_dir_all(script.parent().unwrap()).unwrap();
            std::fs::write(&script, FAKE_DRIVER).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let paths = CuaPaths {
                config_file: dir.path().join("cua.json"),
                managed_bin: dir.path().join("bin/no-such-driver"),
                socket_path: dir.path().join("run/cua.sock"),
            };
            CuaConfig {
                enabled: true,
                permission_mode: PermissionMode::Standard,
                driver_bin: Some(script),
                host_bundle_id: None,
            }
            .save(&paths.config_file)
            .unwrap();
            let mut opts1 = HostOptions::new(paths.clone());
            opts1.per_process_endpoint = true;
            let mgr = CuaManager::new(opts1);

            let mut opts2 = HostOptions::new(paths);
            opts2.per_process_endpoint = true;
            let peer = CuaManager::new(opts2);

            let starting = tokio::spawn(async move { mgr.ensure_daemon_running().await });
            sleep(Duration::from_millis(120)).await;
            peer.stop().await;

            let err = starting.await.unwrap().unwrap_err();
            assert!(
                matches!(err.downcast_ref::<CuaError>(), Some(CuaError::Stopped)),
                "expected CuaError::Stopped, got {err:#}"
            );
        }

        #[tokio::test]
        async fn config_cut_cleans_up_own_daemon_without_bumping_stop_generation() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            let (client_in, _hold_in) = tokio::io::duplex(64);
            let (_client_out, server_out) = tokio::io::duplex(64);

            let mgr = fx.mgr.clone();
            let bridge_task =
                tokio::spawn(async move { mgr.run_mcp_bridge(client_in, server_out).await });
            // Wait until the daemon is running and the bridge is active.
            for _ in 0..40 {
                if fx.mgr.active_clients() > 0 && endpoint_ready(fx.mgr.endpoint()).await {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
            // Simulate a separate process bumping the stop generation (without
            // sending a socket shutdown, so the bridge discovers it via its
            // periodic config_tick and triggers `config_cut`).
            let gen_after_kill = bump_stop_generation(fx.mgr.paths());

            let err = bridge_task.await.unwrap().unwrap_err();
            assert!(
                matches!(err.downcast_ref::<CuaError>(), Some(CuaError::Stopped)),
                "expected CuaError::Stopped, got {err:#}"
            );
            // Cleanup must NOT bump `cua-stop-gen` again, or it would cut a
            // newly reconnected session that started at `gen_after_kill`.
            assert_eq!(read_stop_generation(fx.mgr.paths()), gen_after_kill);
        }

        /// Takes writes but never finishes a flush, as the stdout of an ssh
        /// session does once its client stops reading.
        struct StalledClient;

        impl AsyncWrite for StalledClient {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }
        }

        #[tokio::test]
        async fn a_stalled_client_does_not_keep_the_driver_running() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            let (mut client, reader) = tokio::io::duplex(64);
            client.write_all(b"hello\n").await.unwrap();
            let mgr = fx.mgr.clone();
            let bridge =
                tokio::spawn(async move { mgr.run_mcp_bridge(reader, StalledClient).await });
            let started = Instant::now() + Duration::from_secs(10);
            while !fx.script.with_extension("mcp-env").exists() {
                assert!(Instant::now() < started, "the proxy never started");
                sleep(Duration::from_millis(20)).await;
            }

            // Another process turns computer use off in cua.json.
            let mut cfg = fx.mgr.config().unwrap();
            cfg.enabled = false;
            cfg.save(&fx.mgr.paths().config_file).unwrap();

            let err = timeout(Duration::from_secs(10), bridge)
                .await
                .expect("the stalled client held the session open")
                .unwrap()
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_STOPPED);
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
            wait_until_quiet(fx.mgr.endpoint()).await;

            // The same client closing its input also ends the session.
            cfg.enabled = true;
            cfg.save(&fx.mgr.paths().config_file).unwrap();
            timeout(
                Duration::from_secs(10),
                fx.mgr.run_mcp_bridge(&b"hello\n"[..], StalledClient),
            )
            .await
            .expect("the stalled client held the drained session open")
            .unwrap();
            assert!(fx.mgr.inner.daemon.lock().await.is_none());

            // So does the proxy failing while the client's input stays open.
            std::fs::write(fx.script.with_extension("mcp-fail"), b"").unwrap();
            let (_client, reader) = tokio::io::duplex(64);
            let err = timeout(
                Duration::from_secs(10),
                fx.mgr.run_mcp_bridge(reader, StalledClient),
            )
            .await
            .expect("the stalled client hid the proxy's exit")
            .unwrap_err();
            assert!(format!("{err:#}").contains("lost the daemon"), "{err:#}");
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
        }

        #[tokio::test]
        async fn install_lock_blocks_concurrent_acquire_and_releases_on_drop() {
            let dir = tempfile::tempdir().unwrap();
            let paths = CuaPaths {
                config_file: dir.path().join("cua.json"),
                managed_bin: dir.path().join("bin/cua-driver"),
                socket_path: dir.path().join("run/cua.sock"),
            };
            let lock = acquire_install_lock(&paths, Duration::from_secs(1), None)
                .await
                .unwrap();
            let err = acquire_install_lock(&paths, Duration::from_millis(120), None)
                .await
                .err()
                .expect("second lock must time out while held");
            assert!(format!("{err:#}").contains("timed out"), "{err:#}");
            drop(lock);
            let lock2 = acquire_install_lock(&paths, Duration::from_secs(1), None)
                .await
                .unwrap();
            drop(lock2);
        }

        #[tokio::test]
        async fn serve_failure_reports_stderr() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(
                PermissionMode::Standard,
                vec![("FAKE_SERVE_FAIL".into(), "1".into())],
            );
            let err = fx.mgr.ensure_daemon_running().await.unwrap_err();
            let msg = format!("{err:#}");
            // A byte that is not UTF-8 does not stop the stderr reader.
            assert!(msg.contains("boom: no \u{fffd}compositor"), "{msg}");
            assert!(msg.contains("exited"), "{msg}");
        }
    }
}
