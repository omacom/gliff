//! `gliff-server --vnc`: serve an output to VNC clients, so that any device
//! with a VNC viewer, however old, can be one more screen of this machine.
//!
//! A headless output (or a named one) is set up once and lives as long as
//! the server: a client that sleeps or loses the network comes back to the
//! same windows. One client is served at a time; a new one that passes the
//! password takes over from the previous one.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use gliff_vnc::encode::{number, Encoder, Image, Method, Rect};
use gliff_vnc::keys::Keys;
use gliff_vnc::pixel::{Converter, PixelFormat};
use gliff_vnc::proto::{self, ClientMsg, Hello, Security};
use gliff_vnc::screen::Screen;
use hypr_capture::{CaptureConfig, CaptureEvent, CapturedFrame, Capturer};
use hypr_input::{Axis, Input, InputCmd, InputConfig};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{channel, unbounded_channel, Sender, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::session::{self, ServedOutput, SessionOutput};

pub struct Config {
    /// Address to listen on, e.g. `0.0.0.0:5900`.
    pub listen: String,
    /// `None` serves without authentication.
    pub password: Option<Vec<u8>>,
    /// The headless output's mode: width, height and scale.
    pub mode: (u32, u32, f32),
    /// The desktop name clients show.
    pub name: String,
}

/// The fastest the screen is captured for a client.
const MAX_FPS: u64 = 30;
/// How long a new client's first update waits for a frame captured after
/// it connected, rather than one from before.
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(250);
/// How long the very first capture may wait on a still desktop before
/// asking the compositor for a full-damage recapture.
const FIRST_FRAME_DEADLINE: Duration = Duration::from_millis(700);
/// How often the output's mode is checked against the one it was given.
const MODE_CHECK: Duration = Duration::from_secs(2);
/// How long a client may take to log in.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// The wait before a client hears its password was wrong. With at most
/// MAX_HANDSHAKES logins at once, that is two guesses a second.
const WRONG_PASSWORD_DELAY: Duration = Duration::from_secs(2);
/// Logins in progress at once.
const MAX_HANDSHAKES: usize = 4;
/// Updates waiting for a client to read them before it counts as stalled.
const MAX_QUEUED_UPDATES: usize = 4;
/// How long one write to a client may take before it counts as stalled.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Client messages read ahead of the server; past that, reading waits.
const MAX_QUEUED_MESSAGES: usize = 256;

/// A client's message, or why its connection ended, under its id.
type Message = (u64, Result<ClientMsg, String>);

/// RFB pointer button bits and the evdev buttons they press.
const BUTTONS: [(u8, u32); 3] = [
    (1, 0x110), // left: BTN_LEFT
    (2, 0x112), // middle: BTN_MIDDLE
    (4, 0x111), // right: BTN_RIGHT
];
/// RFB wheel bits: up, down, left, right.
const WHEEL: [(u8, Axis, f64); 4] = [
    (8, Axis::Vertical, -1.0),
    (16, Axis::Vertical, 1.0),
    (32, Axis::Horizontal, -1.0),
    (64, Axis::Horizontal, 1.0),
];

enum Event {
    Frame(CapturedFrame),
    Stopped,
    Error(String),
}

pub async fn run(cfg: session::Config, vnc: Config) -> Result<()> {
    // Install shutdown handlers before creating the headless output so a
    // signal during startup still exits cleanly and drops `SessionOutput`.
    let mut shutdown = Shutdown::install()?;
    let instance = cfg.target.instance().context("find Hyprland instance")?;
    let (width, height, scale) = vnc.mode;
    let (width, height) = session::headless_target(width, height, scale);
    let output = session::setup_output(&instance, &cfg, (width, height, scale))?;
    tracing::info!(output = %output.name, output.width, output.height, output.scale, "VNC output ready");

    let listener = tokio::select! {
        biased;
        _ = shutdown.wait() => {
            tracing::info!("stopping; giving the screen back");
            return Ok(());
        }
        res = bind_listener(&vnc.listen) => res?,
    };

    let (events, mut event_rx) = unbounded_channel();
    let capturer = start_capture(&cfg, &output, events)?;
    let keys = Keys::new();
    let mut ic = InputConfig::new(output.name.clone());
    ic.target = cfg.target.clone();
    ic.keymap = Some(keys.keymap());
    let input = Input::start(ic, Box::new(|_| {}))?;
    input.send(output.logical_extent())?;
    let served = ServedOutput {
        output,
        capturer: Some(capturer),
        input: Some(input),
    };
    let interrupted = tokio::select! {
        biased;
        _ = shutdown.wait() => true,
        _ = std::future::ready(()) => false,
    };
    if interrupted {
        tracing::info!("stopping; giving the screen back");
        return Ok(());
    }
    tracing::info!(listen = %vnc.listen, password = vnc.password.is_some(), "serving VNC");

    let security = match &vnc.password {
        Some(p) => Security::Password(p.clone()),
        None => Security::None,
    };
    let mut server = Server {
        served,
        keys,
        screen: None,
        client: None,
        next_id: 0,
        frame_in_flight: false,
        next_frame_at: Instant::now(),
        first_frame_deadline: None,
        recaptured: false,
    };
    let (logins, mut login_rx) = unbounded_channel();
    let (messages, mut message_rx) = channel::<Message>(MAX_QUEUED_MESSAGES);
    let handshakes = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let mut mode_check = tokio::time::interval(MODE_CHECK);
    mode_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let wants_frame = server.wants_frame();
        let stale_until = server.client.as_ref().and_then(Client::stale_until);
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                if handshakes.get() >= MAX_HANDSHAKES {
                    tracing::warn!(%peer, "too many logins at once; refusing");
                    continue;
                }
                let slot = LoginSlot::take(&handshakes);
                let (security, logins) = (security.clone(), logins.clone());
                let size = server.size();
                let name = vnc.name.clone();
                tokio::task::spawn_local(async move {
                    // Given back however the login ends, a panic included.
                    let _slot = slot;
                    login(stream, peer, security, size, name, logins).await;
                });
            }
            Some((stream, hello, peer, announced_size)) = login_rx.recv() => {
                server.take_client(stream, hello, peer, announced_size, &messages);
            }
            Some((id, msg)) = message_rx.recv() => {
                if server.client.as_ref().is_some_and(|c| c.id == id) {
                    match msg {
                        Ok(msg) => {
                            if let Err(e) = server.on_message(msg) {
                                server.drop_client(&format!("{e:#}"));
                            }
                        }
                        Err(e) => server.drop_client(&e),
                    }
                }
            }
            Some(event) = event_rx.recv() => match event {
                Event::Frame(frame) => {
                    server.frame_in_flight = false;
                    server.on_frame(frame);
                    if let Some(client) = &mut server.client {
                        client.fresh = true;
                    }
                    if let Err(e) = server.send_update() {
                        server.drop_client(&format!("{e:#}"));
                    }
                }
                Event::Stopped => anyhow::bail!("the capture stopped"),
                Event::Error(e) => anyhow::bail!("capture: {e}"),
            },
            _ = tokio::time::sleep_until(server.next_frame_at), if wants_frame => {
                server.request_frame()?;
            }
            // No new frame came: the screen has not changed since the last.
            _ = tokio::time::sleep_until(stale_until.unwrap_or_else(Instant::now)), if stale_until.is_some() => {
                if let Some(client) = &mut server.client {
                    client.fresh = true;
                }
                if let Err(e) = server.send_update() {
                    server.drop_client(&format!("{e:#}"));
                }
            }
            // The one-shot first-frame rescue: a static desktop produces no
            // damage, so the first capture never completes; retry once with
            // full damage so the tablet does not start blank.
            _ = tokio::time::sleep_until(server.first_frame_deadline.unwrap_or_else(Instant::now)),
                if server.needs_first_frame_recapture() =>
            {
                tracing::info!("no first VNC frame yet; recapturing with full damage");
                server.recapture_first_frame()?;
            }
            // The screen outlives config reloads, which drop its mode.
            _ = mode_check.tick() => {
                server.served.output.restore_mode(&instance);
            }
            _ = shutdown.wait() => break,
        }
    }
    tracing::info!("stopping; giving the screen back");
    server.drop_client("the server is stopping");
    Ok(())
}

