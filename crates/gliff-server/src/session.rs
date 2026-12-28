//! One client session: output setup, the capture/encode/send loop, and input.

use std::future::Future;
use std::ops::{ControlFlow, Deref, DerefMut};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use bytes::Bytes;
use gliff_proto::clipboard::CHUNK;
use gliff_proto::{
    features, version_mismatch, ChromaMode, ClientCaps, ClientMsg, ClipboardMsg, Codec, Greeting,
    OutputInfo as ProtoOutput, Rect, ServerMsg, SessionInfo, VideoPipeline, ERROR_ENDED_BY_HOST,
    ERROR_NO_CHROMA, ERROR_NO_CODEC, ERROR_SETUP, ERROR_VERSION, FEATURE_CLIENT_REPEAT,
    PROTOCOL_VERSION,
};
use gliff_sw::VideoMode;
use gliff_transport::clipboard::progress::Jobs;
use gliff_transport::clipboard::{outbound_channel, Side, Transfers};
use gliff_transport::Framed;
use gliff_vk::{DmabufPlane, EncodedFrame, Encoder, EncoderSettings, Gpu};

use crate::rate::{cpu_rate_update_due, Ladder, LinkEstimator, RateController, CPU_MAX_BITRATE};
use crate::writer::Writer;
use hypr_capture::{CaptureConfig, CaptureEvent, CaptureMode, CapturedFrame, Capturer, SizeLimit};
use hypr_input::{Axis as InAxis, Clipboard, ClipboardEvent, Input, InputCmd, InputConfig};
use hypr_wl::Target;

use crate::clipboard::Bridge;
use crate::notify;

pub struct Config {
    pub target: Target,
    pub output: Option<String>,
    pub render_node: PathBuf,
    pub low_bandwidth: bool,
    pub bitrate: Option<u32>,
    pub video: VideoMode,
    /// Dual-stream 4:4:4 on the CPU tier too (it defaults to Single420).
    pub full_chroma: bool,
    /// What the capture ring is made of; `Shm` implies the CPU tier.
    pub capture: CaptureMode,
}

/// Events from the capture thread.
enum Incoming {
    Frame(CapturedFrame),
    Cursor {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        argb: Vec<u8>,
    },
    CursorPos {
        x: f64,
        y: f64,
        visible: bool,
    },
    Stopped,
    Error(String),
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Serve one client until it leaves or `shutdown` resolves. On shutdown the
/// client is told not to reconnect, and the session ends in order with `Ok`.
pub async fn run<R, W, S>(rd: R, wr: W, cfg: Config, shutdown: S) -> Result<()>
where
    R: AsyncRead + Unpin + 'static,
    W: AsyncWrite + Unpin + 'static,
    S: Future<Output = ()>,
{
    let mut shutdown = std::pin::pin!(shutdown);
    let mut reader = Framed::new(rd);
    let mut writer = Framed::new(wr);

    let (keymap, caps) = tokio::select! {
        hello = handshake(&mut reader, &mut writer) => hello?,
        () = &mut shutdown => {
            tracing::info!("session ended by signal");
            let _ = tokio::time::timeout(END_NOTICE_TIMEOUT, writer.write_msg(&ended_by_host())).await;
            return Ok(());
        }
    };
    if !caps.codecs.contains(&Codec::H264) {
        writer
            .write_msg(&ServerMsg::error(
                ERROR_NO_CODEC,
                "No video codec in common",
            ))
            .await?;
        anyhow::bail!("client advertises no codec this server speaks");
    }
    if !caps.chroma.contains(&ChromaMode::Dual420) && !caps.chroma.contains(&ChromaMode::Single420)
    {
        writer
            .write_msg(&ServerMsg::error(
                ERROR_NO_CHROMA,
                "No chroma mode in common",
            ))
            .await?;
        anyhow::bail!("client advertises no chroma mode this server speaks");
    }

    let instance = report_setup(
        &mut writer,
        shutdown.as_mut(),
        cfg.target.instance().context("find Hyprland instance"),
    )
    .await?;
    let output = report_setup(
        &mut writer,
        shutdown.as_mut(),
        setup_output(&instance, &cfg, &caps),
    )
    .await?;
    tracing::info!(output = %output.name, output.width, output.height, headless = output.is_headless(), "session output ready");

    let video = VideoTier::open(cfg.video, cfg.capture, &cfg.render_node);
    let codec = Codec::H264;
    writer
        .write_msg(&ServerMsg::HelloAck {
            version: PROTOCOL_VERSION,
            session: SessionInfo {
                headless: output.is_headless(),
                output: output.name.clone(),
            },
            outputs: vec![ProtoOutput {
                name: output.name.clone(),
                width: output.width,
                height: output.height,
                scale_milli: (output.scale * 1000.0).round() as u32,
            }],
            features: features(),
        })
        .await?;
    let ladder = Ladder::new(START_LEVEL);
    let start_fps = ladder.level().fps_cap.min(MAX_FPS);
    let fps_cmd = start_fps;
    let on_gpu = matches!(video, VideoTier::Gpu(_));
    let started = match VideoStart::open(video, &cfg, &caps, &output, fps_cmd) {
        Ok(start) => Ok(start),
        Err(e) if on_gpu => {
            tracing::warn!(error = %format!("{e:#}"), "cannot start the GPU video pipeline; falling back to the CPU pipeline");
            VideoStart::open(VideoTier::Cpu, &cfg, &caps, &output, fps_cmd)
        }
        Err(e) => Err(e),
    };
    let VideoStart {
        video,
        chroma,
        stream,
        encoder_max,
        ctl,
        settings,
        encoder,
    } = report_setup(&mut writer, shutdown.as_mut(), started).await?;
    // Pipelined behind HelloAck, never waited on: the Pong seeds the
    // round-trip estimate, usually before the first frame ack arrives.
    writer.write_msg(&ServerMsg::Ping { t: now_ms() }).await?;
    writer
        .write_msg(&stream_config(
            codec,
            chroma,
            video.pipeline(),
            &output,
            stream,
            stream,
            start_fps,
        ))
        .await?;

    let (cap_tx, mut cap_rx) = mpsc::unbounded_channel();
    // The GPU tier imports the captured dmabuf, so it cannot take the wl_shm
    // ring the CPU tier falls back to when no linear dmabuf is offered.
    let allow_shm = !matches!(video, VideoTier::Gpu(_));
    let capturer = report_setup(
        &mut writer,
        shutdown.as_mut(),
        start_capture(
            &cfg.target,
            &output.name,
            &cfg.render_node,
            cfg.capture,
            allow_shm,
            output.is_headless(),
            cap_tx,
        ),
    )
    .await?;

    let client_repeat = caps.features.iter().any(|f| f == FEATURE_CLIENT_REPEAT);
    let input = report_setup(
        &mut writer,
        shutdown.as_mut(),
        start_input(&cfg.target, &output.name, &keymap, client_repeat),
    )
    .await?;
    input.send(output.logical_extent()).ok();
    if output.is_headless() {
        // Focus follows the pointer, so put it on the new screen right away:
        // otherwise the first launched window lands on the remote's own screen.
        let InputCmd::SetExtent { width, height } = output.logical_extent() else {
            unreachable!()
        };
        input
            .send(InputCmd::Motion {
                x: width as f64 / 2.0,
                y: height as f64 / 2.0,
            })
            .ok();
    }

    let (clip_ev_tx, mut clip_ev_rx) = mpsc::unbounded_channel::<ClipboardEvent>();
    let compositor_clipboard = Clipboard::start(
        cfg.target.clone(),
        Box::new(move |ev| {
            let _ = clip_ev_tx.send(ev);
        }),
    )
    .map_err(|e| tracing::warn!(error = %e, "clipboard bridge unavailable"))
    .ok();
    let (clip_out_tx, mut clip_out_rx) = outbound_channel();
    let (report_tx, cancel_rx) = notify::start();
    let jobs = Jobs::new(move |id, progress| {
        let _ = report_tx.send((id, progress));
    });
    notify::forward_cancels(cancel_rx, jobs.clone());
    let clipboard = Bridge::new(
        Transfers::new(clip_out_tx, Side::Server),
        jobs,
        compositor_clipboard,
    );

    let mut msg_rx = spawn_reader(reader);
    let (writer, mut write_reports) = Writer::spawn(writer);

    capturer.request_frame().ok();
    let first_frame_deadline =
        tokio::time::Instant::from_std(Instant::now() + FIRST_FRAME_DEADLINE);
    let mut clip_open = true;
    let mut session = Session {
        writer,
        video,
        instance,
        output: ServedOutput {
            output,
            capturer: Some(capturer),
            input: Some(input),
        },
        stream,
        encoder_max,
        gpu_encoded: false,
        require_shm: false,
        client_extent: (caps.max_width, caps.max_height),
        caps,
        link: LinkEstimator::new(),
        ctl,
        codec,
        chroma,
        settings,
        encoder,
        pending: None,
        capture_asked: true,
        blocked_noted: false,
        frame_id: 0,
        want_keyframe: true,
        fps_cmd,
        encode_us: 0.0,
        next_send_at: Instant::now(),
        next_mode_set_at: Instant::now(),
        last_frame: None,
        refines: MAX_REFINES,
        next_refine_at: Instant::now(),
        recaptured: false,
        idle_capture_at: None,
        last_active_at: Instant::now(),
        gpu_bands: gliff_sw::convert::BandHashes::default(),
        gpu_hash_enabled: true,
        gpu_hash_slow_streak: 0,
        gpu_hash_paused_until: None,
        last_refine_bitrate: 0,
        ladder,
        base_stream: stream,
        base_chroma: chroma,
        sent_fps_cap: start_fps,
        cursor_shape_id: 0,
    };

    loop {
        let flow = tokio::select! {
            msg = msg_rx.recv() => match msg {
                Some(Inbound::Msg(msg)) => session.on_client_msg(msg).await?,
                Some(Inbound::Clipboard(msg, payload)) => {
                    // A host copy already queued counts before a client offer that crossed it.
                    while let Ok(ev) = clip_ev_rx.try_recv() {
                        clipboard.on_compositor_event(ev);
                    }
                    clipboard.on_peer_msg(msg, payload);
                    ControlFlow::Continue(())
                }
                None => {
                    tracing::info!("client disconnected");
                    ControlFlow::Break(())
                }
            },
            // A signal during setup waits here too, so it also ends in order.
            () = &mut shutdown => {
                tracing::info!("session ended by signal");
                session.writer.send(ended_by_host(), Vec::new());
                if !session.writer.drain(&mut write_reports, END_NOTICE_TIMEOUT).await {
                    tracing::warn!("cannot tell the client that the host ended the session");
                }
                ControlFlow::Break(())
            }
            out = clip_out_rx.recv() => {
                if let Some((msg, payload)) = out {
                    session.writer.send(ServerMsg::from(msg), vec![payload.to_vec()]);
                }
                ControlFlow::Continue(())
            }
            // Disarmed once the sender is gone (clipboard bridge failed or
            // ended), or a closed channel would keep this arm always ready.
            ev = clip_ev_rx.recv(), if clip_open => {
                match ev {
                    Some(ev) => clipboard.on_compositor_event(ev),
                    None => clip_open = false,
                }
                ControlFlow::Continue(())
            }
            ev = cap_rx.recv() => session.on_capture(ev)?,
            report = write_reports.recv() => {
                let elapsed = report.context("writer task ended")??;
                // A write that took longer than a frame interval means the
                // socket, not the byte cap, was the bottleneck.
                if elapsed > session.frame_interval() {
                    session.ctl.note_writer_blocked();
                }
                ControlFlow::Continue(())
            }
            // The one-shot first-frame rescue: a static screen produces no
            // damage, so the capture never completes; retry it once with
            // full damage.
            _ = tokio::time::sleep_until(first_frame_deadline),
                if session.frame_id == 0 && !session.recaptured =>
            {
                tracing::info!("no first frame yet; recapturing with full damage");
                session.recaptured = true;
                session.capturer().recapture().ok();
                ControlFlow::Continue(())
            }
            // The refinement timer: fires when the screen is still and the
            // last frame can be re-encoded toward sharp.
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(session.refine_wake())),
                if session.can_refine() =>
            {
                ControlFlow::Continue(())
            }
            // The pace timer: fires when a frame waits only on the cadence.
            // The guard must not test the deadline itself, or the arm would
            // disarm exactly while waiting for it.
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(session.next_send_at)),
                if session.pending.is_some() && session.link_has_room() =>
            {
                ControlFlow::Continue(())
            }
            // Idle capture backoff: on a static screen where the compositor
            // still commits frames, pace checks below Hyprland's 500 ms
            // share-stop timer until pixels change or user input arrives.
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                session.idle_capture_at.unwrap_or_else(Instant::now),
            )), if session.idle_capture_at.is_some() && !session.capture_asked =>
            {
                session.idle_capture_at = None;
                ControlFlow::Continue(())
            }
            // Prolonged idle hibernation: release the software encoder heap
            // after 30 s of pixel silence and return pages to the OS.
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(session.hibernate_wake())),
                if session.can_hibernate() =>
            {
                session.maybe_hibernate();
                ControlFlow::Continue(())
            }
        };
        if flow.is_break() {
            break;
        }
        session.pump_encoder()?;
    }

    // Dropping the session ends it in order; see `impl Drop for Session`.
    drop(session);
    Ok(())
}

