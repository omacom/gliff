//! `--control SIDE:HOST`: this machine's pointer and keyboard drive another
//! machine placed on SIDE of this one's screens, with no window. Pushing the
//! pointer past that edge carries it onto the other machine's screen; moving
//! it back across the facing edge, or the release hotkey, returns it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::Context;
use bytes::Bytes;
use gliff_bridge::Bridge;
use gliff_proto::clipboard::CHUNK;
use gliff_proto::{
    ClientCaps, ClientMsg, ClipboardMsg, ServerMsg, FEATURE_KEYBOARD_LOCKS, PROTOCOL_VERSION,
};
use gliff_transport::clipboard::progress::Jobs;
use gliff_transport::clipboard::{self, outbound_channel, Transfers};
use gliff_transport::Framed;
use gliff_transport::{spawn_ssh, SshStream, SshTarget};
use hypr_edge::{EdgeCmd, EdgeConfig, EdgeEvent, Edges, Side};
use hypr_input::{Clipboard, ClipboardEvent};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use xkbcommon::xkb;

/// How long a connection waits for the local keymap before saying hello
/// without one.
const KEYMAP_WAIT: Duration = Duration::from_secs(2);
/// Reconnection backoff after a link drops.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// A link that stayed up this long retries from the first delay again.
const STABLE: Duration = Duration::from_secs(10);
/// How often a link asks the other machine whether it is there.
const KEEPALIVE: Duration = Duration::from_secs(2);
/// A link that hears nothing for this long, or cannot write for this long,
/// is dropped, so its edge stops taking the pointer to a machine that is
/// gone without closing the connection.
const SILENCE: Duration = Duration::from_secs(6);
/// Most clipboard bytes sent in one message. Nothing else is written until a
/// message is out, and the other machine speaks only when spoken to, so on a
/// slow uplink a full [`CHUNK`] would outlast [`SILENCE`] and delay the input
/// behind it. Each of these is acknowledged on its own.
const UPLOAD_CHUNK: usize = 64 * 1024;
/// How long after the pointer comes back from one side another side leaves
/// it here, so a fast return does not carry it straight across this screen.
const SETTLE: Duration = Duration::from_millis(350);

/// When the pointer last came back, and from which side. The window runs
/// each machine's control on a thread of its own, so this is shared by them.
static RETURNED: std::sync::Mutex<Option<(Instant, Side)>> = std::sync::Mutex::new(None);

fn note_return(side: Side) {
    if let Ok(mut returned) = RETURNED.lock() {
        *returned = Some((Instant::now(), side));
    }
}

/// Whether a pointer reaching `side` now is one still moving from a return.
fn still_returning(returned: Option<(Instant, Side)>, side: Side, now: Instant) -> bool {
    returned.is_some_and(|(at, from)| from != side && now.duration_since(at) < SETTLE)
}

/// One `--control` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    pub side: Side,
    pub host: String,
    /// For a machine that runs RDP or RustDesk instead of gliff.
    pub foreign: Option<Foreign>,
}

/// How to reach a machine that runs RDP or RustDesk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Foreign {
    pub target: gliff_foreign::Target,
    /// `None` until read from the keyring.
    pub credentials: Option<gliff_foreign::Credentials>,
    pub known_certificate: Option<String>,
}

/// `SIDE:HOST`, as `--control` takes it.
pub fn parse(text: &str) -> Result<Control, String> {
    let (side, host) = text
        .split_once(':')
        .ok_or_else(|| format!("{text:?} is not SIDE:HOST, such as left:user@host"))?;
    let side =
        Side::parse(side).ok_or_else(|| format!("{side:?} is not left, right, above or below"))?;
    if host.is_empty() {
        return Err(format!("{text:?} names no host"));
    }
    let foreign = match gliff_foreign::Target::parse(host) {
        Some(target) => Some(Foreign {
            target: target?,
            credentials: None,
            known_certificate: None,
        }),
        None => None,
    };
    Ok(Control {
        side,
        host: host.to_string(),
        foreign,
    })
}

/// A chord that hands the pointer and keyboard back, matched by keysym in
/// the local keymap, so it means the same keys whatever the layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    /// XKB modifier names.
    mods: Vec<&'static str>,
    keysym: u32,
}

impl Hotkey {
    /// Forms like `shift+escape` or `ctrl+alt+q`; `None` for `none`.
    pub fn parse(text: &str) -> Result<Option<Self>, String> {
        let text = text.trim();
        if text.is_empty() || text.eq_ignore_ascii_case("none") {
            return Ok(None);
        }
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let key = parts.pop().unwrap_or_default();
        let mods = parts
            .into_iter()
            .map(|m| match m.to_ascii_lowercase().as_str() {
                "shift" => Ok(xkb::MOD_NAME_SHIFT),
                "ctrl" | "control" => Ok(xkb::MOD_NAME_CTRL),
                "alt" => Ok(xkb::MOD_NAME_ALT),
                "super" | "logo" => Ok(xkb::MOD_NAME_LOGO),
                other => Err(format!("{other:?} is not shift, ctrl, alt or super")),
            })
            .collect::<Result<_, _>>()?;
        let name = if key.eq_ignore_ascii_case("esc") {
            "Escape"
        } else {
            key
        };
        let keysym = xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE).raw();
        if key.is_empty() || keysym == 0 {
            return Err(format!("{key:?} is not a key name"));
        }
        Ok(Some(Self { mods, keysym }))
    }

    /// Whether pressing `code` (evdev) with the modifiers of `keys` is this
    /// chord. The key may name the symbol without modifiers (`shift+escape`)
    /// or the one they produce (`shift+exclam`).
    fn matches(&self, keys: &xkb::State, code: u32) -> bool {
        let key = xkb::Keycode::new(code + 8);
        let layout = keys.key_get_layout(key);
        let unmodified = keys
            .get_keymap()
            .key_get_syms_by_level(key, layout, 0)
            .iter()
            .any(|s| s.raw() == self.keysym);
        let produced = keys
            .key_get_syms(key)
            .iter()
            .any(|s| s.raw() == self.keysym);
        (unmodified || produced)
            && self
                .mods
                .iter()
                .all(|m| keys.mod_name_is_active(m, xkb::STATE_MODS_EFFECTIVE))
    }
}

/// The local keyboard's state, for the release hotkey.
fn key_state(keymap: &str) -> Option<xkb::State> {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_string(
        &ctx,
        keymap.to_string(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )?;
    Some(xkb::State::new(&keymap))
}

/// The layout in effect and the locked modifiers, by name, of `keys`.
fn locks_of(keys: &xkb::State) -> (u32, Vec<String>) {
    let keymap = keys.get_keymap();
    let locked = (0..keymap.num_mods())
        .filter(|&i| keys.mod_index_is_active(i, xkb::STATE_MODS_LOCKED))
        .map(|i| keymap.mod_get_name(i).to_string())
        .collect();
    (keys.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE), locked)
}

/// Why a link gave up for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GaveUp {
    LoginRefused,
    EndedByHost,
}

/// What a link reports to the controller.
struct Up {
    side: Side,
    /// The other machine's screen in logical pixels, or `None` when the link
    /// is down.
    extent: Option<(f64, f64)>,
    /// Why the link went down, when it failed.
    error: Option<String>,
    /// Why the link stopped trying, when it gave up for good.
    gave_up: Option<GaveUp>,
}

impl Up {
    fn report(self, host: String) -> Report {
        match (self.extent, self.gave_up) {
            (Some(_), _) => Report::Connected { host },
            (None, Some(GaveUp::LoginRefused)) => Report::LoginRefused {
                host,
                error: self.error.unwrap_or_else(|| "the login was refused".into()),
            },
            (None, Some(GaveUp::EndedByHost)) => Report::EndedByHost {
                host,
                message: self
                    .error
                    .unwrap_or_else(|| "control was ended by the host".into()),
            },
            (None, None) => Report::Disconnected {
                host,
                error: self.error,
            },
        }
    }
}