async fn bind_listener(listen: &str) -> Result<TcpListener> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host(listen)
        .await
        .with_context(|| format!("resolve {listen}"))?
        .collect();
    TcpListener::bind(addresses.as_slice())
        .await
        .with_context(|| format!("listen on {listen}"))
}

struct Shutdown {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

impl Shutdown {
    fn install() -> Result<Self> {
        use tokio::signal::unix::SignalKind;
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn wait(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
        }
    }
}

fn signal(kind: tokio::signal::unix::SignalKind) -> Result<tokio::signal::unix::Signal> {
    Ok(tokio::signal::unix::signal(kind)?)
}

type Login = (TcpStream, Hello, SocketAddr, (u16, u16));

/// One of the MAX_HANDSHAKES logins in progress, given back when dropped.
struct LoginSlot(std::rc::Rc<std::cell::Cell<usize>>);

impl LoginSlot {
    fn take(count: &std::rc::Rc<std::cell::Cell<usize>>) -> Self {
        count.set(count.get() + 1);
        Self(count.clone())
    }
}

impl Drop for LoginSlot {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// Log a client in, and hand it to the server once its password checks out.
async fn login(
    mut stream: TcpStream,
    peer: SocketAddr,
    security: Security,
    (width, height): (u16, u16),
    name: String,
    logins: UnboundedSender<Login>,
) {
    let _ = stream.set_nodelay(true);
    let challenge = match challenge() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "no randomness for the login challenge");
            return;
        }
    };
    let handshake = proto::handshake(
        &mut stream,
        proto::Login {
            security: &security,
            challenge,
            wrong_password_delay: WRONG_PASSWORD_DELAY,
            size: (width, height),
            name: &name,
        },
    );
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Ok(Ok(hello)) => {
            tracing::info!(%peer, version = ?hello.version, "VNC client logged in");
            let _ = logins.send((stream, hello, peer, (width, height)));
        }
        Ok(Err(proto::Error::WrongPassword)) => tracing::warn!(%peer, "wrong VNC password"),
        Ok(Err(e)) => tracing::warn!(%peer, error = %e, "VNC login failed"),
        Err(_) => tracing::warn!(%peer, "VNC login timed out"),
    }
}