/// Read the client's Hello and check its protocol version.
async fn handshake<R, W>(
    reader: &mut Framed<R>,
    writer: &mut Framed<W>,
) -> Result<(String, ClientCaps)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match reader.read_msg::<Greeting>().await.context("read Hello")? {
        Greeting::Hello { keymap, caps } => {
            tracing::debug!(features = ?caps.features, "client features");
            Ok((keymap, caps))
        }
        Greeting::OtherVersion(version) => {
            let message = version_mismatch(version, PROTOCOL_VERSION);
            writer
                .write_msg(&ServerMsg::error(ERROR_VERSION, message))
                .await?;
            anyhow::bail!("{message}: client protocol {version}, server {PROTOCOL_VERSION}");
        }
    }
}

fn ended_by_host() -> ServerMsg {
    ServerMsg::error(ERROR_ENDED_BY_HOST, "The host ended the session")
}

/// Pass a setup step's result through, first telling the client why the
/// session cannot start when the step failed; otherwise all the client sees
/// is the connection closing. A signal that arrived during setup is the
/// reason given, so the client does not reconnect.
async fn report_setup<T, W, S>(
    writer: &mut Framed<W>,
    shutdown: Pin<&mut S>,
    step: Result<T>,
) -> Result<T>
where
    W: AsyncWrite + Unpin,
    S: Future<Output = ()>,
{
    if let Err(e) = &step {
        // Yielding lets the runtime take in a signal setup kept it from seeing.
        let ended = tokio::select! {
            biased;
            () = shutdown => true,
            () = tokio::task::yield_now() => false,
        };
        let notice = if ended {
            ended_by_host()
        } else {
            ServerMsg::error(ERROR_SETUP, format!("{e:#}"))
        };
        // The session ends either way, so a failed write changes nothing.
        let _ = writer.write_msg(&notice).await;
    }
    step
}

/// What the reader task hands the session.
enum Inbound {
    Msg(ClientMsg),
    /// A clipboard message with the chunk that followed it (empty otherwise).
    Clipboard(ClipboardMsg, Bytes),
}

/// Drain the socket on its own task so a burst of input (a mouse drag) can
/// never starve frame capture and a blocked write can never block reads.
/// Clipboard chunks are read here so the socket stays framed.
fn spawn_reader<R>(mut reader: Framed<R>) -> UnboundedReceiver<Inbound>
where
    R: AsyncRead + Unpin + 'static,
{
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();
    tokio::task::spawn_local(async move {
        loop {
            let msg = match reader.read_msg::<ClientMsg>().await {
                Ok(m) => m,
                Err(gliff_transport::Error::Closed) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot read from the client");
                    break;
                }
            };
            let inbound = match msg.into_clipboard() {
                Err(msg) => Inbound::Msg(msg),
                Ok(clip) => {
                    let payload = match &clip {
                        ClipboardMsg::Data { data_len, .. } if *data_len as usize <= CHUNK => {
                            match reader.read_payload(*data_len).await {
                                Ok(b) => b,
                                Err(_) => break,
                            }
                        }
                        ClipboardMsg::Data { .. } => break,
                        _ => Bytes::new(),
                    };
                    Inbound::Clipboard(clip, payload)
                }
            };
            if msg_tx.send(inbound).is_err() {
                break;
            }
        }
    });
    msg_rx
}

struct Session {
    writer: Writer,
    video: VideoTier,
    instance: hypr_ipc::Instance,
    output: ServedOutput<SessionOutput, Capturer, Input>,
    /// Encoded size. Equals the output size, except for a mirrored screen
    /// larger than the client's window, or any output larger than the
    /// encoder's maximum, which are scaled down to fit.
    stream: (u32, u32),
    /// The largest size the encoder accepts.
    encoder_max: (u32, u32),
    /// A GPU encode has succeeded, so a later failure is not a broken
    /// driver path to fall back from.
    gpu_encoded: bool,
    /// The CPU fallback has asked for a new ring; reject queued dmabuf frames.
    require_shm: bool,
    caps: ClientCaps,
    /// The client's last reported window size, so a mirrored output that
    /// changes mode can be refitted to the window.
    client_extent: (u32, u32),
    link: LinkEstimator,
    ctl: RateController,
    codec: Codec,
    chroma: ChromaMode,
    settings: EncoderSettings,
    encoder: VideoEncoder,
    /// The newest captured frame not yet encoded.
    pending: Option<CapturedFrame>,
    capture_asked: bool,
    /// The pending frame has already counted as blocked for the rate
    /// controller.
    blocked_noted: bool,
    frame_id: u64,
    want_keyframe: bool,
    /// The one commanded cadence: the pace timer and the encoder's
    /// programmed frame rate both use it.
    fps_cmd: u32,
    /// Smoothed encode time, for the sustainable-fps clamp.
    encode_us: f64,
    /// The pace slot for the next frame.
    next_send_at: Instant,
    next_mode_set_at: Instant,
    /// The last frame that went out, kept for still-picture refinement and
    /// for the keyframe after a ladder step on a static screen. It pins one
    /// capture ring slot, which the ring's extra buffer pays for.
    last_frame: Option<CapturedFrame>,
    /// Refinement passes spent on `last_frame`.
    refines: u8,
    next_refine_at: Instant,
    /// The one-shot first-frame recapture has fired.
    recaptured: bool,
    /// When to request the next capture while the screen is static.
    idle_capture_at: Option<Instant>,
    /// The last changed frame, input event or keyframe request. Idle capture
    /// pacing and encoder hibernation both count from here.
    last_active_at: Instant,
    /// Per-band RGB hashes for linear dmabuf static-frame skipping on GPU tier.
    /// Off for good if mapping fails, paused while it is too slow.
    gpu_bands: gliff_sw::convert::BandHashes,
    gpu_hash_enabled: bool,
    gpu_hash_slow_streak: u8,
    gpu_hash_paused_until: Option<Instant>,
    /// Bitrate target when the last still frame was encoded or refined, so a
    /// large rate ramp (e.g. SlowStart 3 -> 40 Mbps) re-arms refinement.
    last_refine_bitrate: u32,
    /// Quality levels the link rate picks from: fps first, then chroma,
    /// then resolution.
    ladder: Ladder,
    /// The full-quality fit size (the client's view); the active stream is
    /// this scaled by the ladder level.
    base_stream: (u32, u32),
    /// The chroma the handshake negotiated; a ladder level may reduce the
    /// active `chroma` to Single420.
    base_chroma: ChromaMode,
    /// The fps cap in the last StreamConfig, so a pace-only level change
    /// still reaches the client.
    sent_fps_cap: u32,
    cursor_shape_id: u32,
}

/// The session-wide fps ceiling; ladder levels cap below it.
const MAX_FPS: u32 = 60;
/// Still-picture refinement: at most this many re-encodes of an unchanged
/// frame, at least this far apart.
const MAX_REFINES: u8 = 8;
const REFINE_EVERY: Duration = Duration::from_millis(200);
/// A static screen produces no damage and so no first frame; after this
/// long the capture is torn down and retried once with full damage.
const FIRST_FRAME_DEADLINE: Duration = Duration::from_millis(700);
/// How long a session the host ends waits for the client to take the notice,
/// so a dead link cannot hold the exit.
const END_NOTICE_TIMEOUT: Duration = Duration::from_millis(500);
/// The starting ladder level: 30 fps, full quality. It halves the first
/// burst against level 0 while the controller measures available capacity.
const START_LEVEL: usize = 1;
/// How long the pixels must stay the same, with no input, before captures slow
/// down. Wall-clock time, because identical frames come back at the output's
/// refresh rate: a count of them would trip between two frames of a video.
const IDLE_BACKOFF_AFTER: Duration = Duration::from_millis(200);
/// Idle capture interval: strictly below Hyprland's 500 ms `m_shareStopTimer`
/// so sharing stays active without `screencast` IPC churn or forced redraws.
const IDLE_CAPTURE_BACKOFF: Duration = Duration::from_millis(250);
/// Drop the software encoder heap after this long with zero pixel changes.
const IDLE_HIBERNATE_AFTER: Duration = Duration::from_secs(30);
/// The longest the GPU tier may block the session on mapping and hashing a
/// captured frame. After `GPU_HASH_SLOW_FRAMES` in a row above it, hashing
/// stops for `GPU_HASH_RETRY_AFTER`.
const GPU_HASH_BUDGET: Duration = Duration::from_millis(12);
const GPU_HASH_SLOW_FRAMES: u8 = 3;
const GPU_HASH_RETRY_AFTER: Duration = Duration::from_secs(5);

/// When to capture next after an unchanged frame: at once while the screen was
/// active a moment ago, after a pause once it has been still for a while.
fn idle_capture_at(last_active_at: Instant, now: Instant) -> Option<Instant> {
    (now.saturating_duration_since(last_active_at) >= IDLE_BACKOFF_AFTER)
        .then(|| now + IDLE_CAPTURE_BACKOFF)
}

enum SendOutcome {
    Sent(usize),
    Unchanged,
    Deferred,
}