/// What a running control tells whoever started it.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// The machine answers: its edge takes the pointer.
    Connected { host: String },
    /// The machine cannot be reached now; gliff keeps trying.
    Disconnected { host: String, error: Option<String> },
    /// An RDP or RustDesk machine refused the login: the control ended, and
    /// asking again can help.
    LoginRefused { host: String, error: String },
    /// The other machine ended the control itself: it is not asked again.
    EndedByHost { host: String, message: String },
    /// The control ended, with why when it failed.
    Ended { error: Option<String> },
}

/// A control running on its own thread, as the window starts one. Dropping
/// it stops the control and gives the pointer back.
pub struct Handle {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    /// Run `controls` until stopped, telling `report` how they are doing.
    pub fn spawn(
        controls: Vec<Control>,
        server_bin: String,
        hotkey: String,
        share_clipboard: bool,
        report: std::sync::mpsc::Sender<Report>,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let join = std::thread::Builder::new()
            .name("gliff-control".into())
            .spawn(move || {
                let tell = report.clone();
                let result = drive(
                    &controls,
                    &server_bin,
                    &hotkey,
                    share_clipboard,
                    async {
                        let _ = stopped.await;
                    },
                    Box::new(move |r| {
                        let _ = tell.send(r);
                    }),
                );
                let _ = report.send(Report::Ended {
                    error: result.err().map(|e| format!("{e:#}")),
                });
            })?;
        Ok(Self {
            stop: Some(stop),
            join: Some(join),
        })
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct Link {
    host: String,
    to: UnboundedSender<ClientMsg>,
    extent: Option<(f64, f64)>,
}

/// The input currently going to another machine.
struct Active {
    side: Side,
    x: f64,
    y: f64,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
    /// The layout and locks last sent there.
    locks: Option<(u32, Vec<String>)>,
    /// Keys the compositor listed as down when keyboard focus arrived, until
    /// the following `Modifiers` event says which of them are truly depressed.
    listed: Option<Vec<u32>>,
    /// Keys held there on the word of `listed`, not of a key press seen here.
    adopted: BTreeSet<u32>,
}

/// The modifiers `code` holds down while pressed, in the layout of `keys`;
/// `0` for a key that is no plain modifier. Lock keys return `0` too: pressing
/// them remotely would toggle the lock, which `KeyboardLocks` already carries.
fn modifiers_of(keys: &xkb::State, code: u32) -> u32 {
    let mut alone = xkb::State::new(&keys.get_keymap());
    alone.update_mask(
        0,
        0,
        0,
        0,
        0,
        keys.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
    );
    alone.update_key(
        xkb::Keycode::new(code.saturating_add(8)),
        xkb::KeyDirection::Down,
    );
    if alone.serialize_mods(xkb::STATE_MODS_LATCHED | xkb::STATE_MODS_LOCKED) != 0 {
        return 0;
    }
    alone.serialize_mods(xkb::STATE_MODS_DEPRESSED)
}

fn holds(keys: &xkb::State, code: u32, depressed: u32) -> bool {
    let mods = modifiers_of(keys, code);
    mods != 0 && mods & depressed == mods
}

impl Active {
    /// Reconcile keys listed on keyboard entry and previously adopted keys
    /// against `depressed`, returning `(keys_to_release, keys_to_press)`.
    fn sync_held(&mut self, keys: Option<&xkb::State>, depressed: u32) -> (Vec<u32>, Vec<u32>) {
        let held = |c: u32| keys.is_some_and(|k| holds(k, c, depressed));
        let lifted: Vec<u32> = self.adopted.iter().copied().filter(|&c| !held(c)).collect();
        for c in &lifted {
            self.adopted.remove(c);
            self.keys.remove(c);
        }
        let mut pressed = Vec::new();
        for c in self.listed.take().unwrap_or_default() {
            if held(c) && self.keys.insert(c) {
                self.adopted.insert(c);
                pressed.push(c);
            }
        }
        (lifted, pressed)
    }
}

/// This machine's clipboard, shared with every machine it drives: what is
/// copied here is offered to all of them, and what is copied on one of them
/// becomes the selection here, pasted from that machine.
#[derive(Default)]
struct Shared {
    compositor: Option<Rc<Clipboard>>,
    bridges: RefCell<BTreeMap<Side, Rc<Bridge>>>,
    /// The selection made here, for a machine that connects later.
    selection: RefCell<Option<Vec<String>>>,
    /// The machine whose copy is the selection here.
    holder: Cell<Option<Side>>,
}

impl Shared {
    fn on_compositor(&self, ev: ClipboardEvent) {
        match ev {
            ClipboardEvent::Selection { mime_types } => {
                // Offering nothing withdraws what the machines were offered.
                let mime_types = if crate::clipboard_ui::sensitive_selection(&mime_types) {
                    Vec::new()
                } else {
                    mime_types
                };
                self.holder.set(None);
                *self.selection.borrow_mut() = Some(mime_types.clone());
                let bridges: Vec<_> = self.bridges.borrow().values().cloned().collect();
                for bridge in bridges {
                    bridge.on_compositor_event(ClipboardEvent::Selection {
                        mime_types: mime_types.clone(),
                    });
                }
            }
            paste @ ClipboardEvent::Paste { .. } => {
                let bridge = self
                    .holder
                    .get()
                    .and_then(|side| self.bridges.borrow().get(&side).cloned());
                if let Some(bridge) = bridge {
                    bridge.on_compositor_event(paste);
                }
            }
        }
    }

    fn connected(&self, side: Side, bridge: Rc<Bridge>) {
        let selection = self.selection.borrow().clone();
        if let Some(mime_types) = selection.filter(|_| self.holder.get().is_none()) {
            bridge.on_compositor_event(ClipboardEvent::Selection { mime_types });
        }
        self.bridges.borrow_mut().insert(side, bridge);
    }

    fn disconnected(&self, side: Side) {
        self.bridges.borrow_mut().remove(&side);
        if self.holder.get() == Some(side) {
            self.holder.set(None);
            if let Some(compositor) = &self.compositor {
                compositor.offer(Vec::new());
            }
        }
    }

    fn on_peer(&self, side: Side, msg: ClipboardMsg, payload: Bytes) {
        if let ClipboardMsg::Offer {
            mime_types, files, ..
        } = &msg
        {
            if !mime_types.is_empty() || !files.is_empty() {
                self.holder.set(Some(side));
                // What was copied locally is no longer the selection: withdraw
                // it from every other machine so none keeps an unreadable offer.
                let offered = self
                    .selection
                    .borrow_mut()
                    .take()
                    .is_some_and(|m| !m.is_empty());
                if offered {
                    let others: Vec<_> = self
                        .bridges
                        .borrow()
                        .iter()
                        .filter(|(s, _)| **s != side)
                        .map(|(_, b)| b.clone())
                        .collect();
                    for bridge in others {
                        bridge.on_compositor_event(ClipboardEvent::Selection {
                            mime_types: Vec::new(),
                        });
                    }
                }
            } else if self.holder.get() != Some(side) {
                // That machine's clipboard emptied; ours is not its copy.
                return;
            }
        }
        let bridge = self.bridges.borrow().get(&side).cloned();
        if let Some(bridge) = bridge {
            bridge.on_peer_msg(msg, payload);
        }
    }
}

/// Run `controls` until Ctrl+C or SIGTERM, for `gliff --control`.
pub fn run(
    controls: &[Control],
    server_bin: &str,
    hotkey: &str,
    share_clipboard: bool,
) -> anyhow::Result<()> {
    let mut controls = controls.to_vec();
    let config = crate::Config::load(&crate::Config::default_path());
    for c in &mut controls {
        let Some(f) = c.foreign.as_mut() else {
            continue;
        };
        let saved = crate::secrets::load(&c.host)
            .with_context(|| format!("read {}'s password from the keyring", c.host))?
            .with_context(|| {
                format!(
                    "no password saved for {}: connect to it once from the window and \
                     keep the password in the keyring",
                    c.host
                )
            })?;
        f.credentials = Some(gliff_foreign::Credentials {
            user: saved.user,
            password: saved.password,
        });
        f.known_certificate = config.certificates.get(&c.host).cloned();
    }
    let controls = controls.as_slice();
    let ended = async {
        let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    };
    drive(
        controls,
        server_bin,
        hotkey,
        share_clipboard,
        ended,
        Box::new(|_| {}),
    )
}

fn drive(
    controls: &[Control],
    server_bin: &str,
    hotkey: &str,
    share_clipboard: bool,
    stop: impl std::future::Future<Output = ()>,
    report: Box<dyn FnMut(Report)>,
) -> anyhow::Result<()> {
    let hotkey = Hotkey::parse(hotkey).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "unusable release hotkey; using shift+escape");
        Hotkey::parse("shift+escape").expect("the default hotkey parses")
    });
    let mut sides = BTreeSet::new();
    for c in controls {
        anyhow::ensure!(
            sides.insert(c.side),
            "two machines are on the {} side",
            c.side.name()
        );
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let (ev_tx, ev_rx) = unbounded_channel();
        let edges = Edges::start(
            EdgeConfig {
                target: Default::default(),
                sides: sides.iter().copied().collect(),
            },
            Box::new(move |e| {
                let _ = ev_tx.send(e);
            }),
        )
        .context("set up the screen edges")?;
        let (keymap_tx, keymap_rx) = watch::channel(String::new());
        let (up_tx, up_rx) = unbounded_channel();
        let (clip_tx, mut clip_rx) = unbounded_channel();
        let compositor = share_clipboard
            .then(|| {
                Clipboard::start(
                    Default::default(),
                    Box::new(move |ev| {
                        let _ = clip_tx.send(ev);
                    }),
                )
                .map_err(|e| tracing::warn!(error = %e, "clipboard bridge unavailable"))
                .ok()
                .map(Rc::new)
            })
            .flatten();
        let shared = Rc::new(Shared {
            compositor,
            ..Shared::default()
        });
        tokio::task::spawn_local({
            let shared = shared.clone();
            async move {
                while let Some(ev) = clip_rx.recv().await {
                    shared.on_compositor(ev);
                }
            }
        });
        let mut links = BTreeMap::new();
        for c in controls {
            if let Some(foreign) = c.foreign.clone() {
                let (to, from) = unbounded_channel();
                tokio::task::spawn_local(foreign_link(
                    c.side,
                    c.host.clone(),
                    foreign,
                    up_tx.clone(),
                    from,
                ));
                links.insert(
                    c.side,
                    Link {
                        host: c.host.clone(),
                        to,
                        extent: None,
                    },
                );
                continue;
            }
            let mut target = SshTarget::new(c.host.clone());
            target.server_bin = server_bin.to_string();
            target.server_args = vec!["--control".into(), c.side.opposite().name().into()];
            let (to, from) = unbounded_channel();
            tokio::task::spawn_local(link(
                c.side,
                target,
                keymap_rx.clone(),
                up_tx.clone(),
                from,
                shared.clone(),
            ));
            links.insert(
                c.side,
                Link {
                    host: c.host.clone(),
                    to,
                    extent: None,
                },
            );
        }
        let mut controller = Controller {
            edges,
            links,
            active: None,
            hotkey,
            keymap: keymap_tx,
            keys: None,
            report,
        };
        controller.run(ev_rx, up_rx, stop).await
    })
}