fn challenge() -> std::io::Result<[u8; 16]> {
    use std::io::Read;
    let mut c = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut c)?;
    Ok(c)
}

fn start_capture(
    cfg: &session::Config,
    output: &SessionOutput,
    events: UnboundedSender<Event>,
) -> Result<Capturer> {
    let mut cc = CaptureConfig::new(output.name.clone());
    cc.target = cfg.target.clone();
    cc.render_node = cfg.render_node.clone();
    cc.mode = cfg.capture;
    // Frames are read on the CPU, and the client has no cursor of its own.
    cc.prefer_linear = true;
    cc.shm_fallback = true;
    cc.cursor = false;
    cc.paint_cursors = true;
    if output.is_headless() {
        cc.max_size = Some(session::HEADLESS_LIMIT);
    }
    let sink = Box::new(move |ev: CaptureEvent| {
        let event = match ev {
            CaptureEvent::Frame(frame) => Event::Frame(frame),
            CaptureEvent::Stopped => Event::Stopped,
            CaptureEvent::Error(e) => Event::Error(e),
            _ => return,
        };
        let _ = events.send(event);
    });
    Ok(Capturer::start(cc, sink)?)
}

struct Client {
    id: u64,
    peer: SocketAddr,
    /// Bytes for the writer task, which sends them so a client that stops
    /// reading never holds up the server.
    out: Sender<Vec<u8>>,
    /// The tasks reading and writing its connection, stopped with it.
    tasks: [JoinHandle<()>; 2],
    encoder: Encoder,
    desktop_size: bool,
    /// The framebuffer size last announced to this client (in `ServerInit`
    /// or a `DesktopSize` pseudo-rectangle).
    announced_size: (u16, u16),
    /// The update the client is waiting for.
    pending: Option<Rect>,
    buttons: u8,
    pointer: (u16, u16),
    /// A frame was captured since the client connected.
    fresh: bool,
    connected_at: Instant,
}

impl Drop for Client {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Client {
    /// Queue `bytes` for the client; an error when it has stopped reading.
    fn send(&self, bytes: Vec<u8>) -> Result<()> {
        self.out.try_send(bytes).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                anyhow::anyhow!("the client stopped reading its updates")
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                anyhow::anyhow!("the connection to the client ended")
            }
        })
    }

    /// Until when the first update waits for a fresh frame.
    fn stale_until(&self) -> Option<Instant> {
        (!self.fresh).then(|| self.connected_at + FIRST_FRAME_WAIT)
    }
}