impl Session {
    async fn on_client_msg(&mut self, msg: ClientMsg) -> Result<ControlFlow<()>> {
        match msg {
            ClientMsg::Bye => return Ok(ControlFlow::Break(())),
            ClientMsg::FrameAck { frame_id, .. } => {
                let now = Instant::now();
                self.link.on_ack(now, frame_id);
                if let Some(reason) = self.ctl.on_ack(now, &mut self.link) {
                    tracing::debug!(
                        ?reason,
                        target = self.ctl.target(),
                        fps_cmd = self.fps_cmd,
                        rate_mbit = self
                            .link
                            .rate_max_bps(now)
                            .map(|r| format!("{:.2}", r / 1e6)),
                        queueing_ms = self.link.base_rtt_ms(now).map(|b| format!("{b:.0}")),
                        mdev_ms = format!("{:.0}", self.link.mdev_ms()),
                        inflight = self.link.inflight_bytes(),
                        cap = self.link.cap_bytes(now, self.ctl.is_slow_start()),
                        "rate changed"
                    );
                    self.apply_rate();
                    // If the bitrate ramped significantly (e.g. SlowStart
                    // moving 3 -> 40 Mbps) while the screen is still, re-arm
                    // refinement so the static picture sharpens at the new
                    // budget instead of staying stuck at the startup quality.
                    if self.has_still_frame()
                        && self.last_refine_bitrate > 0
                        && self.ctl.target() >= self.last_refine_bitrate.saturating_mul(3) / 2
                    {
                        self.refines = 0;
                        self.next_refine_at = now;
                    }
                }
                if self.pending.is_none() && self.link.inflight_bytes() == 0 {
                    self.ctl.note_idle(now);
                }
                let dual = self.base_chroma == ChromaMode::Dual420;
                let can_drop_aux = self.can_drop_aux();
                let pixels = self.base_stream.0 as u64 * self.base_stream.1 as u64;
                if let Some(level) = self.ladder.consider(
                    now,
                    &self.link,
                    self.ctl.is_slow_start(),
                    self.ctl.congested_recently(now),
                    pixels,
                    dual,
                    can_drop_aux,
                    MAX_FPS,
                ) {
                    tracing::info!(
                        level,
                        fps_cap = self.fps_cap(),
                        rate_mbit = self
                            .link
                            .rate_max_bps(now)
                            .map(|r| format!("{:.2}", r / 1e6)),
                        delivered_fps = format!("{:.1}", self.link.delivered_fps(now)),
                        "ladder step"
                    );
                    if self.apply_stream_params()? {
                        self.send_config();
                    }
                }
            }
            ClientMsg::RequestKeyframe => {
                self.wake_capture();
                self.want_keyframe = true;
                // A still screen has no capture pending, so answer with the
                // kept frame instead of waiting for the screen to change. If
                // the CPU encoder was hibernated (releasing its cached I420),
                // force a fresh full-damage recapture.
                if self.pending.is_none() {
                    if self.has_still_frame() {
                        self.refines = 0;
                        self.next_refine_at = Instant::now();
                    } else {
                        self.capturer().recapture().ok();
                        self.capture_asked = true;
                    }
                }
            }
            ClientMsg::Key { keycode, pressed } => {
                self.wake_capture();
                self.inject(InputCmd::Key {
                    code: keycode,
                    pressed,
                });
            }
            ClientMsg::PointerMotion { x, y } => {
                self.wake_capture();
                self.inject(InputCmd::Motion { x, y });
            }
            ClientMsg::PointerButton { button, pressed } => {
                self.wake_capture();
                self.inject(InputCmd::Button { button, pressed });
            }
            ClientMsg::PointerAxis {
                axis,
                value,
                discrete,
                stop,
            } => {
                self.wake_capture();
                let axis = match axis {
                    gliff_proto::Axis::Vertical => InAxis::Vertical,
                    gliff_proto::Axis::Horizontal => InAxis::Horizontal,
                };
                self.inject(InputCmd::Axis {
                    axis,
                    value,
                    discrete,
                    stop,
                })
            }
            ClientMsg::Resize {
                width,
                height,
                scale,
            } => {
                self.wake_capture();
                self.resize(width, height, scale).await?;
            }
            ClientMsg::Ping { t } => self.writer.send(
                ServerMsg::Pong {
                    t,
                    server_now_ms: now_ms(),
                },
                Vec::new(),
            ),
            ClientMsg::Pong { t } => {
                let rtt_ms = now_ms().saturating_sub(t) as f64;
                self.link.seed_rtt(Instant::now(), rtt_ms);
            }
            // The reader task routes clipboard messages to the Bridge.
            ClientMsg::ClipboardData { .. }
            | ClientMsg::ClipboardOffer { .. }
            | ClientMsg::ClipboardRequest { .. }
            | ClientMsg::ClipboardAck { .. }
            | ClientMsg::ClipboardAbort { .. } => {}
            ClientMsg::Keymap { keymap } if !keymap.is_empty() => {
                tracing::debug!(bytes = keymap.len(), "client keymap changed");
                self.inject(InputCmd::SetKeymap(keymap))
            }
            ClientMsg::Keymap { .. } => {}
            ClientMsg::Locks { caps, num } => {
                tracing::debug!(caps, num, "client locks");
                self.inject(InputCmd::SetLocks { caps, num })
            }
            ClientMsg::Hello { .. } => anyhow::bail!("unexpected second Hello"),
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Forward an input event; a dead input thread ends the session elsewhere.
    fn inject(&self, cmd: InputCmd) {
        if let Some(input) = &self.output.input {
            let _ = input.send(cmd);
        }
    }

    fn capturer(&self) -> &Capturer {
        self.output
            .capturer
            .as_ref()
            .expect("the capturer lives until the session drops")
    }

    /// Resize a headless output to the client's window at the client's
    /// scale, so the remote UI renders at the client's DPI, within the size
    /// it declared in Hello and the server's cap, and restart the encoder
    /// at the new size.
    async fn resize(&mut self, width: u32, height: u32, scale: f32) -> Result<()> {
        let width = width.min(self.caps.max_width) & !1;
        let height = height.min(self.caps.max_height) & !1;
        let scale = if scale.is_finite() {
            scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        if width < 320 || height < 240 {
            return Ok(());
        }
        self.client_extent = (width, height);
        if !self.output.is_headless() {
            return self.fit_mirror(width, height);
        }
        let (width, height) = headless_target(width, height, scale);
        let same_size = (width, height) == (self.output.width, self.output.height);
        let same_scale = (scale - self.output.scale).abs() < 0.01;
        if same_size && same_scale {
            return Ok(());
        }
        tracing::info!(width, height, scale, "resizing headless output");
        if let Err(e) = self
            .instance
            .set_monitor_mode(&self.output.name, width, height, 60, scale)
        {
            tracing::warn!(error = %e, "could not resize the headless output");
            return Ok(());
        }
        // Hyprland applies the mode asynchronously and may round the scale
        // so the logical size is whole; wait for it and use what it chose.
        let applied = self.wait_for_mode(width, height, scale).await;
        if !same_size {
            let base = EncoderSettings::fit_extent(width, height, self.encoder_max);
            if base != (width, height) {
                tracing::info!(
                    width = base.0,
                    height = base.1,
                    "scaling the stream to the encoder maximum"
                );
            }
            let old_base = self.base_stream;
            let (old_w, old_h) = (self.output.width, self.output.height);
            self.base_stream = base;
            self.output.width = width;
            self.output.height = height;
            if !self.apply_stream_params()? {
                // Keep streaming at the old size rather than end the session.
                self.base_stream = old_base;
                self.output.width = old_w;
                self.output.height = old_h;
                let s = self.output.scale;
                self.instance
                    .set_monitor_mode(&self.output.name, old_w, old_h, 60, s)
                    .ok();
                self.wait_for_mode(old_w, old_h, s).await;
                self.inject(self.output.logical_extent());
                return Ok(());
            }
        }
        self.output.scale = applied;
        self.inject(self.output.logical_extent());
        self.send_config();
        Ok(())
    }

    /// A mirrored screen keeps its size; when it is larger than the client's
    /// window the stream is scaled down to fit (never up), so the link and
    /// the decoder carry only what the window can show.
    fn fit_mirror(&mut self, win_w: u32, win_h: u32) -> Result<()> {
        let (ow, oh) = (self.output.width as f64, self.output.height as f64);
        let fit = (win_w as f64 / ow).min(win_h as f64 / oh).min(1.0);
        let base = EncoderSettings::fit_extent(
            ((ow * fit).round() as u32).max(2) & !1,
            ((oh * fit).round() as u32).max(2) & !1,
            self.encoder_max,
        );
        if base == self.base_stream {
            return Ok(());
        }
        tracing::info!(
            width = base.0,
            height = base.1,
            "scaling the mirrored screen to the window"
        );
        let old_base = self.base_stream;
        self.base_stream = base;
        if self.apply_stream_params()? {
            self.send_config();
        } else {
            self.base_stream = old_base;
        }
        Ok(())
    }

    /// Poll until the output reports the requested mode (Hyprland applies it
    /// asynchronously and may round the scale), for up to half a second,
    /// without blocking the session. Returns the scale in effect.
    async fn wait_for_mode(&self, width: u32, height: u32, scale: f32) -> f32 {
        let mut seen = None;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let Ok(mons) = self.instance.monitors() else {
                continue;
            };
            if let Some(m) = mons
                .iter()
                .find(|m| m.name == self.output.name && m.width == width && m.height == height)
            {
                seen = Some(m.scale);
                if (m.scale - scale).abs() < 0.15 {
                    return m.scale;
                }
            }
        }
        seen.unwrap_or(scale)
    }

    fn on_capture(&mut self, ev: Option<Incoming>) -> Result<ControlFlow<()>> {
        match ev {
            Some(Incoming::Frame(image)) => {
                if self.require_shm && !image.buffer.is_shm() {
                    return Ok(ControlFlow::Continue(()));
                }
                let size = image.extent();
                // Set before a mirrored output is refitted below, so the refit
                // sees that a frame of the new size is already here.
                self.pending = Some(image);
                self.capture_asked = false;
                self.blocked_noted = false;
                if !self.output.is_headless() && size != (self.output.width, self.output.height) {
                    self.output.width = size.0;
                    self.output.height = size.1;
                    if let Some(monitor) = self
                        .instance
                        .monitors()?
                        .iter()
                        .find(|m| m.name == self.output.name)
                    {
                        self.output.scale = monitor.scale;
                    }
                    self.inject(self.output.logical_extent());
                    let previous_stream = self.stream;
                    self.fit_mirror(self.client_extent.0, self.client_extent.1)?;
                    if self.stream == previous_stream {
                        // Same fitted size, but the output (and so the
                        // effective scale) changed: tell the client and
                        // restart from a keyframe.
                        self.send_config();
                        self.want_keyframe = true;
                    }
                    tracing::info!(width = size.0, height = size.1, "mirrored output resized");
                }
                // A config reload drops the monitor rule behind a headless
                // output's mode, so set it again. Hyprland applies it
                // asynchronously; give it a second before the next try.
                let now = Instant::now();
                if self.output.is_headless()
                    && size != (self.output.width, self.output.height)
                    && now >= self.next_mode_set_at
                {
                    self.next_mode_set_at = now + Duration::from_secs(1);
                    let out = &self.output;
                    tracing::info!(out.width, out.height, "setting the headless mode again");
                    self.instance
                        .set_monitor_mode(&out.name, out.width, out.height, 60, out.scale)
                        .ok();
                }
            }
            Some(Incoming::Cursor {
                width,
                height,
                hot_x,
                hot_y,
                argb,
            }) => {
                self.cursor_shape_id += 1;
                let msg = ServerMsg::CursorShape {
                    id: self.cursor_shape_id,
                    width,
                    height,
                    hot_x,
                    hot_y,
                    argb_len: argb.len() as u32,
                };
                self.writer.send(msg, vec![argb]);
            }
            Some(Incoming::CursorPos { x, y, visible }) => {
                self.writer.send(
                    ServerMsg::CursorPos {
                        x,
                        y,
                        shape_id: self.cursor_shape_id,
                        visible,
                    },
                    Vec::new(),
                );
            }
            Some(Incoming::Stopped) => {
                tracing::warn!("capture stopped");
                return Ok(ControlFlow::Break(()));
            }
            Some(Incoming::Error(e)) => {
                tracing::error!(error = %e, "capture error");
                return Ok(ControlFlow::Break(()));
            }
            None => return Ok(ControlFlow::Break(())),
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Encode and queue the pending frame if the link has room and the pace
    /// slot is due, then ask the capture thread for the next one.
    fn pump_encoder(&mut self) -> Result<()> {
        let now = Instant::now();
        // Only a wait on the byte cap is congestion; count it once per
        // frame. A wait on the pace timer or the writer queue is not (the
        // writer has its own report-duration signal).
        if self.pending.is_some()
            && !self.blocked_noted
            && self.writer.video_ready()
            && !self.byte_cap_has_room(now)
        {
            self.ctl.note_blocked_at_cap();
            self.blocked_noted = true;
        }
        if self.link_has_room() && now >= self.next_send_at {
            if let Some(frame) = self.pending.take() {
                // A frame captured before a resize took effect is stale.
                if self.matches_output(&frame) {
                    match self.encode_and_send(&frame, false, true)? {
                        SendOutcome::Sent(_) => {
                            self.wake_capture();
                            // On GPU tier, keep the dmabuf for refinement
                            // (import-cache hit). On CPU tier, the encoder
                            // caches the converted I420 frame directly so the
                            // capture ring slot returns immediately.
                            if matches!(self.video, VideoTier::Gpu(_)) {
                                self.last_frame = Some(frame);
                            } else {
                                self.last_frame = None;
                            }
                            self.refines = 0;
                            self.next_refine_at = now + REFINE_EVERY;
                        }
                        SendOutcome::Unchanged => {
                            self.idle_capture_at = idle_capture_at(self.last_active_at, now);
                        }
                        SendOutcome::Deferred => return Ok(()),
                    }
                }
            } else if now >= self.next_refine_at && self.refines < MAX_REFINES {
                if matches!(self.video, VideoTier::Cpu) {
                    if self.encoder.has_cached_frame() {
                        if let Some(bytes) = self.encode_cached_and_send(true)? {
                            self.finish_refine(now, bytes);
                        }
                    }
                } else if let Some(frame) = self.last_frame.take() {
                    if self.matches_output(&frame) {
                        // Re-encode the same buffer (import-cache hit) so a
                        // frame that arrived soft under a low budget
                        // converges to sharp while nothing changes on screen.
                        match self.encode_and_send(&frame, true, false)? {
                            SendOutcome::Sent(bytes) => {
                                self.finish_refine(now, bytes);
                                self.last_frame = Some(frame);
                            }
                            SendOutcome::Unchanged => {
                                self.last_frame = Some(frame);
                            }
                            SendOutcome::Deferred => return Ok(()),
                        }
                    }
                }
            }
        }
        // Keep one capture request outstanding even while blocked: a newer
        // frame replaces `pending` (latest wins), so the frame that finally
        // goes out on a slow link is current, not as old as the stall.
        if !self.capture_asked && self.idle_capture_at.is_none() {
            self.capturer().request_frame().ok();
            self.capture_asked = true;
        }
        Ok(())
    }

    fn finish_refine(&mut self, now: Instant, bytes: usize) {
        self.refines += 1;
        self.next_refine_at = now + REFINE_EVERY;
        if (bytes as f64) < self.refined_done_bytes() {
            // Converged: keep the frame for ladder steps, stop spending link
            // on it.
            self.refines = MAX_REFINES;
        } else {
            tracing::debug!(bytes, n = self.refines, "refined still frame");
        }
    }

    fn wake_capture(&mut self) {
        self.last_active_at = Instant::now();
        self.idle_capture_at = None;
    }

    fn has_still_frame(&self) -> bool {
        self.last_frame.is_some() || self.encoder.has_cached_frame()
    }

    fn hibernate_wake(&self) -> Instant {
        self.last_active_at + IDLE_HIBERNATE_AFTER
    }

    fn can_hibernate(&self) -> bool {
        matches!(self.video, VideoTier::Cpu)
            && self.pending.is_none()
            && self.refines >= MAX_REFINES
            && !self.encoder.is_hibernated()
    }

    fn maybe_hibernate(&mut self) {
        if self.can_hibernate()
            && Instant::now() >= self.hibernate_wake()
            && self.encoder.hibernate()
        {
            tracing::info!("hibernated idle CPU encoder to release heap");
        }
    }

    /// Room on the link: no frame in the writer queue and the bytes in
    /// flight stay under the cap. The pace timer is checked separately.
    fn link_has_room(&self) -> bool {
        self.writer.video_ready() && self.byte_cap_has_room(Instant::now())
    }

    fn byte_cap_has_room(&self, now: Instant) -> bool {
        self.link.inflight_bytes() == 0
            || self.link.inflight_bytes() + self.link.est_frame_bytes()
                <= self.link.cap_bytes(now, self.ctl.is_slow_start())
    }

    fn frame_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.fps_cmd.max(1) as f64)
    }

    /// A frame captured before a resize took effect is stale. The check is
    /// against the CAPTURE-native (output) size, never the fitted stream
    /// size: a mirrored capture keeps output dimensions while its stream is
    /// fitted smaller.
    fn matches_output(&self, frame: &CapturedFrame) -> bool {
        frame.extent() == (self.output.width, self.output.height)
    }

    /// A refinement pass that codes below this many bytes changed nothing
    /// worth sending: the still picture has converged.
    fn refined_done_bytes(&self) -> f64 {
        let streams = if self.chroma == ChromaMode::Dual420 {
            2.0
        } else {
            1.0
        };
        0.2 * self.ctl.budget_per_frame(self.fps_cmd) as f64 * streams / 8.0
    }

    /// When the refinement timer should next fire, bounded by the pace.
    fn refine_wake(&self) -> Instant {
        self.next_refine_at.max(self.next_send_at)
    }

    fn can_refine(&self) -> bool {
        self.pending.is_none()
            && self.has_still_frame()
            && self.refines < MAX_REFINES
            && self.link_has_room()
    }

    /// The ladder level's frame-rate ceiling, bounded by the session's.
    fn fps_cap(&self) -> u32 {
        self.ladder.level().fps_cap.min(MAX_FPS)
    }

    /// A rung may only drop the auxiliary stream when the client can
    /// decode Single420; a Dual420-only client keeps both streams on every
    /// rung.
    fn can_drop_aux(&self) -> bool {
        self.caps.chroma.contains(&ChromaMode::Single420)
    }

    /// The chroma the current ladder level allows, within what the client
    /// advertised.
    fn active_chroma(&self) -> ChromaMode {
        if self.ladder.level().aux || !self.can_drop_aux() {
            self.base_chroma
        } else {
            ChromaMode::Single420
        }
    }

    /// One commanded cadence: the ladder's cap bounded by what the encoder
    /// can sustain.
    fn update_fps_cmd(&mut self) {
        let sustainable = if self.encode_us > 0.0 {
            (1e6 / (self.encode_us * 1.1)).clamp(5.0, MAX_FPS as f64) as u32
        } else {
            MAX_FPS
        };
        self.fps_cmd = self.fps_cap().min(sustainable).max(1);
    }

    /// Tell the client the active stream, view and fps cap.
    fn send_config(&mut self) {
        self.sent_fps_cap = self.fps_cap();
        self.writer.send(
            stream_config(
                self.codec,
                self.chroma,
                self.video.pipeline(),
                &self.output,
                self.stream,
                self.base_stream,
                self.sent_fps_cap,
            ),
            Vec::new(),
        );
    }

    /// The single choke point for stream geometry: derive the active stream
    /// from the full-quality fit size (`base_stream`) and the ladder level.
    /// A change of size or chroma rebuilds the encoder; an fps-only change
    /// updates the rate without one. Returns false when the encoder
    /// rejected the geometry; the caller sends the StreamConfig on success.
    fn apply_stream_params(&mut self) -> Result<bool> {
        self.update_fps_cmd();
        let level = self.ladder.level();
        let chroma = self.active_chroma();
        let want = EncoderSettings::fit_extent(
            ((self.base_stream.0 as f32 * level.scale) as u32).max(2) & !1,
            ((self.base_stream.1 as f32 * level.scale) as u32).max(2) & !1,
            self.encoder_max,
        );
        if want == self.stream && chroma == self.chroma {
            self.apply_rate();
            return Ok(true);
        }
        let streams = if chroma == ChromaMode::Dual420 { 2 } else { 1 };
        self.ctl
            .reconfigure(want.0 as u64 * want.1 as u64, streams, MAX_FPS);
        let settings = encoder_settings(
            want.0,
            want.1,
            self.ctl.stream_bitrate(),
            self.fps_cmd,
            self.ctl.vbv_ms(self.fps_cmd),
        );
        match VideoEncoder::new(&self.video, &settings, chroma == ChromaMode::Dual420) {
            Ok(encoder) => {
                tracing::info!(
                    width = want.0,
                    height = want.1,
                    ?chroma,
                    fps_cap = self.fps_cap(),
                    level = self.ladder.index(),
                    "stream reconfigured"
                );
                self.encoder = encoder;
                self.settings = settings;
                self.stream = want;
                self.chroma = chroma;
                // `pending` stays across a ladder change: a captured frame is
                // output-sized, and a ladder change does not touch the output.
                // Dropping it here would freeze the screen on its previous
                // content whenever a step lands just before the screen goes
                // still. Frames from before an output resize do go: the pump
                // would discard them, and counting them as available here
                // would skip the recapture below.
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|f| !self.matches_output(f))
                {
                    self.pending = None;
                }
                if self
                    .last_frame
                    .as_ref()
                    .is_some_and(|f| !self.matches_output(f))
                {
                    self.last_frame = None;
                }
                self.want_keyframe = true;
                self.encode_us = 0.0;
                // The kept still frame produces the new config's keyframe at
                // once, even when nothing changes on screen. On the CPU tier
                // `last_frame` is not pinned and replacing the encoder drops
                // its cached I420, so force a fresh recapture when nothing is
                // pending.
                self.refines = 0;
                self.next_refine_at = Instant::now();
                if self.pending.is_none() && !self.has_still_frame() {
                    self.wake_capture();
                    self.capturer().recapture().ok();
                    self.capture_asked = true;
                }
                Ok(true)
            }
            Err(e) => {
                tracing::warn!(error = %e, width = want.0, height = want.1, "encoder rejected the size; keeping the current one");
                Ok(false)
            }
        }
    }

    /// Fold one encode's duration into the sustainable-fps estimate and
    /// re-apply the rate when the commanded cadence moved by more than 15%.
    fn note_encode_time(&mut self, enc_us: f64) {
        self.encode_us = if self.encode_us == 0.0 {
            enc_us
        } else {
            0.8 * self.encode_us + 0.2 * enc_us
        };
        let before = self.fps_cmd;
        self.update_fps_cmd();
        let moved = (self.fps_cmd as f64 - before as f64).abs() / before.max(1) as f64;
        if moved > 0.15 {
            self.apply_rate();
        } else {
            self.fps_cmd = before;
        }
    }

    /// Program the encoder with the current target at the commanded cadence,
    /// so bits per frame match the frames that really leave.
    fn apply_rate(&mut self) {
        let bitrate = self.ctl.stream_bitrate();
        let vbv = self.ctl.vbv_ms(self.fps_cmd);
        self.settings.bitrate = bitrate;
        self.settings.framerate = self.fps_cmd;
        self.settings.vbv_ms = vbv;
        self.encoder.set_rate(bitrate, self.fps_cmd, vbv);
    }

    /// Refit the stream for CPU encoding and notify the client before its
    /// first CPU frame. Used both for a failed first GPU encode and when a
    /// later capture-ring allocation falls back to shared memory.
    fn fall_back_to_cpu(&mut self) -> Result<()> {
        self.video = VideoTier::Cpu;
        self.encoder_max = stream_limit(gliff_sw::Encoder::MAX_SIZE, &self.caps)?;
        self.base_stream =
            EncoderSettings::fit_extent(self.base_stream.0, self.base_stream.1, self.encoder_max);
        let level = self.ladder.level();
        self.stream = EncoderSettings::fit_extent(
            ((self.base_stream.0 as f32 * level.scale) as u32).max(2) & !1,
            ((self.base_stream.1 as f32 * level.scale) as u32).max(2) & !1,
            self.encoder_max,
        );
        let streams = if self.chroma == ChromaMode::Dual420 {
            2
        } else {
            1
        };
        self.ctl.fall_back_to_cpu(
            self.stream.0 as u64 * self.stream.1 as u64,
            streams,
            MAX_FPS,
        );
        self.settings = encoder_settings(
            self.stream.0,
            self.stream.1,
            self.ctl.stream_bitrate(),
            self.fps_cmd,
            self.ctl.vbv_ms(self.fps_cmd),
        );
        self.encoder = VideoEncoder::new(
            &self.video,
            &self.settings,
            self.chroma == ChromaMode::Dual420,
        )?;
        self.last_frame = None;
        self.encode_us = 0.0;
        self.want_keyframe = true;
        self.refines = 0;
        self.next_refine_at = Instant::now();
        self.wake_capture();
        self.send_config();
        Ok(())
    }

    /// Encode `frame` and queue it; returns whether a frame went out or was
    /// skipped as pixel-identical.
    /// `app_limited` marks a send that does not use the capacity we have
    /// (a refinement pass), so it cannot lower the rate estimate.
    fn encode_and_send(
        &mut self,
        frame: &CapturedFrame,
        app_limited: bool,
        skip_if_unchanged: bool,
    ) -> Result<SendOutcome> {
        // A resize can make GBM allocation fail after GPU encoding has
        // already succeeded. Switch tiers before importing the shm frame.
        if frame.buffer.is_shm() && matches!(self.video, VideoTier::Gpu(_)) {
            tracing::warn!("capture fell back to wl_shm; falling back to the CPU pipeline");
            self.fall_back_to_cpu()?;
        }
        // On UMA GPUs with linear capture dmabufs (modifier == 0), hash pixel
        // bands before dispatching Vulkan compute + VA-API encode so a static
        // headless screen skips GPU work and network traffic too. Stops if
        // mapping fails, and pauses while it is too slow (PCIe readback on a
        // discrete GPU, or a busy GPU that makes the map wait).
        if matches!(self.video, VideoTier::Gpu(_))
            && self.gpu_hash_enabled
            && self
                .gpu_hash_paused_until
                .is_none_or(|until| Instant::now() >= until)
            && !app_limited
            && !frame.buffer.is_shm()
            && frame.buffer.info.modifier == 0
        {
            let w = frame.buffer.info.width as usize & !1;
            let h = frame.buffer.info.height as usize & !1;
            // Time the map as well as the scan: its wait for the GPU and its
            // cache flush block the session just the same.
            let ht0 = Instant::now();
            let mapped = frame.buffer.with_mapped(|mapped, stride| {
                self.gpu_bands
                    .diff_and_update(mapped, stride as usize, w, h)
            });
            let hash_dur = ht0.elapsed();
            match mapped {
                Ok(changed) => {
                    if self.frame_id > 2 && hash_dur > GPU_HASH_BUDGET {
                        self.gpu_hash_slow_streak = self.gpu_hash_slow_streak.saturating_add(1);
                        if self.gpu_hash_slow_streak >= GPU_HASH_SLOW_FRAMES {
                            tracing::debug!(
                                hash_us = hash_dur.as_micros(),
                                "pausing the GPU linear-dmabuf idle hash (slow map or scan)"
                            );
                            self.gpu_hash_slow_streak = 0;
                            self.gpu_hash_paused_until =
                                Some(Instant::now() + GPU_HASH_RETRY_AFTER);
                            // Frames sent during the pause are not hashed, so
                            // the old hashes must not match a later frame.
                            self.gpu_bands.invalidate();
                        }
                    } else {
                        self.gpu_hash_slow_streak = 0;
                    }
                    if skip_if_unchanged && !self.want_keyframe && self.frame_id > 0 && !changed {
                        return Ok(SendOutcome::Unchanged);
                    }
                }
                Err(e) => {
                    tracing::debug!(error = %e, "disabling GPU linear-dmabuf idle hash (map failed)");
                    self.gpu_hash_enabled = false;
                }
            }
        }
        let key = std::mem::take(&mut self.want_keyframe);
        let t0 = Instant::now();
        let encoded = match self
            .encoder
            .encode(frame, self.stream, key, skip_if_unchanged)
        {
            Ok(Some(e)) => e,
            Ok(None) => return Ok(SendOutcome::Unchanged),
            Err(e) if matches!(self.video, VideoTier::Gpu(_)) && !self.gpu_encoded => {
                tracing::warn!(error = %format!("{e:#}"), "the first GPU encode failed; falling back to the CPU pipeline");
                self.fall_back_to_cpu()?;
                // A tiled NVIDIA dmabuf cannot be read by the CPU. Replace
                // the capture ring and wait for a fresh shared-memory frame.
                self.require_shm = true;
                self.pending = None;
                self.last_frame = None;
                self.refines = MAX_REFINES;
                self.want_keyframe = true;
                self.encode_us = 0.0;
                self.capturer().use_shm()?;
                self.capture_asked = true;
                return Ok(SendOutcome::Deferred);
            }
            Err(e) => return Err(e),
        };
        Ok(SendOutcome::Sent(self.queue_encoded(
            encoded,
            t0,
            app_limited,
        )))
    }

    /// Re-encode the software encoder's cached I420 frame (for still-picture
    /// refinement or idle `RequestKeyframe`).
    fn encode_cached_and_send(&mut self, app_limited: bool) -> Result<Option<usize>> {
        if self.encoder.is_hibernated() {
            // Keep the encoder this wakes for a full idle period, instead of
            // dropping it again right after the refinement passes.
            self.last_active_at = Instant::now();
        }
        let key = std::mem::take(&mut self.want_keyframe);
        let t0 = Instant::now();
        let Some(encoded) = self.encoder.encode_cached(key)? else {
            return Ok(None);
        };
        Ok(Some(self.queue_encoded(encoded, t0, app_limited)))
    }

    fn queue_encoded(&mut self, encoded: EncodedFrame, t0: Instant, app_limited: bool) -> usize {
        self.gpu_encoded = true;
        let (width, height) = self.stream;
        let enc_us = t0.elapsed().as_micros();
        let aux = encoded.aux.unwrap_or_default();
        let msg = ServerMsg::VideoFrame {
            frame_id: self.frame_id,
            pts_us: now_ms() * 1000,
            keyframe: encoded.keyframe,
            damage: vec![Rect {
                x: 0,
                y: 0,
                width: width as i32,
                height: height as i32,
            }],
            data_len: encoded.main.len() as u32,
            aux_len: aux.len() as u32,
        };
        tracing::debug!(
            frame_id = self.frame_id,
            key = encoded.keyframe,
            main = encoded.main.len(),
            aux = aux.len(),
            enc_us,
            inflight_bytes = self.link.inflight_bytes(),
            "queued frame"
        );
        let total = encoded.main.len() + aux.len();
        // A frame that neither waited on the byte cap nor fills the pipe is
        // app-limited: its delivery rate reflects the content (a quiet
        // screen codes tiny frames), not what the link could carry. Such
        // samples may only raise the rate estimate.
        let now = Instant::now();
        let cap = self.link.cap_bytes(now, self.ctl.is_slow_start());
        let app_limited = app_limited
            || (!self.blocked_noted
                && self.link.inflight_bytes() + total as u64 + self.link.est_frame_bytes() <= cap);
        self.writer.send(msg, vec![encoded.main, aux]);
        self.ctl.note_frame_sent(now);
        self.link.on_sent(t0, self.frame_id, total, app_limited);
        self.note_encode_time(enc_us as f64);
        // Pace from the encode start so a slow encode adds no extra wait;
        // after an idle gap or a stall the cadence restarts one interval
        // after this encode, so resuming never sends a burst.
        let interval = self.frame_interval();
        self.next_send_at = (self.next_send_at + interval).max(t0 + interval);
        self.last_refine_bitrate = self.ctl.target();
        self.blocked_noted = false;
        self.frame_id += 1;
        total
    }
}

/// The selected video pipeline: Vulkan compute and VA-API on the GPU, or
/// OpenH264 on the CPU for machines without them.
enum VideoTier {
    Gpu(Arc<Gpu>),
    Cpu,
}

impl VideoTier {
    /// Open the requested tier. In `Gpu` mode a machine without Vulkan
    /// compute or a VA-API H.264 encoder falls back to the CPU instead of
    /// failing; a GPU whose encoder cannot then be created falls back in
    /// `VideoStart`, and one whose first encode fails in `encode_and_send`.
    fn open(mode: VideoMode, capture: CaptureMode, render_node: &std::path::Path) -> Self {
        if mode == VideoMode::Cpu {
            tracing::info!("using the CPU video pipeline as requested");
            return Self::Cpu;
        }
        if capture == CaptureMode::Shm {
            // Only the CPU pipeline can read a wl_shm frame.
            tracing::info!("using the CPU video pipeline for wl_shm capture");
            return Self::Cpu;
        }
        if !render_node.exists() {
            // Hyper-V guests have only a display node and no render node.
            tracing::warn!(render_node = %render_node.display(), "no render node; falling back to the CPU pipeline");
            return Self::Cpu;
        }
        match Gpu::open(Some(render_node)) {
            Ok(gpu) if gpu.can_encode() => {
                tracing::info!(gpu = %gpu.name, va = %gpu.va.vendor, encoder = gpu.encoder_api(), "using the GPU video pipeline");
                Self::Gpu(gpu)
            }
            Ok(gpu) => {
                let why = gpu
                    .va_caps
                    .can_encode()
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                tracing::warn!(gpu = %gpu.name, %why, "no VA-API or Vulkan Video H.264 encoder; falling back to the CPU pipeline");
                Self::Cpu
            }
            Err(e) => {
                tracing::warn!(error = %e, "no usable GPU; falling back to the CPU pipeline");
                Self::Cpu
            }
        }
    }