struct Controller {
    edges: Edges,
    links: BTreeMap<Side, Link>,
    active: Option<Active>,
    hotkey: Option<Hotkey>,
    keymap: watch::Sender<String>,
    /// The local keyboard's state, while the keymap is known.
    keys: Option<xkb::State>,
    report: Box<dyn FnMut(Report)>,
}

impl Controller {
    async fn run(
        &mut self,
        mut events: UnboundedReceiver<EdgeEvent>,
        mut ups: UnboundedReceiver<Up>,
        stop: impl std::future::Future<Output = ()>,
    ) -> anyhow::Result<()> {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Some(event) => self.on_edge(event),
                    None => anyhow::bail!("the screen edges stopped"),
                },
                Some(up) = ups.recv() => self.on_link(up),
                _ = &mut stop => break,
            }
        }
        self.release();
        Ok(())
    }

    fn send(&self, side: Side, msg: ClientMsg) {
        if let Some(link) = self.links.get(&side) {
            let _ = link.to.send(msg);
        }
    }

    fn on_link(&mut self, up: Up) {
        // Return the pointer from a machine that is gone while its size
        // still says where along the edge it was.
        if up.extent.is_none() && self.active.as_ref().is_some_and(|a| a.side == up.side) {
            self.release();
        }
        let Some(link) = self.links.get_mut(&up.side) else {
            return;
        };
        let side = up.side;
        let extent = up.extent;
        let armed = extent.is_some();
        link.extent = extent;
        let host = link.host.clone();
        let report = up.report(host.clone());
        match (&report, extent) {
            (Report::Connected { .. }, Some((w, h))) => {
                tracing::info!(
                    %host,
                    width = w,
                    height = h,
                    "move the pointer past the {} edge to control it",
                    side.name()
                );
            }
            (Report::LoginRefused { .. }, _) => tracing::warn!(%host, "login refused"),
            (Report::EndedByHost { message, .. }, _) => {
                tracing::info!(%host, %message, "control ended by host");
            }
            _ => tracing::info!(%host, "not connected"),
        }
        (self.report)(report);
        let _ = self.edges.send(EdgeCmd::Arm { side, armed });
    }

    fn on_edge(&mut self, event: EdgeEvent) {
        match event {
            EdgeEvent::Keymap(text) => {
                self.keys = key_state(&text);
                if self.keys.is_none() {
                    tracing::warn!("the local keymap does not compile; no release hotkey");
                }
                self.keymap.send_replace(text);
            }
            EdgeEvent::Entered { side, along } => self.enter(side, along),
            EdgeEvent::Motion { dx, dy } => self.motion(dx, dy),
            EdgeEvent::Key { code, pressed } => {
                let hotkey = pressed
                    && self
                        .hotkey
                        .as_ref()
                        .zip(self.keys.as_ref())
                        .is_some_and(|(h, keys)| h.matches(keys, code));
                if hotkey && self.active.is_some() {
                    self.release();
                    return;
                }
                let Some(a) = self.active.as_mut() else {
                    return;
                };
                a.listed = None;
                a.adopted.remove(&code);
                if pressed {
                    a.keys.insert(code);
                } else if !a.keys.remove(&code) {
                    // Pressed before the capture, so the other machine never
                    // saw it go down.
                    return;
                }
                let side = a.side;
                self.send(
                    side,
                    ClientMsg::Key {
                        keycode: code,
                        pressed,
                    },
                );
            }
            EdgeEvent::HeldKeys(keys) => {
                if let Some(a) = self.active.as_mut() {
                    a.listed = Some(keys);
                }
            }
            EdgeEvent::Modifiers {
                depressed,
                latched,
                locked,
                group,
            } => {
                if let Some(keys) = self.keys.as_mut() {
                    keys.update_mask(depressed, latched, locked, 0, 0, group);
                }
                let synced = self
                    .active
                    .as_mut()
                    .map(|a| (a.side, a.sync_held(self.keys.as_ref(), depressed)));
                if let Some((side, (lifted, pressed))) = synced {
                    for code in lifted {
                        self.send(
                            side,
                            ClientMsg::Key {
                                keycode: code,
                                pressed: false,
                            },
                        );
                    }
                    for code in pressed {
                        self.send(
                            side,
                            ClientMsg::Key {
                                keycode: code,
                                pressed: true,
                            },
                        );
                    }
                }
                self.send_locks();
            }
            EdgeEvent::Button { button, pressed } => {
                let Some(a) = self.active.as_mut() else {
                    return;
                };
                if pressed {
                    a.buttons.insert(button);
                } else if !a.buttons.remove(&button) {
                    return;
                }
                let side = a.side;
                self.send(side, ClientMsg::PointerButton { button, pressed });
            }
            EdgeEvent::Axis {
                axis,
                value,
                discrete,
                stop,
            } => {
                let Some(side) = self.active.as_ref().map(|a| a.side) else {
                    return;
                };
                let axis = match axis {
                    hypr_edge::Axis::Vertical => gliff_proto::Axis::Vertical,
                    hypr_edge::Axis::Horizontal => gliff_proto::Axis::Horizontal,
                };
                self.send(
                    side,
                    ClientMsg::PointerAxis {
                        axis,
                        value,
                        discrete,
                        stop,
                    },
                );
            }
            EdgeEvent::Lost => {
                tracing::info!("the compositor took the pointer back");
                self.release_remote();
            }
            EdgeEvent::Error(e) => tracing::warn!(error = %e, "screen edge"),
        }
    }

    fn enter(&mut self, side: Side, along: f64) {
        let returned = RETURNED.lock().ok().and_then(|r| *r);
        if still_returning(returned, side, Instant::now()) {
            tracing::info!(side = side.name(), "pointer still moving from a return");
            let _ = self.edges.send(EdgeCmd::Release { along });
            return;
        }
        let Some((w, h)) = self.links.get(&side).and_then(|l| l.extent) else {
            let _ = self.edges.send(EdgeCmd::Release { along });
            return;
        };
        let (x, y) = entry_point(side, along, (w, h));
        self.active = Some(Active {
            side,
            x,
            y,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            locks: None,
            listed: None,
            adopted: BTreeSet::new(),
        });
        self.send(side, ClientMsg::PointerMotion { x, y });
        self.send_locks();
    }

    /// Give the other machine this keyboard's layout and locks (Caps Lock,
    /// Num Lock) when they differ from what it last got, so keys type there
    /// as they would here.
    fn send_locks(&mut self) {
        let (Some(keys), Some(a)) = (self.keys.as_ref(), self.active.as_mut()) else {
            return;
        };
        let locks = locks_of(keys);
        if a.locks.as_ref() == Some(&locks) {
            return;
        }
        a.locks = Some(locks.clone());
        let side = a.side;
        let (layout, locked) = locks;
        self.send(side, ClientMsg::KeyboardLocks { layout, locked });
    }

    fn motion(&mut self, dx: f64, dy: f64) {
        let Some(a) = self.active.as_mut() else {
            return;
        };
        let Some(extent) = self.links.get(&a.side).and_then(|l| l.extent) else {
            return;
        };
        a.x += dx;
        a.y += dy;
        // A held button keeps the pointer there: a drag cannot cross.
        if a.buttons.is_empty() {
            if let Some(along) = crossed_back(a.side, (a.x, a.y), extent) {
                self.release_at(along);
                return;
            }
        }
        let (w, h) = extent;
        a.x = a.x.clamp(0.0, w - 1.0);
        a.y = a.y.clamp(0.0, h - 1.0);
        let (side, x, y) = (a.side, a.x, a.y);
        self.send(side, ClientMsg::PointerMotion { x, y });
    }

    /// Let go of every key and button the other machine holds for us.
    fn release_remote(&mut self) -> Option<Active> {
        let a = self.active.take()?;
        note_return(a.side);
        for &keycode in &a.keys {
            self.send(
                a.side,
                ClientMsg::Key {
                    keycode,
                    pressed: false,
                },
            );
        }
        for &button in &a.buttons {
            self.send(
                a.side,
                ClientMsg::PointerButton {
                    button,
                    pressed: false,
                },
            );
        }
        Some(a)
    }

    fn release_at(&mut self, along: f64) {
        if self.release_remote().is_some() {
            let _ = self.edges.send(EdgeCmd::Release { along });
        }
    }

    /// Return the pointer at the point along the edge it is at now.
    fn release(&mut self) {
        let Some(a) = self.active.as_ref() else {
            return;
        };
        let along = self
            .links
            .get(&a.side)
            .and_then(|l| l.extent)
            .map_or(0.5, |(w, h)| along_edge(a.side, (a.x, a.y), (w, h)));
        self.release_at(along);
    }
}