struct Server {
    served: ServedOutput<SessionOutput, Capturer, Input>,
    keys: Keys,
    screen: Option<Screen>,
    client: Option<Client>,
    next_id: u64,
    frame_in_flight: bool,
    next_frame_at: Instant,
    /// Deadline before forcing a full-damage recapture when no first frame
    /// has arrived yet on a still desktop.
    first_frame_deadline: Option<Instant>,
    /// Whether the one-shot first-frame recapture has already fired.
    recaptured: bool,
}

impl Server {
    fn input(&self) -> &Input {
        self.served
            .input
            .as_ref()
            .expect("input lives until the drop")
    }

    fn size(&self) -> (u16, u16) {
        match &self.screen {
            Some(s) => {
                let (w, h) = s.size();
                (w as u16, h as u16)
            }
            None => (self.served.width as u16, self.served.height as u16),
        }
    }

    /// Capture while a client is connected. The compositor completes a
    /// capture only once the screen changes, so a still screen costs
    /// nothing, and the client's next update is ready when it asks.
    fn wants_frame(&self) -> bool {
        !self.frame_in_flight && self.client.is_some()
    }

    fn request_frame(&mut self) -> Result<()> {
        self.served
            .capturer
            .as_ref()
            .expect("the capturer lives until the drop")
            .request_frame()?;
        self.frame_in_flight = true;
        let now = Instant::now();
        self.next_frame_at = now + Duration::from_millis(1000 / MAX_FPS);
        if self.screen.is_none() && self.first_frame_deadline.is_none() {
            self.first_frame_deadline = Some(now + FIRST_FRAME_DEADLINE);
        }
        Ok(())
    }

    fn needs_first_frame_recapture(&self) -> bool {
        should_recapture_first_frame(
            self.screen.is_some(),
            self.frame_in_flight,
            self.recaptured,
            self.first_frame_deadline.is_some(),
        )
    }

    fn recapture_first_frame(&mut self) -> Result<()> {
        self.recaptured = true;
        self.served
            .capturer
            .as_ref()
            .expect("the capturer lives until the drop")
            .recapture()?;
        Ok(())
    }