    fn encoder_max(&self) -> Result<(u32, u32)> {
        match self {
            Self::Gpu(gpu) => Ok(Encoder::max_size(gpu)?),
            Self::Cpu => Ok(gliff_sw::Encoder::MAX_SIZE),
        }
    }

    fn pipeline(&self) -> VideoPipeline {
        match self {
            Self::Gpu(_) => VideoPipeline::Gpu,
            Self::Cpu => VideoPipeline::Cpu,
        }
    }
}

/// The tier-dependent choices a session starts with, settled by creating
/// the encoder they describe.
struct VideoStart {
    video: VideoTier,
    chroma: ChromaMode,
    stream: (u32, u32),
    encoder_max: (u32, u32),
    ctl: RateController,
    settings: EncoderSettings,
    encoder: VideoEncoder,
}

impl VideoStart {
    fn open(
        video: VideoTier,
        cfg: &Config,
        caps: &ClientCaps,
        output: &SessionOutput,
        fps: u32,
    ) -> Result<Self> {
        // The CPU tier defaults to one 4:2:0 stream: dual-stream 4:4:4
        // doubles the encode work, which the CPU pays for where the GPU
        // does not. A preference only applies when the client advertises
        // the mode.
        let prefer_single =
            cfg.low_bandwidth || (matches!(video, VideoTier::Cpu) && !cfg.full_chroma);
        let chroma = if !caps.chroma.contains(&ChromaMode::Dual420)
            || (prefer_single && caps.chroma.contains(&ChromaMode::Single420))
        {
            ChromaMode::Single420
        } else {
            ChromaMode::Dual420
        };
        let encoder_max = stream_limit(video.encoder_max().context("query encoder limits")?, caps)?;
        let stream = EncoderSettings::fit_extent(output.width, output.height, encoder_max);
        if stream != (output.width, output.height) {
            tracing::info!(
                width = stream.0,
                height = stream.1,
                "scaling the stream to the encoder maximum"
            );
        }
        let streams = if chroma == ChromaMode::Dual420 { 2 } else { 1 };
        let cap = match video {
            VideoTier::Cpu => cfg.bitrate.or(Some(CPU_MAX_BITRATE)),
            VideoTier::Gpu(_) => cfg.bitrate,
        };
        let ctl = RateController::new(stream.0 as u64 * stream.1 as u64, streams, MAX_FPS, cap);
        let settings = encoder_settings(
            stream.0,
            stream.1,
            ctl.stream_bitrate(),
            fps,
            ctl.vbv_ms(fps),
        );
        let encoder = VideoEncoder::new(&video, &settings, chroma == ChromaMode::Dual420)
            .context("create encoder")?;
        Ok(Self {
            video,
            chroma,
            stream,
            encoder_max,
            ctl,
            settings,
            encoder,
        })
    }
}

enum VideoEncoder {
    Gpu(Box<Encoder>),
    Cpu(Box<gliff_sw::Encoder>),
}

impl VideoEncoder {
    fn new(tier: &VideoTier, settings: &EncoderSettings, dual: bool) -> Result<Self> {
        match tier {
            VideoTier::Gpu(gpu) => Ok(Self::Gpu(Box::new(Encoder::new(
                gpu,
                settings.clone(),
                dual,
            )?))),
            VideoTier::Cpu => Ok(Self::Cpu(Box::new(gliff_sw::Encoder::new(
                gliff_sw::EncoderSettings {
                    width: settings.width,
                    height: settings.height,
                    bitrate: settings.bitrate,
                    framerate: settings.framerate,
                },
                dual,
            )?))),
        }
    }

