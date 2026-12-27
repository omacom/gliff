//! Headless `gliff` protocol + `gliff-sw` H.264 decoder bridge for `herdr-app` PoC `native_surface`.
//!
//! Connects to a remote `gliff-server --stdio` over SSH, decodes video frames to BGRA8 via CPU
//! (`gliff-sw`), pushes them over `HSF1` to `<app_home>/native-surface.sock`, and forwards input +
//! resize events received over `HSI1` back to `gliff-server`.

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod clipboard;

use anyhow::{Context, bail};
use bytes::Bytes;
use clap::Parser;
use clipboard::Bridge;
use gliff_proto::clipboard::CHUNK;
use gliff_proto::{
    Axis, ChromaMode, ClientCaps, ClientMsg, ClipboardMsg, Codec, PROTOCOL_VERSION, ServerMsg,
    VideoPipeline, features, is_incompatible, version_mismatch,
};
use gliff_sw::{BgraFrame, Decoder};
use gliff_transport::clipboard::progress::Jobs;
use gliff_transport::clipboard::{Side, Transfers, outbound_channel};
use gliff_transport::{Framed, SshTarget, spawn_ssh};
use hypr_input::{Clipboard, ClipboardEvent};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, watch};

const HSF1_MAGIC: &[u8; 4] = b"HSF1";
const HSI1_MAGIC: &[u8; 4] = b"HSI1";
const NAME_FIELD_LEN: usize = 64;
const HSF1_HEADER_LEN: usize = 88;
const IDLE_DRAIN: Duration = Duration::from_millis(150);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(200);
const SOCKET_CONNECT_WAIT: Duration = Duration::from_secs(5);
const FIRST_KEYMAP_WAIT: Duration = Duration::from_secs(1);

#[derive(Parser, Debug)]
#[command(name = "gliff-embed", about = "Headless gliff client bridge for Herdr native_surface")]
struct Cli {
    /// SSH host target (e.g. `dorneles@omarchy-hp`).
    host: String,

    /// Path to `native-surface.sock` (defaults to `$HERDR_APP_HOME/native-surface.service` or `.sock`).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Target `native_surface(name)` slot (1..=63 bytes).
    #[arg(long, default_value = "gliff")]
    surface: String,

    /// Create a private headless output on the remote instead of mirroring the active display.
    #[arg(long, conflicts_with = "output")]
    headless: bool,

    /// Mirror a named remote output (e.g. `DP-1`).
    #[arg(long)]
    output: Option<String>,

    /// Remote `gliff-server` binary path.
    #[arg(long, default_value = "gliff-server")]
    server_bin: String,

    /// Disable bidirectional Wayland clipboard sync.
    #[arg(long)]
    no_clipboard: bool,

    /// Optional JSON status file updated during the session.
    #[arg(long)]
    status_file: Option<PathBuf>,

    /// Optional PID file written on startup and removed on exit.
    #[arg(long)]
    pid_file: Option<PathBuf>,

    /// Optional log file for tracing output.
    #[arg(long)]
    log_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamGeometry {
    stream_w: u32,
    stream_h: u32,
    scale_milli: u32,
}

#[derive(Debug, Serialize)]
struct StatusSnapshot<'a> {
    state: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fps: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    video: Option<&'a str>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InputEvent {
    PointerMove {
        nx: f64,
        ny: f64,
    },
    PointerButton {
        button: u32,
        pressed: bool,
    },
    PointerAxis {
        axis: String,
        value: f64,
        #[serde(default)]
        discrete: Option<i32>,
        #[serde(default)]
        stop: bool,
    },
    Key {
        keycode: u32,
        pressed: bool,
    },
    Resize {
        width: u32,
        height: u32,
        scale: f32,
    },
}

fn validate_host(host: &str) -> anyhow::Result<&str> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        bail!("host must not be empty");
    }
    if trimmed.starts_with('-') {
        bail!("host must not start with `-`");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("host contains whitespace or control characters");
    }
    Ok(trimmed)
}

fn validate_surface_name(name: &str) -> anyhow::Result<&str> {
    if name.is_empty() || name.len() >= NAME_FIELD_LEN || name.contains('\0') {
        bail!("surface name must be 1 to 63 bytes without NUL");
    }
    Ok(name)
}