    fn take_client(
        &mut self,
        stream: TcpStream,
        hello: Hello,
        peer: SocketAddr,
        announced_size: (u16, u16),
        messages: &Sender<Message>,
    ) {
        if self.client.is_some() {
            self.drop_client("another client logged in");
        }
        let (mut reader, mut writer) = stream.into_split();
        self.next_id += 1;
        let id = self.next_id;
        let read_messages = messages.clone();
        let read = tokio::task::spawn_local(async move {
            loop {
                let msg = proto::read_msg(&mut reader)
                    .await
                    .map_err(|e| e.to_string());
                let end = msg.is_err();
                if read_messages.send((id, msg)).await.is_err() || end {
                    return;
                }
            }
        });
        let (out, mut queued) = channel::<Vec<u8>>(MAX_QUEUED_UPDATES);
        let write_messages = messages.clone();
        let write = tokio::task::spawn_local(async move {
            while let Some(bytes) = queued.recv().await {
                let why = match tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&bytes)).await
                {
                    Ok(Ok(())) => continue,
                    Ok(Err(e)) => format!("write: {e}"),
                    Err(_) => "the client stopped reading".to_string(),
                };
                let _ = write_messages.send((id, Err(why))).await;
                return;
            }
        });
        if let Some(screen) = &mut self.screen {
            let (w, h) = screen.size();
            screen.invalidate(Rect {
                x: 0,
                y: 0,
                width: w as u16,
                height: h as u16,
            });
        }
        tracing::info!(%peer, shared = hello.shared, "VNC client connected");
        self.client = Some(Client {
            id,
            peer,
            out,
            tasks: [read, write],
            encoder: Encoder::new(Converter::new(PixelFormat::BGRX), Method::Raw),
            desktop_size: false,
            announced_size,
            pending: None,
            buttons: 0,
            pointer: (0, 0),
            fresh: false,
            connected_at: Instant::now(),
        });
    }

    fn drop_client(&mut self, why: &str) {
        let Some(client) = self.client.take() else {
            return;
        };
        tracing::info!(peer = %client.peer, why, "VNC client disconnected");
        // Nothing the client held may stay pressed.
        self.keys.release_all();
        let _ = self.input().send(InputCmd::ReleaseAll);
    }

    fn on_message(&mut self, msg: ClientMsg) -> Result<()> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        match msg {
            ClientMsg::SetPixelFormat(format) => {
                format
                    .check()
                    .map_err(|why| anyhow::anyhow!("the client asked for {why}"))?;
                tracing::info!(?format, "client pixel format");
                client.encoder.converter = Converter::new(format);
                if let Some(map) = client.encoder.converter.colour_map() {
                    let mut out = Vec::new();
                    proto::colour_map(&map, &mut out);
                    client.send(out)?;
                }
            }
            ClientMsg::SetEncodings(list) => {
                let method = Method::choose(&list);
                tracing::info!(?method, encodings = ?list, "client encodings");
                // ZRLE runs one zlib stream for the whole connection, so
                // the encoder, and its stream, stay.
                client.encoder.method = method;
                client.desktop_size = list.contains(&number::DESKTOP_SIZE);
            }
            ClientMsg::UpdateRequest { incremental, area } => {
                if !incremental {
                    if let Some(screen) = &mut self.screen {
                        screen.invalidate(area);
                    }
                }
                client.pending = Some(match client.pending {
                    Some(prev) => union_rect(prev, area),
                    None => area,
                });
                self.send_update()?;
            }
            ClientMsg::Key { down, keysym } => {
                if let Some(stroke) = self.keys.event(keysym, down) {
                    if let Some(keymap) = stroke.keymap {
                        self.input().send(InputCmd::SetKeymap(keymap))?;
                    }
                    self.input().key(stroke.code, stroke.pressed)?;
                }
            }
            ClientMsg::Pointer { buttons, x, y } => {
                let (prev, pos) = (client.buttons, client.pointer);
                client.buttons = buttons;
                client.pointer = (x, y);
                // Always warp to (x, y) before button or wheel input, even if
                // the viewer's coordinates did not change, in case the host
                // mouse moved since the last viewer event.
                if pointer_needs_motion(pos, (x, y), prev, buttons) {
                    let s = f64::from(self.served.scale.max(0.5));
                    self.input().motion(f64::from(x) / s, f64::from(y) / s)?;
                }
                for (bit, button) in BUTTONS {
                    if (prev ^ buttons) & bit != 0 {
                        self.input().button(button, buttons & bit != 0)?;
                    }
                }
                // A wheel step is a press of its button.
                for (bit, axis, sign) in WHEEL {
                    if buttons & bit != 0 && prev & bit == 0 {
                        self.input().send(InputCmd::Axis {
                            axis,
                            value: 15.0 * sign,
                            discrete: Some(sign as i32),
                            stop: false,
                        })?;
                    }
                }
            }
            ClientMsg::CutText(text) => {
                tracing::debug!(bytes = text.len(), "client clipboard text (not used)");
            }
        }
        Ok(())
    }

    fn on_frame(&mut self, frame: CapturedFrame) {
        let image = match frame.read_bgra() {
            Ok(image) => image,
            Err(e) => {
                // A dmabuf the CPU cannot map: capture into shared memory.
                tracing::warn!(error = %e, "cannot read the frame; capturing into shared memory");
                if let Some(c) = &self.served.capturer {
                    let _ = c.use_shm();
                }
                return;
            }
        };
        let damage: Option<Vec<Rect>> = (frame.transform == 0).then(|| {
            frame
                .damage
                .iter()
                .map(|r| Rect {
                    x: r.x.clamp(0, i32::from(u16::MAX)) as u16,
                    y: r.y.clamp(0, i32::from(u16::MAX)) as u16,
                    width: r.width.clamp(0, i32::from(u16::MAX)) as u16,
                    height: r.height.clamp(0, i32::from(u16::MAX)) as u16,
                })
                .collect()
        });
        let damage = damage.filter(|d| !d.is_empty());
        let resized = self
            .screen
            .as_ref()
            .is_none_or(|s| s.size() != (image.width, image.height));
        if resized {
            self.screen = Some(Screen::new(image.width, image.height));
            // A headless screen keeps the mode it was made with, for
            // restore_mode to put back after a reload changed it; only an
            // existing screen follows what it shows.
            if !self.served.is_headless() {
                self.served.width = image.width as u32;
                self.served.height = image.height as u32;
            }
            // The pointer covers what the viewer sees now, in the units
            // Pointer events are divided into, even while a reload has
            // the headless screen at another size for a moment.
            let s = self.served.scale.max(0.5);
            let _ = self.input().send(InputCmd::SetExtent {
                width: (image.width as f32 / s).round().max(1.0) as u32,
                height: (image.height as f32 / s).round().max(1.0) as u32,
            });
            self.screen
                .as_mut()
                .expect("just set")
                .update(&image.pixels, None);
            return;
        }
        self.screen
            .as_mut()
            .expect("checked above")
            .update(&image.pixels, damage.as_deref());
    }

    /// Answer the client's pending request if anything in it changed.
    fn send_update(&mut self) -> Result<()> {
        let (Some(client), Some(screen)) = (&mut self.client, &mut self.screen) else {
            return Ok(());
        };
        let Some(area) = client.pending else {
            return Ok(());
        };
        if !client.fresh {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let Some(out) = build_update(
            screen,
            &mut client.encoder,
            &mut client.announced_size,
            client.desktop_size,
            area,
        )?
        else {
            return Ok(());
        };
        client.pending = None;
        let (bytes, encoded) = (out.len(), started.elapsed());
        client.send(out)?;
        tracing::debug!(
            bytes,
            encode_ms = encoded.as_secs_f64() * 1000.0,
            "update queued"
        );
        Ok(())
    }
}