    /// Change the CBR target, the frame rate it is spread over, and (GPU
    /// only) the rate-control buffer window, from the next frame on. The
    /// CPU encoder applies rate changes live via OpenH264 `SetOption` without
    /// rebuilding or emitting an IDR.
    fn set_rate(&mut self, bitrate: u32, framerate: u32, vbv_ms: u32) {
        match self {
            Self::Gpu(enc) => enc.set_rate(bitrate, framerate, vbv_ms),
            Self::Cpu(enc) => {
                let s = enc.settings();
                if cpu_rate_update_due((s.bitrate, s.framerate), (bitrate, framerate)) {
                    enc.set_rate(bitrate, framerate);
                }
            }
        }
    }

    fn has_cached_frame(&self) -> bool {
        match self {
            Self::Gpu(_) => false,
            Self::Cpu(enc) => enc.has_cached_frame(),
        }
    }

    fn is_hibernated(&self) -> bool {
        match self {
            Self::Gpu(_) => false,
            Self::Cpu(enc) => enc.is_hibernated(),
        }
    }

    fn hibernate(&mut self) -> bool {
        match self {
            Self::Gpu(_) => false,
            Self::Cpu(enc) => enc.hibernate(),
        }
    }

    fn encode_cached(&mut self, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        match self {
            Self::Gpu(_) => Ok(None),
            Self::Cpu(enc) => Ok(enc.encode_cached(force_keyframe)?.map(|f| EncodedFrame {
                main: f.main,
                aux: f.aux,
                keyframe: f.keyframe,
            })),
        }
    }