/// Where the pointer lands on the other machine's screen, `extent` in
/// logical pixels, when it leaves this one's `side` edge `along` it.
fn entry_point(side: Side, along: f64, (w, h): (f64, f64)) -> (f64, f64) {
    let along = along.clamp(0.0, 1.0);
    match side {
        Side::Left => (w - 1.0, along * (h - 1.0)),
        Side::Right => (0.0, along * (h - 1.0)),
        Side::Above => (along * (w - 1.0), h - 1.0),
        Side::Below => (along * (w - 1.0), 0.0),
    }
}

/// How far along the shared edge a point of the other screen is.
fn along_edge(side: Side, (x, y): (f64, f64), (w, h): (f64, f64)) -> f64 {
    let ratio = |v: f64, len: f64| (v / (len - 1.0).max(1.0)).clamp(0.0, 1.0);
    if side.is_vertical() {
        ratio(y, h)
    } else {
        ratio(x, w)
    }
}

/// Whether the pointer, at `pos` on the other screen, has crossed back over
/// the edge shared with this machine; if so, where along it.
fn crossed_back(side: Side, pos: (f64, f64), (w, h): (f64, f64)) -> Option<f64> {
    let (x, y) = pos;
    let crossed = match side {
        Side::Left => x > w - 1.0,
        Side::Right => x < 0.0,
        Side::Above => y > h - 1.0,
        Side::Below => y < 0.0,
    };
    crossed.then(|| along_edge(side, pos, (w, h)))
}

/// How a control session ended.
#[derive(Debug, PartialEq, Eq)]
enum SessionEnd {
    /// Local control was stopped (`out` closed).
    Stopped,
    /// The remote host intentionally stopped its control server; do not reconnect.
    EndedByHost(String),
    /// The connection closed cleanly without an error notice.
    Closed,
}

/// Map a session outcome to `(error, gave_up)`, or `None` when stopped locally.
fn outcome(ended: anyhow::Result<SessionEnd>) -> Option<(Option<String>, Option<GaveUp>)> {
    match ended {
        Ok(SessionEnd::Stopped) => None,
        Ok(SessionEnd::EndedByHost(message)) => Some((Some(message), Some(GaveUp::EndedByHost))),
        Ok(SessionEnd::Closed) => Some((None, None)),
        Err(e) => Some((Some(format!("{e:#}")), None)),
    }
}

/// Keep a connection to one machine, reconnecting with backoff.
async fn link(
    side: Side,
    target: SshTarget,
    mut keymap: watch::Receiver<String>,
    up: UnboundedSender<Up>,
    mut out: UnboundedReceiver<ClientMsg>,
    shared: Rc<Shared>,
) {
    let mut delay = RETRY_FIRST;
    loop {
        let started = Instant::now();
        let ended = session(side, &target, &mut keymap, &up, &mut out, &shared).await;
        shared.disconnected(side);
        if out.is_closed() {
            return;
        }
        let Some((error, gave_up)) = outcome(ended) else {
            return;
        };
        match (&error, gave_up) {
            (Some(message), Some(GaveUp::EndedByHost)) => {
                tracing::info!(host = %target.host, %message, "control ended by host");
            }
            (Some(error), _) => {
                tracing::warn!(host = %target.host, %error, "connection failed");
            }
            (None, _) => {
                tracing::info!(host = %target.host, "connection closed");
            }
        }
        let _ = up.send(Up {
            side,
            extent: None,
            error,
            gave_up,
        });
        if gave_up.is_some() {
            return;
        }
        while out.try_recv().is_ok() {}
        if started.elapsed() > STABLE {
            delay = RETRY_FIRST;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RETRY_MAX);
    }
}

/// Keep a connection to a machine that runs RDP or RustDesk, reconnecting
/// with backoff, until its login is refused: trying a refused password
/// again would only lock the account.
/// Keep `fingerprint` as `host`'s certificate in the config, as the window
/// does after showing it, so later runs refuse another.
fn keep_certificate(host: &str, fingerprint: &str) {
    tracing::info!(%host, %fingerprint, "keeping the certificate");
    let saved = crate::Config::update(&crate::Config::default_path(), |c| {
        c.certificates
            .insert(host.to_string(), fingerprint.to_string())
    });
    if let Err(e) = saved {
        tracing::warn!(error = %e, "cannot save the certificate");
    }
}