/// Whether the one-shot first-frame recapture timer should stay armed.
fn should_recapture_first_frame(
    has_screen: bool,
    frame_in_flight: bool,
    recaptured: bool,
    has_deadline: bool,
) -> bool {
    !has_screen && frame_in_flight && !recaptured && has_deadline
}

/// Bounding rectangle covering both `a` and `b`.
fn union_rect(a: Rect, b: Rect) -> Rect {
    if a.width == 0 || a.height == 0 {
        return b;
    }
    if b.width == 0 || b.height == 0 {
        return a;
    }
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (u32::from(a.x) + u32::from(a.width)).max(u32::from(b.x) + u32::from(b.width));
    let y1 = (u32::from(a.y) + u32::from(a.height)).max(u32::from(b.y) + u32::from(b.height));
    Rect {
        x: x0,
        y: y0,
        width: (x1 - u32::from(x0)).min(u32::from(u16::MAX)) as u16,
        height: (y1 - u32::from(y0)).min(u32::from(u16::MAX)) as u16,
    }
}

/// Whether a VNC pointer message should emit a pointer motion event before
/// any button or wheel action.
fn pointer_needs_motion(
    prev_pos: (u16, u16),
    pos: (u16, u16),
    prev_buttons: u8,
    buttons: u8,
) -> bool {
    let button_changed = (prev_buttons ^ buttons) & 0x07 != 0;
    let wheel_step = buttons & !prev_buttons & 0x78 != 0;
    prev_pos != pos || button_changed || wheel_step
}