    /// Encode a captured frame at `stream` size: the GPU imports the dmabuf
    /// and scales in its split shader; the CPU hashes and converts directly
    /// from the mapped buffer (skipping unchanged frames when requested).
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        stream: (u32, u32),
        force_keyframe: bool,
        skip_if_unchanged: bool,
    ) -> Result<Option<EncodedFrame>> {
        match self {
            Self::Gpu(enc) => {
                anyhow::ensure!(
                    !frame.buffer.is_shm(),
                    "the GPU tier needs dmabuf capture, but capture fell back to wl_shm (no linear \
                     dmabuf, no dmabuf global or no render node); run with --video cpu"
                );
                let info = &frame.buffer.info;
                let fourcc = drm_fourcc::DrmFourcc::try_from(info.fourcc).map_err(|_| {
                    anyhow::anyhow!("capture fourcc {:#x} is not a DRM format", info.fourcc)
                })?;
                let plane = DmabufPlane {
                    fd: info.fd.as_fd(),
                    width: info.width,
                    height: info.height,
                    offset: info.planes[0].offset,
                    stride: info.planes[0].stride,
                    fourcc,
                    modifier: info.modifier,
                };
                // The import is cached per ring buffer; the generation changes
                // when the ring is reallocated (resize), so old imports are
                // never reused.
                let buffer_key = (frame.buffer.generation << 32) | frame.buffer.index as u64;
                Ok(Some(enc.encode_dmabuf_transformed(
                    buffer_key,
                    &plane,
                    frame.transform,
                    force_keyframe,
                )?))
            }
            Self::Cpu(enc) => {
                // Only the pixel preparation runs on the mapped capture. The
                // H.264 encode takes far longer and needs just the encoder's
                // own planes, so by then the GBM device lock and any copy of
                // the frame are released.
                let (w, h) = (stream.0 as usize, stream.1 as usize);
                // Fast zero-copy path: no transform and no downscale. Hash and
                // convert directly from the mapped GBM dmabuf into the
                // encoder's persistent I420 planes without allocating a packed
                // BGRA copy.
                let ready = if frame.transform == 0 && frame.extent() == stream {
                    let swap_rb = !matches!(
                        drm_fourcc::DrmFourcc::try_from(frame.buffer.info.fourcc),
                        Ok(drm_fourcc::DrmFourcc::Xrgb8888 | drm_fourcc::DrmFourcc::Argb8888)
                    );
                    frame.buffer.with_mapped(|mapped, stride| {
                        enc.prepare_strided(
                            mapped,
                            stride as usize,
                            swap_rb,
                            force_keyframe,
                            skip_if_unchanged,
                        )
                    })??
                } else {
                    let t0 = Instant::now();
                    let image = frame.read_bgra()?;
                    tracing::debug!(
                        read_us = t0.elapsed().as_micros(),
                        "read the captured frame"
                    );
                    let pixels = if (image.width, image.height) == (w, h) {
                        image.pixels
                    } else {
                        gliff_proto::color::downscale_bgra(
                            &image.pixels,
                            image.width,
                            image.height,
                            w,
                            h,
                        )
                    };
                    enc.prepare_strided(&pixels, w * 4, false, force_keyframe, skip_if_unchanged)?
                };
                if !ready {
                    return Ok(None);
                }
                Ok(enc.encode_cached(force_keyframe)?.map(|f| EncodedFrame {
                    main: f.main,
                    aux: f.aux,
                    keyframe: f.keyframe,
                }))
            }
        }
    }
}

/// Blocking compositor IPC stays off the single-threaded streaming runtime.
/// One worker per headless output also prevents overlapping slow polls.
struct KeepAwake {
    stop: std::sync::mpsc::Sender<()>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: Option<std::thread::JoinHandle<()>>,
}

impl KeepAwake {
    fn start(instance: hypr_ipc::Instance, name: String) -> std::io::Result<Self> {
        Self::poll(Duration::from_secs(2), move |cancelled| {
            match instance.monitors() {
                Ok(mons) if mons.iter().any(|m| m.name == name && !m.dpms_status) => {
                    if let Err(e) = instance.set_dpms_if(&name, true, || {
                        !cancelled.load(std::sync::atomic::Ordering::Acquire)
                    }) {
                        tracing::warn!(error = %e, "could not switch the headless output on");
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::debug!(error = %e, "cannot read the output's DPMS state"),
            }
        })
    }

    fn poll(
        every: Duration,
        mut check: impl FnMut(&std::sync::atomic::AtomicBool) + Send + 'static,
    ) -> std::io::Result<Self> {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        let (stop, rx) = channel();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_cancelled = cancelled.clone();
        let task = std::thread::Builder::new()
            .name("gliff-output-awake".into())
            .spawn(move || loop {
                if task_cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                check(&task_cancelled);
                if !matches!(rx.recv_timeout(every), Err(RecvTimeoutError::Timeout)) {
                    break;
                }
            })?;
        Ok(Self {
            stop,
            cancelled,
            task: Some(task),
        })
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = self.stop.send(());
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

// Runs before the fields drop, so held keys are released before the
// capture thread ends, as the threads and output in `ServedOutput` go after.
impl Drop for Session {
    fn drop(&mut self) {
        self.inject(InputCmd::ReleaseAll);
    }
}

/// The output with the capture and input threads that use it. Dropping it
/// ends both threads before the output, on every exit from `run`, a `?`
/// return or an unwinding panic included.
struct ServedOutput<O, C, I> {
    output: O,
    /// `Some` until the drop.
    capturer: Option<C>,
    input: Option<I>,
}

impl<O, C, I> Drop for ServedOutput<O, C, I> {
    fn drop(&mut self) {
        // Hyprland 0.56 aborts if a cursor capture session is still alive
        // when its monitor is removed. `output` drops after this body.
        drop(self.capturer.take());
        drop(self.input.take());
    }
}

impl<O, C, I> Deref for ServedOutput<O, C, I> {
    type Target = O;
    fn deref(&self) -> &O {
        &self.output
    }
}

impl<O, C, I> DerefMut for ServedOutput<O, C, I> {
    fn deref_mut(&mut self) -> &mut O {
        &mut self.output
    }
}

/// The output being served. A created headless output is removed on drop, on
/// every exit path including a failure later in setup.
struct SessionOutput {
    name: String,
    /// Physical (captured) size.
    width: u32,
    height: u32,
    /// Output scale; the logical size the pointer works in is size / scale.
    scale: f32,
    headless: Option<hypr_ipc::Instance>,
    awake: Option<KeepAwake>,
    /// Keeps other sessions off a headless output's name until it is gone.
    _claim: Option<std::fs::File>,
}

impl SessionOutput {
    fn is_headless(&self) -> bool {
        self.headless.is_some()
    }

    /// The logical extent Hyprland exposes to clients and the virtual pointer.
    fn logical_extent(&self) -> InputCmd {
        let s = self.scale.max(0.5);
        InputCmd::SetExtent {
            width: (self.width as f32 / s).round().max(1.0) as u32,
            height: (self.height as f32 / s).round().max(1.0) as u32,
        }
    }
}

impl Drop for SessionOutput {
    fn drop(&mut self) {
        // Join the poller before removing its output, so every in-flight
        // DPMS request finishes while we still own the monitor.
        drop(self.awake.take());
        if let Some(instance) = &self.headless {
            let _ = instance.remove_output(&self.name);
        }
    }
}

fn stream_config(
    codec: Codec,
    chroma: ChromaMode,
    pipeline: VideoPipeline,
    output: &SessionOutput,
    stream: (u32, u32),
    view: (u32, u32),
    fps_cap: u32,
) -> ServerMsg {
    // The scale the client divides stream pixels by to reach the remote's
    // logical space: the output scale times any downscale of the stream.
    let effective_scale = output.scale * stream.0 as f32 / output.width.max(1) as f32;
    // Parameter sets ride in-band on every keyframe, so extradata is empty.
    ServerMsg::StreamConfig {
        codec,
        chroma,
        pipeline: Some(pipeline),
        width: stream.0,
        height: stream.1,
        scale_milli: (effective_scale * 1000.0).round() as u32,
        extradata: Vec::new(),
        aux_extradata: None,
        view_width: view.0,
        view_height: view.1,
        fps_cap,
    }
}

fn encoder_settings(
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
    vbv_ms: u32,
) -> EncoderSettings {
    EncoderSettings {
        width,
        height,
        bitrate,
        framerate: fps,
        vbv_ms,
    }
}

/// Pick the named output, or create a headless one sized to the client.
/// In `auto` mode, falls back to a headless output when there is no enabled
/// monitor to mirror.
fn setup_output(
    instance: &hypr_ipc::Instance,
    cfg: &Config,
    caps: &ClientCaps,
) -> Result<SessionOutput> {
    setup_output_with_locks(instance, cfg, caps, || {
        Ok(hypr_ipc::runtime_dir()?.join("gliff"))
    })
}

fn setup_output_with_locks(
    instance: &hypr_ipc::Instance,
    cfg: &Config,
    caps: &ClientCaps,
    locks_dir: impl FnOnce() -> Result<PathBuf>,
) -> Result<SessionOutput> {
    if let Some(name) = &cfg.output {
        let mons = instance.monitors()?;
        let found = match name.as_str() {
            "auto" => main_monitor(&mons),
            _ => Some(
                mons.iter()
                    .find(|m| m.name == *name)
                    .with_context(|| format!("no output {name}"))?,
            ),
        };
        if let Some(m) = found {
            return Ok(SessionOutput {
                name: m.name.clone(),
                width: if m.transform & 1 != 0 {
                    m.height
                } else {
                    m.width
                } & !1,
                height: if m.transform & 1 != 0 {
                    m.width
                } else {
                    m.height
                } & !1,
                scale: m.scale,
                headless: None,
                awake: None,
                _claim: None,
            });
        }
        tracing::info!("no enabled monitor to mirror; creating a headless output");
    }
    // Not in the instance's directory: a new file there makes it the newest,
    // which is how a session with no signature picks its compositor.
    let locks = locks_dir()?;
    std::fs::create_dir_all(&locks).context("create the headless name locks' directory")?;
    let (requested, claim) = claim_output_name(&locks, &instance.signature, || {
        instance
            .monitors()
            .map(|mons| mons.into_iter().map(|m| m.name).collect())
    })?;
    let (wait, timed_out) = match instance.create_headless_output(&requested) {
        Ok(()) => (Duration::from_secs(1), None),
        Err(e) if creation_may_complete(&e) => {
            tracing::warn!(error = %e, "headless request timed out; waiting for its named output");
            (Duration::from_secs(10), Some(e))
        }
        Err(e) => return Err(e).context("create headless output"),
    };
    // Own cleanup immediately, including timeouts while polling. Never adopt
    // another session's output or a physical monitor hotplugged during setup.
    let mut output = SessionOutput {
        name: requested,
        width: 0,
        height: 0,
        scale: 1.0,
        headless: Some(instance.clone()),
        awake: None,
        _claim: Some(claim),
    };
    wait_for_output(&output.name, wait, || {
        instance
            .monitors()
            .map(|mons| mons.into_iter().map(|m| m.name).collect())
    })
    .map_err(|e| match timed_out {
        // Report why the output was waited for, not only that it never came.
        Some(cause) => anyhow::Error::new(cause)
            .context("create headless output")
            .context(e),
        None => e,
    })?;
    let width = caps.max_width.clamp(320, 1920) & !1;
    let height = caps.max_height.clamp(240, 1080) & !1;
    if let Err(e) = instance.set_monitor_mode(&output.name, width, height, 60, 1.0) {
        tracing::warn!(error = %e, "could not set the headless output mode");
    }
    // Hyprland applies the mode asynchronously; stream whatever it settled
    // on rather than the size we asked for.
    let mut applied = None;
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(50));
        let mons = instance.monitors()?;
        let Some(m) = mons.iter().find(|m| m.name == output.name) else {
            continue;
        };
        applied = Some((m.width, m.height, m.scale));
        if m.width == width && m.height == height {
            break;
        }
    }
    let (w, h, scale) = applied.context("headless output vanished")?;
    output.width = w & !1;
    output.height = h & !1;
    output.scale = scale;
    // An output added while the remote sleeps comes up switched off.
    output.awake = Some(KeepAwake::start(instance.clone(), output.name.clone())?);
    Ok(output)
}

/// The lowest `gliff-N` no screen uses and no other session holds. A session
/// started alone always gets the same name, so a monitor rule can name the
/// output, and a desktop that remembers screens by name, such as Omarchy
/// giving each one its own workspaces, sees the same screen come back rather
/// than a new one each time. The lock on `<signature>-gliff-N.lock` holds the
/// name until the session ends, even one that crashes, so a session whose
/// request times out can only ever find its own output.
fn claim_output_name(
    dir: &Path,
    signature: &str,
    mut monitors: impl FnMut() -> hypr_ipc::Result<Vec<String>>,
) -> Result<(String, std::fs::File)> {
    for n in 1..=256 {
        let name = format!("gliff-{n}");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{signature}-{name}.lock")))
            .with_context(|| format!("claim headless output name {name}"))?;
        if rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
            continue;
        }
        // Under the lock, so an output its last holder left behind is listed.
        if !monitors()?.contains(&name) {
            return Ok((name, file));
        }
    }
    anyhow::bail!("no free headless output name")
}

/// A timed-out request may still finish in the compositor. An explicit
/// rejection must fail immediately instead of waiting for an unrelated output.
fn creation_may_complete(error: &hypr_ipc::Error) -> bool {
    matches!(error, hypr_ipc::Error::Io(e)
        if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock))
}