async fn foreign_link(
    side: Side,
    host: String,
    foreign: Foreign,
    up: UnboundedSender<Up>,
    mut out: UnboundedReceiver<ClientMsg>,
) {
    use gliff_foreign::{Error, Event, Purpose};
    let Some(credentials) = foreign.credentials.clone() else {
        let _ = up.send(Up {
            side,
            extent: None,
            error: Some("no password given".into()),
            gave_up: Some(GaveUp::LoginRefused),
        });
        return;
    };
    let mut delay = RETRY_FIRST;
    // The certificate to hold the server to: the saved one, or the first
    // one seen here, so a reconnect refuses another.
    let mut known = foreign.known_certificate.clone();
    loop {
        let started = Instant::now();
        let mut learned = None;
        let result = gliff_foreign::run(
            &foreign.target,
            &credentials,
            Purpose::Control,
            known.as_deref(),
            &mut out,
            &mut |e| match e {
                // Kept at once, so a control stopped mid-session still
                // refuses another certificate next time.
                Event::NewCertificate(fingerprint) => {
                    keep_certificate(&host, &fingerprint);
                    learned = Some(fingerprint);
                }
                Event::Connected { width, height, .. } | Event::Resized { width, height } => {
                    let _ = up.send(Up {
                        side,
                        extent: Some((f64::from(width), f64::from(height))),
                        error: None,
                        gave_up: None,
                    });
                }
                _ => {}
            },
        )
        .await;
        if let Some(fingerprint) = learned {
            known = Some(fingerprint);
        }
        let (error, gave_up) = match result {
            // The control stopped.
            Ok(()) if out.is_closed() => return,
            Ok(()) => (None, None),
            Err(e @ (Error::Auth(_) | Error::CertificateChanged { .. })) => {
                (Some(e.to_string()), Some(GaveUp::LoginRefused))
            }
            Err(Error::Other(e)) => (Some(format!("{e:#}")), None),
        };
        tracing::warn!(%host, error = ?error, "connection ended");
        let _ = up.send(Up {
            side,
            extent: None,
            error,
            gave_up,
        });
        if gave_up.is_some() {
            return;
        }
        while out.try_recv().is_ok() {}
        if started.elapsed() > STABLE {
            delay = RETRY_FIRST;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RETRY_MAX);
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// When a link's last bytes arrived. Kept per byte rather than per message,
/// so a clipboard chunk that takes longer than [`SILENCE`] on a slow link
/// does not pass for a machine that is gone.
#[derive(Clone)]
struct Heard(Arc<Mutex<Instant>>);

impl Heard {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn mark(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn elapsed(&self) -> Duration {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }
}

/// Marks [`Heard`] each time bytes arrive.
struct Listen<R> {
    inner: R,
    heard: Heard,
}

impl<R: AsyncRead + Unpin> AsyncRead for Listen<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.heard.mark();
        }
        read
    }
}

enum Incoming {
    Ping(u64),
    EndedByHost(String),
    Clipboard(ClipboardMsg, Bytes),
    Other,
}

fn spawn_reader<R>(
    mut reader: Framed<R>,
) -> (
    tokio::sync::mpsc::Receiver<anyhow::Result<Option<Incoming>>>,
    AbortOnDrop,
)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let handle = tokio::spawn(async move {
        loop {
            let item = match reader.read_msg::<ServerMsg>().await {
                Ok(ServerMsg::Ping { t }) => Ok(Some(Incoming::Ping(t))),
                Ok(ServerMsg::Error { code, message, .. })
                    if code == gliff_proto::ERROR_ENDED_BY_HOST =>
                {
                    Ok(Some(Incoming::EndedByHost(message)))
                }
                Ok(msg) => match msg.into_clipboard() {
                    Ok(clip) => {
                        let payload = match &clip {
                            ClipboardMsg::Data { data_len, .. } => {
                                if *data_len as usize > CHUNK {
                                    Err(anyhow::anyhow!(
                                        "clipboard chunk of {data_len} bytes exceeds the limit"
                                    ))
                                } else {
                                    reader.read_payload(*data_len).await.map_err(Into::into)
                                }
                            }
                            _ => Ok(Bytes::new()),
                        };
                        payload.map(|p| Some(Incoming::Clipboard(clip, p)))
                    }
                    Err(_) => Ok(Some(Incoming::Other)),
                },
                Err(gliff_transport::Error::Closed) => Ok(None),
                Err(e) => Err(e.into()),
            };
            let done = matches!(item, Ok(None) | Ok(Some(Incoming::EndedByHost(_))) | Err(_));
            if tx.send(item).await.is_err() || done {
                return;
            }
        }
    });
    (rx, AbortOnDrop(handle))
}

async fn session(
    side: Side,
    target: &SshTarget,
    keymap: &mut watch::Receiver<String>,
    up: &UnboundedSender<Up>,
    out: &mut UnboundedReceiver<ClientMsg>,
    shared: &Shared,
) -> anyhow::Result<SessionEnd> {
    let SshStream {
        child: _child,
        stdin,
        stdout,
    } = spawn_ssh(target).context("start ssh")?;
    session_io(
        side, stdout, stdin, keymap, up, out, shared, KEEPALIVE, SILENCE,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn session_io<R, W>(
    side: Side,
    stdout: R,
    stdin: W,
    keymap: &mut watch::Receiver<String>,
    up: &UnboundedSender<Up>,
    out: &mut UnboundedReceiver<ClientMsg>,
    shared: &Shared,
    keepalive_every: Duration,
    silence_limit: Duration,
) -> anyhow::Result<SessionEnd>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let heard = Heard::new();
    let mut reader = Framed::new(Listen {
        inner: stdout,
        heard: heard.clone(),
    });
    let mut writer = Framed::new(stdin);
    let _ = tokio::time::timeout(KEYMAP_WAIT, keymap.wait_for(|k| !k.is_empty())).await;
    let first_keymap = keymap.borrow_and_update().clone();
    writer
        .write_msg(&ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            keymap: first_keymap,
            caps: ClientCaps {
                codecs: Vec::new(),
                max_width: 0,
                max_height: 0,
                chroma: Vec::new(),
                features: Vec::new(),
            },
        })
        .await?;
    // Whether that server takes `KeyboardLocks`; one that does not is not
    // sent them.
    let (extent, takes_locks) = loop {
        match reader.read_msg::<ServerMsg>().await? {
            ServerMsg::HelloAck {
                version,
                outputs,
                features,
                ..
            } => {
                anyhow::ensure!(
                    version == PROTOCOL_VERSION,
                    "the other machine speaks protocol {version}, this one {PROTOCOL_VERSION}"
                );
                let o = outputs
                    .first()
                    .context("the other machine named no screen")?;
                let s = f64::from(o.scale_milli.max(500)) / 1000.0;
                tracing::debug!(output = %o.name, "controlling");
                break (
                    (
                        (f64::from(o.width) / s).round().max(1.0),
                        (f64::from(o.height) / s).round().max(1.0),
                    ),
                    features.iter().any(|f| f == FEATURE_KEYBOARD_LOCKS),
                );
            }
            ServerMsg::Error { code, message, .. } if code == gliff_proto::ERROR_ENDED_BY_HOST => {
                return Ok(SessionEnd::EndedByHost(message));
            }
            ServerMsg::Error { message, .. } => anyhow::bail!("{message}"),
            ServerMsg::Ping { t } => writer.write_msg(&ClientMsg::Pong { t }).await?,
            _ => {}
        }
    };
    let _ = up.send(Up {
        side,
        extent: Some(extent),
        error: None,
        gave_up: None,
    });
    let (clip_out_tx, mut clip_out) = outbound_channel();
    shared.connected(
        side,
        Rc::new(Bridge::new(
            Transfers::with_chunk(clip_out_tx, clipboard::Side::Client, UPLOAD_CHUNK),
            Jobs::new(|_, _| {}),
            shared.compositor.clone(),
        )),
    );
    // Read complete messages (including clipboard payloads) on a separate task
    // so a stalled clipboard chunk never blocks outgoing input or the silence
    // check, which counts the bytes `Listen` sees rather than whole messages.
    let (mut incoming, _reader_guard) = spawn_reader(reader);
    let mut keymap_alive = true;
    // The last layout and locks written. Keymaps and locks reach this loop by
    // separate ways, so the locks are written again after each keymap: a
    // layout the old keymap lacked would otherwise have been dropped.
    let mut locks: Option<ClientMsg> = None;
    heard.mark();
    let mut keepalive = tokio::time::interval(keepalive_every);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            msg = out.recv() => match msg {
                Some(ClientMsg::KeyboardLocks { .. }) if !takes_locks => {}
                Some(msg @ ClientMsg::KeyboardLocks { .. }) => {
                    write(&mut writer, &msg).await?;
                    locks = Some(msg);
                }
                Some(msg) => write(&mut writer, &msg).await?,
                None => return Ok(SessionEnd::Stopped),
            },
            Some((msg, payload)) = clip_out.recv() => {
                write_with(&mut writer, &ClientMsg::from(msg), &payload).await?;
            }
            changed = keymap.changed(), if keymap_alive => match changed {
                Ok(()) => {
                    let text = keymap.borrow_and_update().clone();
                    if !text.is_empty() {
                        write(&mut writer, &ClientMsg::Keymap { keymap: text }).await?;
                        if let Some(locks) = &locks {
                            write(&mut writer, locks).await?;
                        }
                    }
                }
                Err(_) => keymap_alive = false,
            },
            read = incoming.recv() => {
                heard.mark();
                match read {
                    Some(Ok(Some(Incoming::Ping(t)))) => {
                        write(&mut writer, &ClientMsg::Pong { t }).await?;
                    }
                    Some(Ok(Some(Incoming::EndedByHost(message)))) => {
                        return Ok(SessionEnd::EndedByHost(message));
                    }
                    Some(Ok(Some(Incoming::Clipboard(clip, payload)))) => {
                        shared.on_peer(side, clip, payload);
                    }
                    Some(Ok(Some(Incoming::Other))) => {}
                    Some(Ok(None)) | None => return Ok(SessionEnd::Closed),
                    Some(Err(e)) => return Err(e),
                }
            }
            _ = keepalive.tick() => {
                anyhow::ensure!(
                    heard.elapsed() < silence_limit,
                    "the other machine stopped answering"
                );
                let t = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                write(&mut writer, &ClientMsg::Ping { t }).await?;
            }
        }
    }
}