/// Build the next `FramebufferUpdate` for a client, or `None` when nothing in
/// `area` has changed. Fails if the screen size differs from `announced_size`
/// and the client does not accept `DesktopSize`.
fn build_update(
    screen: &mut Screen,
    encoder: &mut Encoder,
    announced_size: &mut (u16, u16),
    desktop_size: bool,
    area: Rect,
) -> Result<Option<Vec<u8>>> {
    let (w, h) = screen.size();
    let current = (w as u16, h as u16);
    if *announced_size != current {
        if !desktop_size {
            anyhow::bail!("the screen changed size");
        }
        // RFB requires DesktopSize to be the last rectangle in an update;
        // sending it alone lets the viewer resize its framebuffer before
        // receiving pixels for the new dimensions.
        let mut out = Vec::with_capacity(16);
        proto::update_header(1, &mut out);
        proto::desktop_size(current.0, current.1, &mut out);
        *announced_size = current;
        screen.invalidate(Rect {
            x: 0,
            y: 0,
            width: current.0,
            height: current.1,
        });
        return Ok(Some(out));
    }
    if !screen.has_changes_in(area) {
        return Ok(None);
    }
    let rects = screen.take_changes(area);
    let image = Image {
        width: w,
        height: h,
        pixels: screen.latest(),
    };
    let mut out = Vec::with_capacity(1 << 16);
    proto::update_header(rects.len() as u16, &mut out);
    for rect in rects {
        encoder.rect(&image, rect, &mut out);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_slot_is_given_back_however_the_login_ends() {
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let _a = LoginSlot::take(&count);
            let _b = LoginSlot::take(&count);
            assert_eq!(count.get(), 2);
        }
        assert_eq!(count.get(), 0);
        let c = count.clone();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _slot = LoginSlot::take(&c);
            panic!("a login that panics");
        }));
        assert!(panicked.is_err());
        assert_eq!(count.get(), 0);
    }

    #[test]
    fn desktop_size_is_sent_in_its_own_update_before_pixels() {
        let mut screen = Screen::new(128, 64);
        let pixels = vec![0x7fu8; 128 * 64 * 4];
        screen.update(&pixels, None);
        let mut encoder = Encoder::new(Converter::new(PixelFormat::BGRX), Method::Raw);
        // Simulate a client that received 64x64 in ServerInit before a resize.
        let mut announced = (64, 64);

        let resize_msg = build_update(
            &mut screen,
            &mut encoder,
            &mut announced,
            true,
            Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
        )
        .unwrap()
        .expect("expected DesktopSize update");

        // 4-byte FramebufferUpdate header (1 rect) + 12-byte DesktopSize rect, no pixels.
        assert_eq!(resize_msg.len(), 16);
        assert_eq!(resize_msg[0], 0);
        assert_eq!(u16::from_be_bytes([resize_msg[2], resize_msg[3]]), 1);
        assert_eq!(u16::from_be_bytes([resize_msg[8], resize_msg[9]]), 128);
        assert_eq!(u16::from_be_bytes([resize_msg[10], resize_msg[11]]), 64);
        assert_eq!(
            i32::from_be_bytes([
                resize_msg[12],
                resize_msg[13],
                resize_msg[14],
                resize_msg[15]
            ]),
            number::DESKTOP_SIZE
        );
        assert_eq!(announced, (128, 64));

        // Follow-up request for the new size receives the pixel rectangles.
        let pixel_msg = build_update(
            &mut screen,
            &mut encoder,
            &mut announced,
            true,
            Rect {
                x: 0,
                y: 0,
                width: 128,
                height: 64,
            },
        )
        .unwrap()
        .expect("expected pixel update after DesktopSize");
        assert!(pixel_msg.len() > 16);
        assert_ne!(
            i32::from_be_bytes([pixel_msg[12], pixel_msg[13], pixel_msg[14], pixel_msg[15]]),
            number::DESKTOP_SIZE
        );
    }

    #[test]
    fn resize_without_desktop_size_support_disconnects_client() {
        let mut screen = Screen::new(128, 64);
        let pixels = vec![0u8; 128 * 64 * 4];
        screen.update(&pixels, None);
        let mut encoder = Encoder::new(Converter::new(PixelFormat::BGRX), Method::Raw);
        let mut announced = (64, 64);

        let err = build_update(
            &mut screen,
            &mut encoder,
            &mut announced,
            false,
            Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("changed size"));
    }

    #[test]
    fn union_rect_covers_separate_pending_requests() {
        let a = Rect {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };
        let b = Rect {
            x: 100,
            y: 5,
            width: 20,
            height: 15,
        };
        assert_eq!(
            union_rect(a, b),
            Rect {
                x: 10,
                y: 5,
                width: 110,
                height: 55,
            }
        );
        let empty = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        assert_eq!(union_rect(empty, b), b);
        assert_eq!(union_rect(a, empty), a);
    }

    #[test]
    fn pointer_click_or_wheel_at_same_coordinates_still_sends_motion() {
        assert!(!pointer_needs_motion((50, 60), (50, 60), 0, 0));
        assert!(pointer_needs_motion((50, 60), (51, 60), 0, 0));
        // Button press / release at unchanged coordinates must still warp.
        assert!(pointer_needs_motion((50, 60), (50, 60), 0, 1));
        assert!(pointer_needs_motion((50, 60), (50, 60), 1, 0));
        // Wheel press at unchanged coordinates must still warp.
        assert!(pointer_needs_motion((50, 60), (50, 60), 0, 8));
    }

    #[test]
    fn first_frame_recapture_arms_once_while_waiting_for_initial_screen() {
        assert!(!should_recapture_first_frame(false, false, false, false));
        assert!(should_recapture_first_frame(false, true, false, true));
        // Once recapture fires, it does not repeat.
        assert!(!should_recapture_first_frame(false, true, true, true));
        // Once the first frame arrives, the rescue disarms.
        assert!(!should_recapture_first_frame(true, true, false, true));
    }
}