fn wait_for_output(
    requested: &str,
    wait: Duration,
    mut monitors: impl FnMut() -> hypr_ipc::Result<Vec<String>>,
) -> Result<()> {
    let deadline = Instant::now() + wait;
    loop {
        match monitors() {
            Ok(names) if names.iter().any(|name| name == requested) => return Ok(()),
            Ok(_) => {}
            Err(e) => tracing::debug!(error = %e, "waiting for headless output discovery"),
        }
        let now = Instant::now();
        if now >= deadline {
            anyhow::bail!("headless output {requested} did not appear before the setup deadline");
        }
        std::thread::sleep(Duration::from_millis(200).min(deadline - now));
    }
}

/// Whether `name` is one of gliff's own headless outputs (`gliff-1`, or
/// `gliff-<pid>` from earlier versions).
fn is_gliff_headless(name: &str) -> bool {
    name.strip_prefix("gliff-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// The screen the user is most likely looking at: the focused monitor, else
/// the leftmost enabled one. Hyprland's internal `FALLBACK` placeholder
/// (created when no real monitor is attached) and gliff's own `gliff-<n>`
/// headless outputs are skipped so `--output auto` creates a dedicated
/// headless output instead of mirroring a placeholder or another session's
/// (or a stale reconnecting) private screen.
fn main_monitor(mons: &[hypr_ipc::Monitor]) -> Option<&hypr_ipc::Monitor> {
    let enabled = || {
        mons.iter()
            .filter(|m| !m.disabled && m.name != "FALLBACK" && !is_gliff_headless(&m.name))
    };
    enabled()
        .find(|m| m.focused)
        .or_else(|| enabled().min_by_key(|m| (m.x, m.y)))
}

fn capture_config(
    target: &Target,
    output: &str,
    render_node: &std::path::Path,
    capture: CaptureMode,
    allow_shm: bool,
    headless: bool,
) -> CaptureConfig {
    let mut cc = CaptureConfig::new(output.to_string());
    cc.target = target.clone();
    cc.render_node = render_node.to_path_buf();
    cc.shm_fallback = allow_shm;
    cc.mode = capture;
    cc.cursor = true;
    // GPU tier pins one slot for still-picture refinement (4 slots total).
    // CPU tier (`allow_shm`) caches its converted I420 inside the encoder and
    // releases capture slots immediately, so 2 slots suffice (halving GEM RAM).
    cc.buffers = if allow_shm { 2 } else { 4 };
    // The capture thread follows the output's size on its own, so it
    // enforces the headless cap too, in case something other than this
    // session resizes the output.
    if headless {
        cc.max_size = Some(HEADLESS_LIMIT);
    }
    cc
}

fn start_capture(
    target: &Target,
    output: &str,
    render_node: &std::path::Path,
    capture: CaptureMode,
    allow_shm: bool,
    headless: bool,
    tx: UnboundedSender<Incoming>,
) -> Result<Capturer> {
    let cc = capture_config(target, output, render_node, capture, allow_shm, headless);
    let sink = Box::new(move |ev: CaptureEvent| {
        let msg = match ev {
            CaptureEvent::Frame(frame) => Incoming::Frame(frame),
            CaptureEvent::CursorShape {
                width,
                height,
                hot_x,
                hot_y,
                argb,
            } => Incoming::Cursor {
                width,
                height,
                hot_x,
                hot_y,
                argb,
            },
            CaptureEvent::CursorPos { x, y, visible } => Incoming::CursorPos {
                x: x as f64,
                y: y as f64,
                visible,
            },
            CaptureEvent::Stopped => Incoming::Stopped,
            CaptureEvent::Error(e) => Incoming::Error(e),
            CaptureEvent::Ready { .. } => return,
        };
        let _ = tx.send(msg);
    });
    Ok(Capturer::start(cc, sink)?)
}

fn start_input(target: &Target, output: &str, keymap: &str, disable_repeat: bool) -> Result<Input> {
    let mut ic = InputConfig::new(output.to_string());
    ic.target = target.clone();
    ic.keymap = (!keymap.is_empty()).then(|| keymap.to_string());
    ic.disable_repeat = disable_repeat;
    tracing::debug!(bytes = keymap.len(), disable_repeat, "client keymap");
    Ok(Input::start(ic, Box::new(|_| {}))?)
}

/// The largest headless output a client may ask for, whatever its Hello
/// declared. The gliff client asks for at most 3840x2160, which is also the
/// OpenH264 maximum. A larger output is scaled down to the encoder's maximum
/// for the stream anyway, while each capture ring buffer grows with it.
/// 4096 a side is the coded size the VA path assumes when the driver
/// reports no maximum.
const HEADLESS_LIMIT: SizeLimit = SizeLimit {
    side: 4096,
    pixels: 3840 * 2160,
};

/// Fit a requested headless size within the server's limits, keeping the
/// aspect ratio and the sides even. A window too narrow to scale stays at
/// the smallest size resize accepts.
fn headless_cap(width: u32, height: u32) -> (u32, u32) {
    let SizeLimit { side, pixels } = HEADLESS_LIMIT;
    let (w, h) = (f64::from(width), f64::from(height));
    let fit = (f64::from(side) / w)
        .min(f64::from(side) / h)
        .min((pixels as f64 / (w * h)).sqrt())
        .min(1.0);
    let w = ((w * fit) as u32).clamp(320, side);
    let h = ((h * fit) as u32).clamp(240, side);
    (w & !1, h & !1)
}

/// The headless mode to ask Hyprland for: the client's window within the
/// server's cap, rounded so the scale divides it.
fn headless_target(width: u32, height: u32, scale: f32) -> (u32, u32) {
    let (width, height) = headless_cap(width, height);
    hypr_ipc::clean_mode(width, height, scale)
}

fn stream_limit(encoder: (u32, u32), caps: &ClientCaps) -> Result<(u32, u32)> {
    let limit = (
        encoder.0.min(caps.max_width),
        encoder.1.min(caps.max_height),
    );
    anyhow::ensure!(
        limit.0 >= 2 && limit.1 >= 2,
        "client has no usable stream dimensions"
    );
    Ok(limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_setup_failure_after_a_signal_reports_the_host_ending() {
        for (signalled, code) in [(true, ERROR_ENDED_BY_HOST), (false, ERROR_SETUP)] {
            let (socket, peer) = tokio::io::duplex(1024);
            let shutdown = async move {
                if !signalled {
                    std::future::pending::<()>().await;
                }
            };
            let mut writer = Framed::new(socket);
            let step: Result<()> = Err(anyhow::anyhow!("no output"));
            let step = report_setup(&mut writer, std::pin::pin!(shutdown), step).await;
            assert!(step.is_err());
            let msg: ServerMsg = Framed::new(peer).read_msg().await.unwrap();
            assert!(matches!(msg, ServerMsg::Error { code: c, .. } if c == code));
        }
    }
    #[test]
    fn captures_slow_down_only_after_a_still_period() {
        let start = Instant::now();
        // Identical frames between two frames of a 15 fps video.
        assert_eq!(idle_capture_at(start, start), None);
        assert_eq!(
            idle_capture_at(start, start + Duration::from_millis(67)),
            None
        );
        let still = start + IDLE_BACKOFF_AFTER;
        assert_eq!(
            idle_capture_at(start, still),
            Some(still + IDLE_CAPTURE_BACKOFF)
        );
    }

    #[test]
    fn slow_dpms_ipc_does_not_block_the_streaming_runtime() {
        let (started, ready) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let poll = KeepAwake::poll(Duration::from_secs(60), move |_| {
            started.send(()).unwrap();
            blocked.recv().unwrap();
        })
        .unwrap();
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
        release.send(()).unwrap();
        drop(poll);
    }

    #[test]
    fn only_the_requested_output_is_adopted() {
        let result = wait_for_output("gliff-42", Duration::ZERO, || {
            Ok(vec!["DP-2".into(), "gliff-420".into(), "gliff-99".into()])
        });
        assert!(result.is_err());
        assert!(
            wait_for_output("gliff-42", Duration::ZERO, || Ok(vec!["gliff-42".into()])).is_ok()
        );
    }

    #[test]
    fn discovery_recovers_after_an_ipc_timeout() {
        let mut calls = 0;
        wait_for_output("gliff-42", Duration::from_millis(500), || {
            calls += 1;
            if calls == 1 {
                Err(hypr_ipc::Error::Io(std::io::ErrorKind::TimedOut.into()))
            } else {
                Ok(vec!["gliff-42".into()])
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert!(creation_may_complete(&hypr_ipc::Error::Io(
            std::io::ErrorKind::WouldBlock.into()
        )));
        assert!(!creation_may_complete(&hypr_ipc::Error::Io(
            std::io::ErrorKind::PermissionDenied.into()
        )));
        assert!(!creation_may_complete(&hypr_ipc::Error::Command {
            command: "output create".into(),
            response: "refused".into()
        }));
    }

    #[test]
    fn each_session_claims_the_lowest_name_no_one_holds() {
        let dir = std::env::temp_dir().join(format!("gliff-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let none = || Ok(Vec::new());
        let (first, held) = claim_output_name(&dir, "sig", || Ok(vec!["eDP-1".into()])).unwrap();
        assert_eq!(first, "gliff-1");
        // Held by a session whose output is not up yet.
        let (second, _second) = claim_output_name(&dir, "sig", none).unwrap();
        assert_eq!(second, "gliff-2");
        // Left behind by a session that crashed: in use, though no one holds it.
        drop(held);
        let (third, _third) =
            claim_output_name(&dir, "sig", || Ok(vec!["gliff-1".into()])).unwrap();
        assert_eq!(third, "gliff-3");
        // Free again once both its output and its session are gone.
        assert_eq!(claim_output_name(&dir, "sig", none).unwrap().0, "gliff-1");
        for n in 1..=3 {
            std::fs::remove_file(dir.join(format!("sig-gliff-{n}.lock"))).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn initial_stream_respects_client_limits_before_first_resize() {
        let caps = ClientCaps {
            max_width: 3840,
            max_height: 2160,
            codecs: vec![Codec::H264],
            chroma: vec![ChromaMode::Single420],
            features: vec![],
        };
        let limit = stream_limit((4096, 4096), &caps).unwrap();
        assert_eq!(EncoderSettings::fit_extent(5120, 1440, limit), (3840, 1080));
        let bad = ClientCaps {
            max_width: 0,
            ..caps
        };
        assert!(stream_limit((4096, 4096), &bad).is_err());
    }

    #[test]
    fn headless_resize_is_capped_by_the_server() {
        // Within the limits: unchanged, apart from even sides.
        assert_eq!(headless_cap(1920, 1080), (1920, 1080));
        assert_eq!(headless_cap(3840, 2160), (3840, 2160));
        assert_eq!(headless_cap(2160, 3840), (2160, 3840));
        assert_eq!(headless_cap(1921, 1081), (1920, 1080));
        // A long side alone is cut to the side limit, the other side with it.
        assert_eq!(headless_cap(8192, 1000), (4096, 500));
        assert_eq!(headless_cap(1000, 8192), (500, 4096));
        assert_eq!(headless_cap(u32::MAX, 1000), (4096, 240));
        assert_eq!(headless_cap(1000, u32::MAX), (320, 4096));
        // Too many pixels: scaled down, keeping the aspect ratio.
        assert_eq!(headless_cap(16384, 16384), (2880, 2880));
        assert_eq!(headless_cap(u32::MAX, u32::MAX), (2880, 2880));
        assert_eq!(headless_cap(4096, 2304), (3840, 2160));
        for (w, h) in [(4096, 4096), (4096, 3000), (3001, 4095), (u32::MAX, 2161)] {
            let (cw, ch) = headless_cap(w, h);
            assert!(cw <= HEADLESS_LIMIT.side && ch <= HEADLESS_LIMIT.side);
            assert!(u64::from(cw) * u64::from(ch) <= HEADLESS_LIMIT.pixels);
            assert!(cw.is_multiple_of(2) && ch.is_multiple_of(2));
            assert!(cw >= 320 && ch >= 240);
        }
    }

    #[test]
    fn served_output_ends_threads_before_the_output() {
        use std::cell::RefCell;
        use std::rc::Rc;

        type Log = Rc<RefCell<Vec<&'static str>>>;
        struct Probe(&'static str, Log);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.1.borrow_mut().push(self.0);
            }
        }
        let served = |log: &Log| ServedOutput {
            output: Probe("output", log.clone()),
            capturer: Some(Probe("capturer", log.clone())),
            input: Some(Probe("input", log.clone())),
        };
        let want = ["capturer", "input", "output"];

        let log = Log::default();
        drop(served(&log));
        assert_eq!(*log.borrow(), want);

        let log = Log::default();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _served = served(&log);
            panic!("session failed");
        }));
        assert!(unwound.is_err());
        assert_eq!(*log.borrow(), want);
    }

    #[test]
    fn headless_capture_carries_the_size_limit() {
        let config = |headless| {
            capture_config(
                &Target::default(),
                "HEADLESS-2",
                std::path::Path::new("/dev/dri/renderD128"),
                CaptureMode::Auto,
                true,
                headless,
            )
        };
        assert_eq!(config(true).max_size, Some(HEADLESS_LIMIT));
        // A mirrored monitor is the size it is.
        assert_eq!(config(false).max_size, None);
    }

    #[test]
    fn headless_target_applies_the_cap_before_rounding() {
        assert_eq!(headless_target(1920, 1080, 1.0), (1920, 1080));
        assert_eq!(headless_target(1366, 768, 1.25), (1360, 760));
        assert_eq!(headless_target(16384, 16384, 1.0), (2880, 2880));
        assert_eq!(headless_target(u32::MAX, u32::MAX, 1.5), (2880, 2880));
        assert_eq!(headless_target(8192, 4608, 1.25), (3840, 2160));
    }

    fn monitor(name: &str, x: i32, focused: bool, disabled: bool) -> hypr_ipc::Monitor {
        hypr_ipc::Monitor {
            id: 1,
            name: name.into(),
            description: String::new(),
            width: 1920,
            height: 1080,
            refresh_rate: 60.0,
            x,
            y: 0,
            scale: 1.0,
            transform: 0,
            focused,
            disabled,
            dpms_status: true,
        }
    }

    #[test]
    fn main_monitor_skips_disabled_fallback_and_gliff_headless_outputs() {
        for name in ["gliff-", "gliff-a", "gliff-1x", "xgliff-1", "HEADLESS-2"] {
            assert!(!is_gliff_headless(name), "{name} should not match");
        }
        assert!(main_monitor(&[]).is_none());
        assert!(main_monitor(&[monitor("eDP-1", 0, true, true)]).is_none());
        assert!(main_monitor(&[monitor("FALLBACK", 0, true, false)]).is_none());
        assert!(main_monitor(&[monitor("gliff-1", 0, true, false)]).is_none());
        assert!(main_monitor(&[
            monitor("FALLBACK", 0, false, false),
            monitor("gliff-1", 0, true, false),
            monitor("gliff-4140259", 1920, false, false),
        ])
        .is_none());

        let mons = [
            monitor("FALLBACK", 0, true, false),
            monitor("gliff-1", 0, true, false),
            monitor("DP-2", 2560, false, false),
            monitor("DP-1", 0, false, false),
        ];
        assert_eq!(main_monitor(&mons).map(|m| m.name.as_str()), Some("DP-1"));

        let mons = [
            monitor("DP-1", 0, false, false),
            monitor("DP-2", 2560, true, false),
        ];
        assert_eq!(main_monitor(&mons).map(|m| m.name.as_str()), Some("DP-2"));
    }

    #[derive(Debug)]
    struct OutputSummary {
        name: String,
        headless: bool,
        width: u32,
        height: u32,
    }

    /// Run `setup_output_with_locks` against a mock Hyprland IPC socket and
    /// return the commands sent to it along with whether the resulting output
    /// is headless (and its name).
    fn run_setup_against_mock(
        initial_monitors_json: &str,
        output_cfg: Option<&str>,
    ) -> (Result<OutputSummary>, Vec<String>) {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("gs-{}-{id}", std::process::id()));
        let inst_dir = root.join("h");
        let locks_dir = root.join("l");
        std::fs::create_dir_all(&inst_dir).unwrap();
        let instance = hypr_ipc::Instance {
            signature: format!("sig-{id}"),
            dir: inst_dir,
        };
        let listener = UnixListener::bind(instance.socket_path()).unwrap();
        let initial = initial_monitors_json.to_string();
        let server = std::thread::spawn(move || {
            let mut commands = Vec::new();
            let mut monitors_json = initial;
            loop {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let n = conn.read(&mut buf).unwrap();
                if n == 0 {
                    return commands;
                }
                let cmd = String::from_utf8_lossy(&buf[..n]).into_owned();
                let reply = if cmd == "j/monitors all" {
                    monitors_json.clone()
                } else if let Some(name) = cmd.strip_prefix("output create headless ") {
                    let entry = format!(
                        r#"{{"id": 2, "name": "{name}", "width": 1920, "height": 1080, "scale": 1.0, "focused": true, "disabled": false, "dpmsStatus": true}}"#
                    );
                    monitors_json = if monitors_json == "[]" {
                        format!("[{entry}]")
                    } else {
                        format!("{},{entry}]", monitors_json.trim_end_matches(']'))
                    };
                    "ok".into()
                } else if cmd.starts_with("keyword monitor ") {
                    "ok".into()
                } else if let Some(name) = cmd.strip_prefix("output remove ") {
                    if monitors_json.contains(name) {
                        monitors_json = "[]".into();
                    }
                    "ok".into()
                } else {
                    "unexpected".into()
                };
                commands.push(cmd);
                let _ = conn.write_all(reply.as_bytes());
            }
        });

        let cfg = Config {
            target: Target::default(),
            output: output_cfg.map(str::to_owned),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            low_bandwidth: false,
            bitrate: None,
            video: VideoMode::Cpu,
            full_chroma: false,
            capture: CaptureMode::Auto,
        };
        let caps = ClientCaps {
            max_width: 1920,
            max_height: 1080,
            codecs: vec![Codec::H264],
            chroma: vec![ChromaMode::Single420],
            features: vec![],
        };
        let result =
            setup_output_with_locks(&instance, &cfg, &caps, || Ok(locks_dir.clone())).map(|out| {
                let summary = OutputSummary {
                    name: out.name.clone(),
                    headless: out.is_headless(),
                    width: out.width,
                    height: out.height,
                };
                // Drop here so `output remove` reaches the mock socket before shutdown.
                drop(out);
                summary
            });
        drop(UnixStream::connect(instance.socket_path()).unwrap());
        let commands = server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        (result, commands)
    }

    #[test]
    fn auto_output_falls_back_to_headless_when_no_monitor_is_available() {
        for initial in [
            "[]",
            r#"[{"id": 0, "name": "FALLBACK", "width": 1920, "height": 1080, "focused": true, "disabled": false}]"#,
            r#"[{"id": 0, "name": "eDP-1", "width": 1920, "height": 1080, "focused": false, "disabled": true}]"#,
        ] {
            let (result, commands) = run_setup_against_mock(initial, Some("auto"));
            let out = result.expect("should fall back to headless");
            assert_eq!(out.name, "gliff-1");
            assert!(out.headless);
            assert_eq!((out.width, out.height), (1920, 1080));
            assert!(
                commands
                    .iter()
                    .any(|c| c == "output create headless gliff-1"),
                "expected headless creation, got {commands:?}"
            );
            assert!(
                commands.iter().any(|c| c == "output remove gliff-1"),
                "expected headless cleanup on drop, got {commands:?}"
            );
        }
        // When only another session's `gliff-1` exists, auto mode creates a
        // fresh `gliff-2` rather than mirroring it.
        let existing_headless = r#"[{"id": 1, "name": "gliff-1", "width": 1920, "height": 1080, "focused": true, "disabled": false}]"#;
        let (result, commands) = run_setup_against_mock(existing_headless, Some("auto"));
        let out = result.expect("should create a fresh headless output");
        assert_eq!(out.name, "gliff-2");
        assert!(out.headless);
        assert!(commands
            .iter()
            .any(|c| c == "output create headless gliff-2"));
        assert!(commands.iter().any(|c| c == "output remove gliff-2"));
    }

    #[test]
    fn auto_output_mirrors_enabled_monitor_without_creating_headless() {
        let initial = r#"[{"id": 0, "name": "DP-1", "width": 2560, "height": 1440, "focused": true, "disabled": false}]"#;
        let (result, commands) = run_setup_against_mock(initial, Some("auto"));
        let out = result.expect("should mirror DP-1");
        assert_eq!(out.name, "DP-1");
        assert!(!out.headless);
        assert_eq!((out.width, out.height), (2560, 1440));
        assert!(
            !commands.iter().any(|c| c.starts_with("output create")),
            "unexpected headless creation: {commands:?}"
        );
    }

    #[test]
    fn explicit_output_does_not_fall_back_to_headless() {
        let (result, commands) = run_setup_against_mock("[]", Some("DP-1"));
        let err = result.expect_err("explicit missing output must fail");
        assert!(err.to_string().contains("no output DP-1"), "{err}");
        assert!(!commands.iter().any(|c| c.starts_with("output create")));

        // An explicit request for FALLBACK or gliff-1 still mirrors it when present.
        for name in ["FALLBACK", "gliff-1"] {
            let mons = format!(
                r#"[{{"id": 0, "name": "{name}", "width": 1920, "height": 1080, "focused": true, "disabled": false}}]"#
            );
            let (result, commands) = run_setup_against_mock(&mons, Some(name));
            let out = result.expect("explicit output mirrors");
            assert_eq!(out.name, name);
            assert!(!out.headless);
            assert!(!commands.iter().any(|c| c.starts_with("output create")));
        }
    }
}