/// Write `msg`, giving up on a link that takes longer than [`SILENCE`].
async fn write<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut Framed<W>,
    msg: &ClientMsg,
) -> anyhow::Result<()> {
    write_with(writer, msg, &[]).await
}

/// [`write`], with the chunk that follows a clipboard message.
async fn write_with<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut Framed<W>,
    msg: &ClientMsg,
    payload: &[u8],
) -> anyhow::Result<()> {
    let written = async {
        if payload.is_empty() {
            writer.write_msg(msg).await
        } else {
            writer.write_msg_with_payloads(msg, &[payload]).await
        }
    };
    tokio::time::timeout(SILENCE, written)
        .await
        .map_err(|_| anyhow::anyhow!("the other machine stopped taking input"))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(mime: &[&str]) -> ClipboardMsg {
        ClipboardMsg::Offer {
            serial: 1,
            seen_server: None,
            mime_types: mime.iter().map(|m| m.to_string()).collect(),
            files: Vec::new(),
        }
    }

    #[test]
    fn the_last_copy_holds_the_clipboard() {
        let shared = Shared::default();
        shared.on_compositor(ClipboardEvent::Selection {
            mime_types: vec!["text/plain".into()],
        });
        assert_eq!(shared.holder.get(), None);

        shared.on_peer(Side::Left, offer(&["text/plain"]), Bytes::new());
        assert_eq!(shared.holder.get(), Some(Side::Left));
        assert!(shared.selection.borrow().is_none());

        // Another machine's clipboard emptying takes nothing from the holder.
        shared.on_peer(Side::Right, offer(&[]), Bytes::new());
        assert_eq!(shared.holder.get(), Some(Side::Left));

        shared.on_peer(Side::Right, offer(&["text/plain"]), Bytes::new());
        assert_eq!(shared.holder.get(), Some(Side::Right));

        // A machine that was not holding it going away changes nothing.
        shared.disconnected(Side::Left);
        assert_eq!(shared.holder.get(), Some(Side::Right));
        shared.disconnected(Side::Right);
        assert_eq!(shared.holder.get(), None);

        shared.on_peer(Side::Left, offer(&["text/plain"]), Bytes::new());
        shared.on_compositor(ClipboardEvent::Selection {
            mime_types: vec!["text/html".into()],
        });
        assert_eq!(shared.holder.get(), None);
        assert_eq!(
            shared.selection.borrow().as_deref(),
            Some(&["text/html".to_string()][..])
        );

        shared.on_compositor(ClipboardEvent::Selection {
            mime_types: vec!["text/plain".into(), "x-kde-passwordManagerHint".into()],
        });
        assert_eq!(shared.selection.borrow().as_deref(), Some(&[][..]));
    }

    #[test]
    fn a_return_keeps_the_pointer_from_the_other_side_for_a_moment() {
        let at = Instant::now();
        let returned = Some((at, Side::Left));
        assert!(still_returning(returned, Side::Right, at));
        assert!(still_returning(
            returned,
            Side::Right,
            at + SETTLE - Duration::from_millis(1)
        ));
        assert!(!still_returning(returned, Side::Right, at + SETTLE));
        // Going straight back where it came from is not a mistake.
        assert!(!still_returning(returned, Side::Left, at));
        assert!(!still_returning(None, Side::Right, at));
    }

    #[test]
    fn parses_side_and_host() {
        assert_eq!(
            parse("left:node@NODE.local").unwrap(),
            Control {
                side: Side::Left,
                host: "node@NODE.local".into(),
                foreign: None,
            }
        );
        let c = parse("right:rustdesk://pc").unwrap();
        assert_eq!(c.host, "rustdesk://pc");
        assert_eq!(
            c.foreign.map(|f| f.target.kind),
            Some(gliff_foreign::Kind::RustDesk)
        );
        assert!(parse("right:rdp://").is_err());
        assert!(parse("node@NODE.local").is_err());
        assert!(parse("middle:host").is_err());
        assert!(parse("right:").is_err());
    }

    #[test]
    fn names_the_layout_and_locks_in_effect() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &ctx,
            "",
            "",
            "us,es",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let mut keys = xkb::State::new(&keymap);
        assert_eq!(locks_of(&keys), (0, Vec::new()));
        let caps = 1 << keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        keys.update_mask(0, 0, caps, 0, 0, 1);
        assert_eq!(locks_of(&keys), (1, vec![xkb::MOD_NAME_CAPS.to_string()]));
    }

    #[test]
    fn matches_hotkeys_by_keysym_in_the_layout() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let state = |layout: &str, variant: &str| {
            let keymap = xkb::Keymap::new_from_names(
                &ctx,
                "",
                "",
                layout,
                variant,
                None,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .unwrap();
            xkb::State::new(&keymap)
        };
        let press = |s: &mut xkb::State, code: u32| {
            s.update_key(xkb::Keycode::new(code + 8), xkb::KeyDirection::Down);
        };
        const ESC: u32 = 1;
        const LEFT_SHIFT: u32 = 42;
        const RIGHT_SHIFT: u32 = 54;
        const CTRL: u32 = 29;
        const ALT: u32 = 56;
        const Q: u32 = 16;
        const X: u32 = 45;

        let hk = Hotkey::parse("shift+escape").unwrap().unwrap();
        let mut us = state("us", "");
        assert!(!hk.matches(&us, ESC), "Escape alone");
        press(&mut us, RIGHT_SHIFT);
        assert!(hk.matches(&us, ESC));
        assert!(!hk.matches(&us, Q));

        // A shifted symbol: on US, shift+1 types !.
        const ONE: u32 = 2;
        let hk = Hotkey::parse("shift+exclam").unwrap().unwrap();
        let mut us = state("us", "");
        assert!(!hk.matches(&us, ONE), "1 alone");
        press(&mut us, LEFT_SHIFT);
        assert!(hk.matches(&us, ONE));

        // On Dvorak the key that types q is where QWERTY has x.
        let hk = Hotkey::parse("Ctrl+Alt+q").unwrap().unwrap();
        let mut dvorak = state("us", "dvorak");
        press(&mut dvorak, CTRL);
        press(&mut dvorak, ALT);
        assert!(hk.matches(&dvorak, X));
        assert!(!hk.matches(&dvorak, Q));
        let mut es = state("es", "");
        press(&mut es, LEFT_SHIFT);
        assert!(!hk.matches(&es, Q), "shift is not ctrl+alt");

        assert_eq!(Hotkey::parse("none").unwrap(), None);
        assert!(Hotkey::parse("esc").unwrap().is_some());
        assert!(Hotkey::parse("super+F12").unwrap().is_some());
        assert!(Hotkey::parse("hyper+q").is_err());
        assert!(Hotkey::parse("ctrl+").is_err());
        assert!(Hotkey::parse("ctrl+nokey").is_err());
    }

    #[test]
    fn enters_at_the_facing_edge_and_crosses_back_over_it() {
        let extent = (1920.0, 1080.0);
        assert_eq!(entry_point(Side::Left, 0.5, extent), (1919.0, 539.5));
        assert_eq!(entry_point(Side::Right, 0.0, extent), (0.0, 0.0));
        assert_eq!(entry_point(Side::Above, 1.0, extent), (1919.0, 1079.0));
        assert_eq!(entry_point(Side::Below, 0.5, extent), (959.5, 0.0));

        assert_eq!(crossed_back(Side::Left, (1919.0, 539.5), extent), None);
        assert_eq!(crossed_back(Side::Left, (1919.5, 539.5), extent), Some(0.5));
        assert_eq!(crossed_back(Side::Right, (-0.1, 1079.0), extent), Some(1.0));
        assert_eq!(crossed_back(Side::Right, (5.0, 10.0), extent), None);
        assert_eq!(crossed_back(Side::Above, (0.0, 1080.0), extent), Some(0.0));
        assert_eq!(crossed_back(Side::Below, (959.5, -1.0), extent), Some(0.5));
    }

    #[tokio::test]
    async fn ended_by_host_stops_control_session_permanently() {
        let (c2s_w, c2s_r) = tokio::io::duplex(4096);
        let (s2c_w, s2c_r) = tokio::io::duplex(4096);
        let (mut km_tx, mut km_rx) = watch::channel(String::from("xkb"));
        let _keep_km = &mut km_tx;
        let (up_tx, mut up_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::default();

        let server = tokio::spawn(async move {
            let mut r = Framed::new(c2s_r);
            let mut w = Framed::new(s2c_w);
            let _hello: ClientMsg = r.read_msg().await.unwrap();
            w.write_msg(&ServerMsg::HelloAck {
                version: PROTOCOL_VERSION,
                session: gliff_proto::SessionInfo {
                    headless: false,
                    output: "eDP-1".into(),
                },
                outputs: vec![gliff_proto::OutputInfo {
                    name: "eDP-1".into(),
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                }],
                features: Vec::new(),
            })
            .await
            .unwrap();
            w.write_msg(&ServerMsg::Error {
                code: gliff_proto::ERROR_ENDED_BY_HOST,
                message: "host stopped".into(),
                version: None,
            })
            .await
            .unwrap();
        });

        let ended = session_io(
            Side::Right,
            s2c_r,
            c2s_w,
            &mut km_rx,
            &up_tx,
            &mut out_rx,
            &shared,
            Duration::from_secs(5),
            Duration::from_secs(15),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(ended, SessionEnd::EndedByHost("host stopped".into()));
        assert!(up_rx.recv().await.unwrap().extent.is_some());
    }

    #[tokio::test]
    async fn stalled_clipboard_payload_does_not_block_input_or_silence_timeout() {
        use tokio::io::AsyncWriteExt;

        let (c2s_w, c2s_r) = tokio::io::duplex(4096);
        let (mut s2c_w, s2c_r) = tokio::io::duplex(4096);
        let (mut km_tx, mut km_rx) = watch::channel(String::from("xkb"));
        let _keep_km = &mut km_tx;
        let (up_tx, _up_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::default();

        let server = tokio::spawn(async move {
            let mut r = Framed::new(c2s_r);
            let _hello: ClientMsg = r.read_msg().await.unwrap();
            let mut w = Framed::new(&mut s2c_w);
            w.write_msg(&ServerMsg::HelloAck {
                version: PROTOCOL_VERSION,
                session: gliff_proto::SessionInfo {
                    headless: false,
                    output: "eDP-1".into(),
                },
                outputs: vec![gliff_proto::OutputInfo {
                    name: "eDP-1".into(),
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                }],
                features: Vec::new(),
            })
            .await
            .unwrap();
            // Serialize a ClipboardData frame with 1024 payload bytes, then
            // write only the header, body, and first 4 payload bytes and stall.
            let mut framed_buf = Vec::new();
            Framed::new(&mut framed_buf)
                .write_msg_with_payloads(
                    &ServerMsg::ClipboardData {
                        id: 1,
                        offset: 0,
                        data_len: 1024,
                        done: true,
                    },
                    &[&[0u8; 1024]],
                )
                .await
                .unwrap();
            let truncated = &framed_buf[..framed_buf.len() - 1020];
            s2c_w.write_all(truncated).await.unwrap();
            s2c_w.flush().await.unwrap();

            // Key release sent while clipboard payload is stalled must arrive.
            let mut saw_release = false;
            while let Ok(msg) = r.read_msg::<ClientMsg>().await {
                if matches!(
                    msg,
                    ClientMsg::Key {
                        keycode: 29,
                        pressed: false
                    }
                ) {
                    saw_release = true;
                    break;
                }
            }
            // Keep stream open until the client gives up on `SILENCE`.
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(s2c_w);
            saw_release
        });

        out_tx
            .send(ClientMsg::Key {
                keycode: 29,
                pressed: false,
            })
            .unwrap();

        let res = session_io(
            Side::Right,
            s2c_r,
            c2s_w,
            &mut km_rx,
            &up_tx,
            &mut out_rx,
            &shared,
            Duration::from_millis(20),
            Duration::from_millis(60),
        )
        .await;
        assert!(res.is_err(), "expected silence timeout, got {res:?}");
        assert!(
            res.unwrap_err().to_string().contains("stopped answering"),
            "expected silence timeout message"
        );
        assert!(
            server.await.unwrap(),
            "key release must reach peer during clipboard stall"
        );
    }

    #[tokio::test]
    async fn a_slow_clipboard_chunk_keeps_the_link_up() {
        use tokio::io::AsyncWriteExt;

        // The chunk takes twice the limit, with no gap near it.
        const LIMIT: Duration = Duration::from_millis(1000);
        const STEP: Duration = Duration::from_millis(50);
        const STEPS: usize = 40;

        let (c2s_w, _c2s_r) = tokio::io::duplex(64 * 1024);
        let (mut s2c_w, s2c_r) = tokio::io::duplex(4096);
        let (_km_tx, mut km_rx) = watch::channel(String::from("xkb"));
        let (up_tx, _up_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::default();
        let server = tokio::spawn(async move {
            Framed::new(&mut s2c_w)
                .write_msg(&ServerMsg::HelloAck {
                    version: PROTOCOL_VERSION,
                    session: gliff_proto::SessionInfo {
                        headless: false,
                        output: "eDP-1".into(),
                    },
                    outputs: vec![gliff_proto::OutputInfo {
                        name: "eDP-1".into(),
                        width: 1920,
                        height: 1080,
                        scale_milli: 1000,
                    }],
                    features: Vec::new(),
                })
                .await
                .unwrap();
            let payload = vec![0u8; 1024];
            let mut frame = Vec::new();
            Framed::new(&mut frame)
                .write_msg_with_payloads(
                    &ServerMsg::ClipboardData {
                        id: 1,
                        offset: 0,
                        data_len: payload.len() as u32,
                        done: true,
                    },
                    &[&payload],
                )
                .await
                .unwrap();
            for piece in frame.chunks(frame.len().div_ceil(STEPS)) {
                tokio::time::sleep(STEP).await;
                if s2c_w.write_all(piece).await.is_err() {
                    return false;
                }
            }
            Framed::new(&mut s2c_w)
                .write_msg(&ServerMsg::Error {
                    code: gliff_proto::ERROR_ENDED_BY_HOST,
                    message: "chunk done".into(),
                    version: None,
                })
                .await
                .unwrap();
            true
        });

        let ended = session_io(
            Side::Right,
            s2c_r,
            c2s_w,
            &mut km_rx,
            &up_tx,
            &mut out_rx,
            &shared,
            STEP,
            LIMIT,
        )
        .await
        .unwrap();
        assert_eq!(ended, SessionEnd::EndedByHost("chunk done".into()));
        assert!(server.await.unwrap());
    }

    #[test]
    fn holds_filters_stale_non_modifier_and_lock_keys() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let state = |layout: &str, options: Option<String>| {
            let keymap = xkb::Keymap::new_from_names(
                &ctx,
                "",
                "",
                layout,
                "",
                options,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .unwrap();
            let state = xkb::State::new(&keymap);
            (keymap, state)
        };
        let (km, us) = state("us", None);
        let shift = 1u32 << km.mod_get_index(xkb::MOD_NAME_SHIFT);
        let lock = 1u32 << km.mod_get_index(xkb::MOD_NAME_CAPS);
        let mod4 = 1u32 << km.mod_get_index(xkb::MOD_NAME_LOGO);
        const LEFT_SHIFT: u32 = 42;
        const RIGHT_META: u32 = 126;
        const LEFT_META: u32 = 125;
        const KEY_A: u32 = 30;
        const CAPS: u32 = 58;

        assert!(holds(&us, LEFT_SHIFT, shift));
        assert!(!holds(&us, RIGHT_META, shift), "stale RightMeta rejected");
        assert!(!holds(&us, RIGHT_META, 0));
        assert!(holds(&us, RIGHT_META, mod4));
        assert!(!holds(&us, KEY_A, shift), "plain letter rejected");
        assert!(!holds(&us, CAPS, lock), "lock key rejected");
        assert!(!holds(&us, 9999, !0));

        // Remaps (ctrl:nocaps, German AltGr/Mod5) derive from the keymap.
        let (km_nc, nc) = state("us", Some("ctrl:nocaps".into()));
        let ctrl = 1u32 << km_nc.mod_get_index(xkb::MOD_NAME_CTRL);
        assert!(holds(&nc, CAPS, ctrl));

        let (km_de, de) = state("de", None);
        let mod5 = 1u32 << km_de.mod_get_index("Mod5");
        let mod1 = 1u32 << km_de.mod_get_index(xkb::MOD_NAME_ALT);
        const RIGHT_ALT: u32 = 100;
        assert!(holds(&de, RIGHT_ALT, mod5));
        assert!(!holds(&de, RIGHT_ALT, mod1));

        // Active::sync_held reconciles listed keys and later Modifiers updates.
        let mut a = Active {
            side: Side::Right,
            x: 0.0,
            y: 0.0,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            locks: None,
            listed: Some(vec![LEFT_SHIFT, RIGHT_META, KEY_A]),
            adopted: BTreeSet::new(),
        };
        assert_eq!(a.sync_held(Some(&us), shift), (vec![], vec![LEFT_SHIFT]));
        assert_eq!(a.sync_held(Some(&us), 0), (vec![LEFT_SHIFT], vec![]));

        // Stale RightMeta alongside real LeftMeta is lifted once Mod4 clears.
        a.listed = Some(vec![LEFT_META, RIGHT_META]);
        assert_eq!(
            a.sync_held(Some(&us), mod4),
            (vec![], vec![LEFT_META, RIGHT_META])
        );
        a.adopted.remove(&LEFT_META);
        a.keys.remove(&LEFT_META);
        assert_eq!(a.sync_held(Some(&us), 0), (vec![RIGHT_META], vec![]));

        // Real presses are never lifted by sync_held, and missing keymap fails closed.
        a.keys.insert(KEY_A);
        a.listed = Some(vec![LEFT_SHIFT]);
        assert_eq!(a.sync_held(None, shift), (vec![], vec![]));
        assert!(a.keys.contains(&KEY_A));
    }

    #[test]
    fn up_report_and_outcome_keep_ended_by_host_separate_from_login_refused() {
        assert_eq!(outcome(Ok(SessionEnd::Stopped)), None);
        assert_eq!(
            outcome(Ok(SessionEnd::EndedByHost("done".into()))),
            Some((Some("done".into()), Some(GaveUp::EndedByHost)))
        );
        assert_eq!(outcome(Ok(SessionEnd::Closed)), Some((None, None)));
        assert!(matches!(
            outcome(Err(anyhow::anyhow!("boom"))),
            Some((Some(_), None))
        ));

        assert_eq!(
            Up {
                side: Side::Left,
                extent: None,
                error: Some("stopped by host".into()),
                gave_up: Some(GaveUp::EndedByHost),
            }
            .report("mac".into()),
            Report::EndedByHost {
                host: "mac".into(),
                message: "stopped by host".into(),
            }
        );
        assert_eq!(
            Up {
                side: Side::Left,
                extent: None,
                error: Some("bad pass".into()),
                gave_up: Some(GaveUp::LoginRefused),
            }
            .report("rdp://pc".into()),
            Report::LoginRefused {
                host: "rdp://pc".into(),
                error: "bad pass".into(),
            }
        );
    }

    #[test]
    fn remote_copy_withdraws_old_local_offer_from_other_bridges() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let shared = Shared::default();
            let (left_tx, mut left_rx) = outbound_channel();
            let (right_tx, mut right_rx) = outbound_channel();
            shared.connected(
                Side::Left,
                Rc::new(Bridge::new(
                    Transfers::new(left_tx, clipboard::Side::Client),
                    Jobs::new(|_, _| {}),
                    None,
                )),
            );
            shared.connected(
                Side::Right,
                Rc::new(Bridge::new(
                    Transfers::new(right_tx, clipboard::Side::Client),
                    Jobs::new(|_, _| {}),
                    None,
                )),
            );

            shared.on_compositor(ClipboardEvent::Selection {
                mime_types: vec!["text/plain".into()],
            });
            let (l_msg, _) = tokio::time::timeout(Duration::from_secs(1), left_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let (r_msg, _) = tokio::time::timeout(Duration::from_secs(1), right_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(l_msg, ClipboardMsg::Offer { ref mime_types, .. } if !mime_types.is_empty()));
            assert!(matches!(r_msg, ClipboardMsg::Offer { ref mime_types, .. } if !mime_types.is_empty()));

            // Left copies remotely: Right's old local offer is withdrawn; Left is untouched.
            shared.on_peer(Side::Left, offer(&["text/plain"]), Bytes::new());
            let (r_withdraw, _) = tokio::time::timeout(Duration::from_secs(1), right_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(r_withdraw, ClipboardMsg::Offer { ref mime_types, ref files, .. } if mime_types.is_empty() && files.is_empty()),
                "expected empty withdrawal on Right, got {r_withdraw:?}"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(50), left_rx.recv())
                    .await
                    .is_err(),
                "Left must not receive a withdrawal for its own copy"
            );

            // Right then copies remotely: Left was not holding a local offer, so Left gets nothing.
            shared.on_peer(Side::Right, offer(&["text/plain"]), Bytes::new());
            assert!(
                tokio::time::timeout(Duration::from_millis(50), left_rx.recv())
                    .await
                    .is_err(),
                "Left must not be withdrawn when selection was already remote"
            );
        });
    }
}