fn resolve_socket_path(explicit: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let app_home = std::env::var_os("HERDR_APP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/herdr-app")))
        .context("cannot locate HERDR_APP_HOME or HOME")?;
    let service = app_home.join("native-surface.service");
    if let Ok(contents) = std::fs::read_to_string(&service) {
        let trimmed = contents.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Ok(app_home.join("native-surface.sock"))
}

fn build_hsf1_header(width: u32, height: u32, stride: u32, seq: u64, surface: &str) -> [u8; HSF1_HEADER_LEN] {
    let mut header = [0u8; HSF1_HEADER_LEN];
    header[0..4].copy_from_slice(HSF1_MAGIC);
    header[4..8].copy_from_slice(&width.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    header[12..16].copy_from_slice(&stride.to_le_bytes());
    header[16..24].copy_from_slice(&seq.to_le_bytes());
    let bytes = surface.as_bytes();
    let len = bytes.len().min(NAME_FIELD_LEN - 1);
    header[24..24 + len].copy_from_slice(&bytes[..len]);
    header
}

fn build_hsi1_header(surface: &str) -> [u8; 4 + NAME_FIELD_LEN] {
    let mut header = [0u8; 4 + NAME_FIELD_LEN];
    header[0..4].copy_from_slice(HSI1_MAGIC);
    let bytes = surface.as_bytes();
    let len = bytes.len().min(NAME_FIELD_LEN - 1);
    header[4..4 + len].copy_from_slice(&bytes[..len]);
    header
}

fn normalized_to_remote(nx: f64, ny: f64, geom: StreamGeometry) -> (f64, f64) {
    let w = geom.stream_w as f64;
    let h = geom.stream_h as f64;
    if w <= 0.0 || h <= 0.0 {
        return (0.0, 0.0);
    }
    let scale = (geom.scale_milli as f64 / 1000.0).max(0.01);
    let px = (nx.clamp(0.0, 1.0) * w).clamp(0.0, w);
    let py = (ny.clamp(0.0, 1.0) * h).clamp(0.0, h);
    (px / scale, py / scale)
}

fn write_status(path: Option<&Path>, snapshot: &StatusSnapshot<'_>) {
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_vec(snapshot) else {
        return;
    };
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn watch_local_keymap() -> watch::Receiver<String> {
    let (tx, rx) = watch::channel(String::new());
    let sink = Box::new(move |text: String| {
        tracing::debug!(bytes = text.len(), "local keymap updated");
        tx.send_replace(text);
    });
    if let Err(err) = hypr_input::watch_keymap(hypr_input::Target::default(), sink) {
        tracing::warn!(error = %err, "cannot watch local keymap; server will use default US");
    }
    rx
}

struct FrameSlot {
    latest: Mutex<Option<BgraFrame>>,
    closed: AtomicBool,
    wake: Condvar,
}

impl FrameSlot {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            closed: AtomicBool::new(false),
            wake: Condvar::new(),
        }
    }

    fn push(&self, frame: BgraFrame) {
        let mut slot = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(frame);
        self.wake.notify_one();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

fn spawn_frame_sender(
    socket: PathBuf,
    surface: String,
    slot: Arc<FrameSlot>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut stream = loop {
            match StdUnixStream::connect(&socket) {
                Ok(s) => break s,
                Err(err) => {
                    if shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    tracing::debug!(error = %err, "waiting for native-surface.sock for HSF1");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };

        let mut seq = 1u64;
        loop {
            let frame = {
                let mut guard = slot.latest.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(frame) = guard.take() {
                        break frame;
                    }
                    if slot.closed.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    guard = slot.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            };

            let stride = frame.width.saturating_mul(4);
            let header = build_hsf1_header(frame.width, frame.height, stride, seq, &surface);
            if stream.write_all(&header).is_err() || stream.write_all(&frame.pixels).is_err() {
                tracing::info!("HSF1 socket closed; stopping gliff-embed");
                shutdown.store(true, Ordering::Release);
                shutdown_notify.notify_waiters();
                return;
            }
            let mut ack = [0u8; 8];
            if stream.read_exact(&mut ack).is_err() {
                tracing::info!("HSF1 ack failed; stopping gliff-embed");
                shutdown.store(true, Ordering::Release);
                shutdown_notify.notify_waiters();
                return;
            }
            seq = seq.wrapping_add(1);
        }
    })
}

async fn connect_unix_with_wait(path: &Path, timeout: Duration) -> anyhow::Result<UnixStream> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match UnixStream::connect(path).await {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err).with_context(|| {
                        format!("could not connect to native surface socket {}", path.display())
                    });
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn run_input_receiver(
    socket: PathBuf,
    surface: String,
    out_tx: mpsc::UnboundedSender<(ClientMsg, Bytes)>,
    geometry: Arc<Mutex<StreamGeometry>>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
) {
    let mut stream = match connect_unix_with_wait(&socket, SOCKET_CONNECT_WAIT).await {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(error = %err, "HSI1 connect failed");
            shutdown.store(true, Ordering::Release);
            shutdown_notify.notify_waiters();
            return;
        }
    };

    let init = build_hsi1_header(&surface);
    if let Err(err) = stream.write_all(&init).await {
        tracing::error!(error = %err, "HSI1 handshake failed");
        shutdown.store(true, Ordering::Release);
        shutdown_notify.notify_waiters();
        return;
    }

    let mut lines = BufReader::new(stream).lines();
    let mut pending_resize: Option<(u32, u32, f32)> = None;
    let mut last_sent_resize: Option<(u32, u32, u32)> = None;
    let resize_timer = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(resize_timer);

    loop {
        tokio::select! {
            _ = shutdown_notify.notified(), if shutdown.load(Ordering::Acquire) => break,
            _ = &mut resize_timer, if pending_resize.is_some() => {
                if let Some((width, height, scale)) = pending_resize.take() {
                    let key = (width, height, (scale * 1000.0).round() as u32);
                    if width >= 64 && height >= 64 && last_sent_resize != Some(key) {
                        last_sent_resize = Some(key);
                        let _ = out_tx.send((
                            ClientMsg::Resize { width, height, scale },
                            Bytes::new(),
                        ));
                    }
                }
            }
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let Ok(ev) = serde_json::from_str::<InputEvent>(&line) else {
                            tracing::debug!(line = %line, "ignoring malformed input event");
                            continue;
                        };
                        match ev {
                            InputEvent::PointerMove { nx, ny } => {
                                let geom = *geometry.lock().unwrap_or_else(|e| e.into_inner());
                                let (x, y) = normalized_to_remote(nx, ny, geom);
                                let _ = out_tx.send((ClientMsg::PointerMotion { x, y }, Bytes::new()));
                            }
                            InputEvent::PointerButton { button, pressed } => {
                                let _ = out_tx.send((ClientMsg::PointerButton { button, pressed }, Bytes::new()));
                            }
                            InputEvent::PointerAxis { axis, value, discrete, stop } => {
                                let axis = match axis.as_str() {
                                    "horizontal" => Axis::Horizontal,
                                    _ => Axis::Vertical,
                                };
                                let _ = out_tx.send((
                                    ClientMsg::PointerAxis { axis, value, discrete, stop },
                                    Bytes::new(),
                                ));
                            }
                            InputEvent::Key { keycode, pressed } => {
                                let _ = out_tx.send((ClientMsg::Key { keycode, pressed }, Bytes::new()));
                            }
                            InputEvent::Resize { width, height, scale } => {
                                if width >= 64 && height >= 64 {
                                    pending_resize = Some((width, height, scale));
                                    resize_timer.as_mut().reset(tokio::time::Instant::now() + RESIZE_DEBOUNCE);
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => {
                        tracing::info!("HSI1 stream ended; shutting down gliff-embed");
                        shutdown.store(true, Ordering::Release);
                        shutdown_notify.notify_waiters();
                        break;
                    }
                }
            }
        }
    }
}

fn pipeline_label(pipeline: Option<VideoPipeline>) -> String {
    let server = pipeline.map_or("?", |p| match p {
        VideoPipeline::Gpu => "GPU",
        VideoPipeline::Cpu => "CPU",
    });
    format!("{server}->CPU")
}

async fn run_session(cli: &Cli, socket: PathBuf) -> anyhow::Result<()> {
    let host = validate_host(&cli.host)?;
    let surface = validate_surface_name(&cli.surface)?.to_owned();
    let status_file = cli.status_file.clone();

    write_status(
        status_file.as_deref(),
        &StatusSnapshot {
            state: "connecting",
            message: Some("Connecting via SSH..."),
            width: None,
            height: None,
            fps: None,
            video: None,
        },
    );

    let mut target = SshTarget::new(host);
    target.server_bin = cli.server_bin.clone();
    target.server_args = match (&cli.output, cli.headless) {
        (Some(name), _) => vec!["--output".into(), name.clone()],
        (None, true) => vec!["--headless".into()],
        (None, false) => Vec::new(),
    };

    let ssh = spawn_ssh(&target).with_context(|| format!("failed to spawn ssh to {host}"))?;
    let mut reader = Framed::new(ssh.stdout);
    let mut writer = Framed::new(ssh.stdin);
    let _child = ssh.child;

    let mut keymap = watch_local_keymap();
    let _ = tokio::time::timeout(FIRST_KEYMAP_WAIT, keymap.wait_for(|k| !k.is_empty())).await;
    let first_keymap = keymap.borrow_and_update().clone();

    let caps = ClientCaps {
        codecs: vec![Codec::H264],
        max_width: 3840,
        max_height: 2160,
        chroma: vec![ChromaMode::Single420],
        features: features(),
    };

    writer
        .write_msg(&ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            keymap: first_keymap,
            caps,
        })
        .await?;

    let mut got_ack = false;
    let (mut cfg_stream, mut cfg_chroma, mut cfg_scale_milli, mut pipeline) = loop {
        match reader.read_msg::<ServerMsg>().await? {
            ServerMsg::HelloAck { version, .. } => {
                if version != PROTOCOL_VERSION {
                    bail!("{}", version_mismatch(PROTOCOL_VERSION, version));
                }
                got_ack = true;
            }
            ServerMsg::Ping { t } => writer.write_msg(&ClientMsg::Pong { t }).await?,
            ServerMsg::StreamConfig {
                width,
                height,
                chroma,
                scale_milli,
                pipeline,
                ..
            } if got_ack => {
                break ((width, height), chroma, scale_milli, pipeline);
            }
            ServerMsg::Error { code, message, .. } if is_incompatible(code) => {
                bail!("{message}");
            }
            ServerMsg::Error { code, message, .. } => {
                bail!("server error {code}: {message}");
            }
            other => bail!("unexpected handshake message: {other:?}"),
        }
    };

    let mut decoder = Decoder::new(cfg_chroma == ChromaMode::Dual420, cfg_stream.0, cfg_stream.1)?;
    let mut video_label = pipeline_label(pipeline);
    let shared_geom = Arc::new(Mutex::new(StreamGeometry {
        stream_w: cfg_stream.0,
        stream_h: cfg_stream.1,
        scale_milli: cfg_scale_milli,
    }));

    write_status(
        status_file.as_deref(),
        &StatusSnapshot {
            state: "connected",
            message: Some("Connected"),
            width: Some(cfg_stream.0),
            height: Some(cfg_stream.1),
            fps: None,
            video: Some(&video_label),
        },
    );

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<(ClientMsg, Bytes)>();
    let mut writes = tokio::spawn(async move {
        while let Some((msg, payload)) = out_rx.recv().await {
            if payload.is_empty() {
                writer.write_msg(&msg).await?;
            } else {
                writer.write_msg_with_payloads(&msg, &[&payload]).await?;
            }
        }
        Ok::<(), gliff_transport::Error>(())
    });

    let (clip_ev_tx, mut clip_ev_rx) = mpsc::unbounded_channel::<ClipboardEvent>();
    let clipboard_bridge = if !cli.no_clipboard {
        let compositor_clip = Clipboard::start(
            hypr_input::Target::default(),
            Box::new(move |ev| {
                let _ = clip_ev_tx.send(ev);
            }),
        )
        .map_err(|err| tracing::warn!(error = %err, "clipboard bridge unavailable"))
        .ok();
        let (clip_out_tx, mut clip_out_rx) = outbound_channel();
        let clip_fwd_tx = out_tx.clone();
        tokio::task::spawn_local(async move {
            while let Some((m, payload)) = clip_out_rx.recv().await {
                if clip_fwd_tx.send((ClientMsg::from(m), payload)).is_err() {
                    break;
                }
            }
        });
        let jobs = Jobs::new(|id, progress| {
            tracing::debug!(id, label = %progress.label, state = ?progress.state, "clipboard transfer");
        });
        Some(Bridge::new(
            Transfers::new(clip_out_tx, Side::Client),
            jobs,
            compositor_clip,
        ))
    } else {
        None
    };

    let frame_slot = Arc::new(FrameSlot::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_notify = Arc::new(Notify::new());
    let frame_thread = spawn_frame_sender(
        socket.clone(),
        surface.clone(),
        Arc::clone(&frame_slot),
        Arc::clone(&shutdown),
        Arc::clone(&shutdown_notify),
    );
    let input_task = tokio::spawn(run_input_receiver(
        socket,
        surface,
        out_tx.clone(),
        Arc::clone(&shared_geom),
        Arc::clone(&shutdown),
        Arc::clone(&shutdown_notify),
    ));

    // Forward local compositor keymap changes.
    {
        let out_tx = out_tx.clone();
        let mut keymap = keymap.clone();
        tokio::spawn(async move {
            while keymap.changed().await.is_ok() {
                let text = keymap.borrow_and_update().clone();
                if out_tx
                    .send((ClientMsg::Keymap { keymap: text }, Bytes::new()))
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut in_decoder: VecDeque<StreamGeometry> = VecDeque::new();
    let mut drain_at = tokio::time::Instant::now() + IDLE_DRAIN;
    let mut frames_since = 0u32;
    let mut last_report = Instant::now();

    let session_result: anyhow::Result<()> = loop {
        if shutdown.load(Ordering::Acquire) {
            break Ok(());
        }
        let msg = tokio::select! {
            read = reader.read_msg::<ServerMsg>() => match read {
                Ok(msg) => msg,
                Err(gliff_transport::Error::Closed) => break Ok(()),
                Err(err) => break Err(err.into()),
            },
            written = &mut writes => {
                match written {
                    Ok(Ok(())) => break Ok(()),
                    Ok(Err(err)) => break Err(err.into()),
                    Err(err) => break Err(err.into()),
                }
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM; shutting down gliff-embed");
                break Ok(());
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received SIGINT; shutting down gliff-embed");
                break Ok(());
            }
            _ = shutdown_notify.notified() => break Ok(()),
            Some(ev) = clip_ev_rx.recv(), if clipboard_bridge.is_some() => {
                if let Some(bridge) = &clipboard_bridge {
                    bridge.on_compositor_event(ev);
                }
                continue;
            }
            _ = tokio::time::sleep_until(drain_at), if decoder.has_pending() => {
                drain_at = tokio::time::Instant::now() + IDLE_DRAIN;
                match decoder.flush() {
                    Ok(Some(frame)) => {
                        let geom = in_decoder.pop_front().unwrap_or(StreamGeometry {
                            stream_w: cfg_stream.0,
                            stream_h: cfg_stream.1,
                            scale_milli: cfg_scale_milli,
                        });
                        *shared_geom.lock().unwrap_or_else(|e| e.into_inner()) = geom;
                        frame_slot.push(frame);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "idle flush failed; requesting keyframe");
                        in_decoder.clear();
                        let _ = out_tx.send((ClientMsg::RequestKeyframe, Bytes::new()));
                    }
                }
                continue;
            }
        };

        match msg {
            ServerMsg::VideoFrame {
                frame_id,
                data_len,
                aux_len,
                ..
            } => {
                let main = reader.read_payload(data_len).await?;
                let aux = if aux_len > 0 {
                    reader.read_payload(aux_len).await?
                } else {
                    Bytes::new()
                };
                drain_at = tokio::time::Instant::now() + IDLE_DRAIN;
                in_decoder.push_back(StreamGeometry {
                    stream_w: cfg_stream.0,
                    stream_h: cfg_stream.1,
                    scale_milli: cfg_scale_milli,
                });
                let decoded = decoder.decode(&main, &aux);
                let _ = out_tx.send((
                    ClientMsg::FrameAck {
                        frame_id,
                        decoded_at_ms: now_ms(),
                    },
                    Bytes::new(),
                ));
                match decoded {
                    Ok(Some(frame)) => {
                        let geom = in_decoder.pop_front().unwrap_or(StreamGeometry {
                            stream_w: cfg_stream.0,
                            stream_h: cfg_stream.1,
                            scale_milli: cfg_scale_milli,
                        });
                        *shared_geom.lock().unwrap_or_else(|e| e.into_inner()) = geom;
                        frame_slot.push(frame);
                        frames_since += 1;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "decode error; requesting keyframe");
                        in_decoder.clear();
                        let _ = out_tx.send((ClientMsg::RequestKeyframe, Bytes::new()));
                    }
                }
                if last_report.elapsed() >= Duration::from_secs(1) {
                    let secs = last_report.elapsed().as_secs_f32().max(0.001);
                    let fps = frames_since as f32 / secs;
                    frames_since = 0;
                    last_report = Instant::now();
                    let geom = *shared_geom.lock().unwrap_or_else(|e| e.into_inner());
                    write_status(
                        status_file.as_deref(),
                        &StatusSnapshot {
                            state: "connected",
                            message: None,
                            width: Some(geom.stream_w),
                            height: Some(geom.stream_h),
                            fps: Some((fps * 10.0).round() / 10.0),
                            video: Some(&video_label),
                        },
                    );
                }
            }
            ServerMsg::StreamConfig {
                width,
                height,
                chroma,
                scale_milli,
                pipeline: next_pipe,
                ..
            } => {
                let rebuild = (width, height) != cfg_stream || chroma != cfg_chroma;
                cfg_stream = (width, height);
                cfg_chroma = chroma;
                cfg_scale_milli = scale_milli;
                pipeline = next_pipe;
                video_label = pipeline_label(pipeline);
                if rebuild {
                    decoder = Decoder::new(chroma == ChromaMode::Dual420, width, height)?;
                    in_decoder.clear();
                }
                write_status(
                    status_file.as_deref(),
                    &StatusSnapshot {
                        state: "connected",
                        message: None,
                        width: Some(cfg_stream.0),
                        height: Some(cfg_stream.1),
                        fps: None,
                        video: Some(&video_label),
                    },
                );
            }
            ServerMsg::Ping { t } => {
                let _ = out_tx.send((ClientMsg::Pong { t }, Bytes::new()));
            }
            ServerMsg::Error { code, message, .. } => {
                break Err(anyhow::anyhow!("server error {code}: {message}"));
            }
            other => {
                if let (Some(bridge), Ok(clip)) = (&clipboard_bridge, other.into_clipboard()) {
                    let payload = match &clip {
                        ClipboardMsg::Data { data_len, .. } => {
                            if *data_len > CHUNK as u32 {
                                break Err(anyhow::anyhow!(
                                    "clipboard chunk of {data_len} bytes exceeds limit"
                                ));
                            }
                            reader.read_payload(*data_len).await?
                        }
                        _ => Bytes::new(),
                    };
                    bridge.on_peer_msg(clip, payload);
                }
            }
        }
    };

    let _ = out_tx.send((ClientMsg::Bye, Bytes::new()));
    shutdown.store(true, Ordering::Release);
    shutdown_notify.notify_waiters();
    frame_slot.close();
    input_task.abort();
    let _ = frame_thread.join();

    if let Err(err) = &session_result {
        let msg = err.to_string();
        write_status(
            status_file.as_deref(),
            &StatusSnapshot {
                state: "error",
                message: Some(&msg),
                width: None,
                height: None,
                fps: None,
                video: None,
            },
        );
    } else {
        write_status(
            status_file.as_deref(),
            &StatusSnapshot {
                state: "closed",
                message: Some("Disconnected"),
                width: None,
                height: None,
                fps: None,
                video: None,
            },
        );
    }

    session_result
}

fn init_tracing(log_file: Option<&Path>) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if let Some(path) = log_file {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
        {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .init();
            return;
        }
    }
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.log_file.as_deref());

    let socket = resolve_socket_path(cli.socket.as_deref())?;
    if let Some(pid_path) = &cli.pid_file {
        if let Some(parent) = pid_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(pid_path, format!("{}\n", std::process::id()));
    }

    let local = tokio::task::LocalSet::new();
    let res = local.run_until(run_session(&cli, socket)).await;

    if let Some(pid_path) = &cli.pid_file {
        let _ = std::fs::remove_file(pid_path);
    }
    if let Err(err) = &res {
        write_status(
            cli.status_file.as_deref(),
            &StatusSnapshot {
                state: "error",
                message: Some(&err.to_string()),
                width: None,
                height: None,
                fps: None,
                video: None,
            },
        );
        tracing::error!(error = %err, "gliff-embed session exited with error");
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_validation_rejects_flags_and_whitespace() {
        assert!(validate_host("").is_err());
        assert!(validate_host("-oProxyCommand=id").is_err());
        assert!(validate_host("user host").is_err());
        assert!(validate_host("dorneles@omarchy-hp").is_ok());
    }

    #[test]
    fn hsf1_header_encodes_geometry_and_name() {
        let h = build_hsf1_header(1920, 1080, 7680, 99, "gliff-poc");
        assert_eq!(&h[0..4], b"HSF1");
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 1920);
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 1080);
        assert_eq!(u32::from_le_bytes(h[12..16].try_into().unwrap()), 7680);
        assert_eq!(u64::from_le_bytes(h[16..24].try_into().unwrap()), 99);
        assert_eq!(&h[24..33], b"gliff-poc");
        assert_eq!(h[33], 0);
    }

    #[test]
    fn hsi1_input_parses_all_event_variants() {
        let cases = [
            r#"{"type":"pointer_move","nx":0.5,"ny":0.25}"#,
            r#"{"type":"pointer_button","button":272,"pressed":true}"#,
            r#"{"type":"pointer_axis","axis":"vertical","value":15.0,"discrete":1,"stop":false}"#,
            r#"{"type":"key","keycode":28,"pressed":true}"#,
            r#"{"type":"resize","width":1280,"height":720,"scale":2.0}"#,
        ];
        for json in cases {
            let parsed: InputEvent = serde_json::from_str(json).expect("valid input event");
            match parsed {
                InputEvent::PointerMove { nx, ny } => assert_eq!((nx, ny), (0.5, 0.25)),
                InputEvent::PointerButton { button, pressed } => assert_eq!((button, pressed), (272, true)),
                InputEvent::PointerAxis { axis, value, discrete, stop } => {
                    assert_eq!(axis, "vertical");
                    assert_eq!(value, 15.0);
                    assert_eq!(discrete, Some(1));
                    assert!(!stop);
                }
                InputEvent::Key { keycode, pressed } => assert_eq!((keycode, pressed), (28, true)),
                InputEvent::Resize { width, height, scale } => assert_eq!((width, height, scale), (1280, 720, 2.0)),
            }
        }
    }

    #[test]
    fn normalized_to_remote_applies_scale_milli_and_clamps() {
        let geom = StreamGeometry {
            stream_w: 1920,
            stream_h: 1080,
            scale_milli: 2000,
        };
        let (x, y) = normalized_to_remote(0.5, 0.5, geom);
        assert!((x - 480.0).abs() < 1e-6);
        assert!((y - 270.0).abs() < 1e-6);

        let (cx, cy) = normalized_to_remote(1.5, -0.2, geom);
        assert!((cx - 960.0).abs() < 1e-6);
        assert_eq!(cy, 0.0);
    }

    #[test]
    fn cli_parses_no_clipboard_flag() {
        let with_clip = Cli::try_parse_from(["gliff-embed", "dorneles@omarchy-hp"]).unwrap();
        assert!(!with_clip.no_clipboard);
        let no_clip =
            Cli::try_parse_from(["gliff-embed", "--no-clipboard", "dorneles@omarchy-hp"]).unwrap();
        assert!(no_clip.no_clipboard);
    }
}
