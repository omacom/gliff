//! Privacy mode: every output but the session's own private screen is
//! covered by a black layer-shell surface above everything, which also
//! takes the pointer there. A screen plugged in while privacy mode is on is
//! covered as it appears. The surfaces belong to a Wayland connection of
//! their own, served by a thread, so they go away with it: on drop, and if
//! the server dies. The remote's own keyboards and pointers are off for as
//! long, so whoever sits there cannot type into or click the session.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags};
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_output, wl_output::WlOutput, wl_registry,
    wl_registry::WlRegistry, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

/// The covers, kept up by their thread until drop.
pub struct Privacy {
    stop: Option<calloop::channel::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    input: Option<InputBlock>,
    failures: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl Drop for Privacy {
    fn drop(&mut self) {
        drop(self.input.take());
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Screen {
    global: u32,
    output: WlOutput,
    name: String,
    cover: Option<Cover>,
}

struct Cover {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    buffer: Option<WlBuffer>,
}

impl Cover {
    fn destroy(self) {
        self.layer.destroy();
        self.surface.destroy();
        if let Some(buffer) = self.buffer {
            buffer.destroy();
        }
    }
}

struct State {
    conn: Connection,
    keep: String,
    compositor: WlCompositor,
    shm: WlShm,
    layer_shell: ZwlrLayerShellV1,
    screens: Vec<Screen>,
    stopped: bool,
    failures: tokio::sync::mpsc::UnboundedSender<String>,
}

impl Privacy {
    /// Cover every output except `keep`, now and as outputs appear.
    pub fn start(target: &hypr_wl::Target, keep: &str) -> Result<Self> {
        let input = InputBlock::start(target.instance()?).context("turn the local input off")?;
        let (conn, globals, mut queue) = hypr_wl::init::<State>(target)?;
        let qh = queue.handle();
        let (failures, failed) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            conn: conn.clone(),
            keep: keep.to_string(),
            compositor: globals.bind(&qh, 4..=6, ()).context("no wl_compositor")?,
            shm: globals.bind(&qh, 1..=1, ()).context("no wl_shm")?,
            layer_shell: globals
                .bind(&qh, 1..=4, ())
                .context("the compositor has no layer shell")?,
            screens: Vec::new(),
            stopped: false,
            failures,
        };
        let outputs: Vec<(u32, u32)> = globals.contents().with_list(|list| {
            list.iter()
                .filter(|g| g.interface == WlOutput::interface().name)
                .map(|g| (g.name, g.version))
                .collect()
        });
        for (global, version) in outputs {
            state.add_screen(globals.registry(), global, version, &qh);
        }
        for _ in 0..3 {
            queue.roundtrip(&mut state)?;
        }
        if let Some(bare) = state.uncovered() {
            anyhow::bail!("cannot cover {bare}");
        }
        let covered = state.screens.iter().filter(|s| s.cover.is_some()).count();
        tracing::info!(covered, "privacy mode on");
        let (stop, commands) = calloop::channel::channel();
        let thread = std::thread::Builder::new()
            .name("gliff-privacy".into())
            .spawn(move || {
                if let Err(e) = hypr_wl::run_loop(conn, queue, commands, &mut state) {
                    let _ = state
                        .failures
                        .send(format!("the covers lost the compositor: {e}"));
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
            input: Some(input),
            failures: failed,
        })
    }

    /// Wait until a screen can no longer be covered.
    pub async fn failure(&mut self) -> String {
        self.failures
            .recv()
            .await
            .unwrap_or_else(|| "the covers stopped".into())
    }
}

/// The physical input devices, turned off until drop, including any plugged
/// in meanwhile. One session per desktop holds them, through a lock on the
/// record of what is off. A guard process, detached from the server, shares
/// that lock and turns the recorded devices back on if the server dies
/// first, so no other session takes them over before that. A device that
/// will not come back on when privacy mode ends is left to the guard,
/// which keeps trying.
struct InputBlock {
    instance: hypr_ipc::Instance,
    off: Arc<Mutex<Off>>,
    stop: Option<UnixStream>,
    watcher: Option<std::thread::JoinHandle<()>>,
    guard: Option<std::process::Child>,
    path: std::path::PathBuf,
}

struct Off {
    /// Opened for appending, so a write cut short loses no earlier device.
    record: std::fs::File,
    /// Every device in the record: the ones to turn back on.
    recorded: Vec<String>,
    /// The devices actually off; the others are tried again.
    off: Vec<String>,
}

impl Off {
    /// Recorded before it goes off, so the guard never misses a device.
    fn turn_off(&mut self, instance: &hypr_ipc::Instance, device: &str) -> Result<()> {
        if !self.recorded.iter().any(|d| d == device) {
            self.record.write_all(format!("{device}\n").as_bytes())?;
            self.recorded.push(device.to_string());
        }
        instance
            .set_device_enabled(device, false)
            .with_context(|| format!("turn {device} off"))?;
        self.off.push(device.to_string());
        Ok(())
    }
}

impl InputBlock {
    fn start(instance: hypr_ipc::Instance) -> Result<Self> {
        let dir = hypr_ipc::runtime_dir()?.join("gliff");
        std::fs::create_dir_all(&dir).context("create the privacy record's directory")?;
        let path = dir.join(format!("{}-privacy", instance.signature));
        let record = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .append(true)
            .open(&path)
            .context("open the privacy record")?;
        if rustix::fs::flock(
            &record,
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        )
        .is_err()
        {
            anyhow::bail!("another session on this desktop is in privacy mode");
        }
        record.set_len(0)?;
        let _ = std::fs::remove_file(restore_request(&path));
        // The guard's stdin shares the record's lock until the guard ends.
        let guard = std::process::Command::new(std::env::current_exe()?)
            .arg("--instance")
            .arg(&instance.signature)
            .arg("--restore-input-after")
            .arg(std::process::id().to_string())
            .arg("--record")
            .arg(&path)
            .stdin(record.try_clone()?)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .context("start the input guard")?;
        let mut block = Self {
            instance,
            off: Arc::new(Mutex::new(Off {
                record,
                recorded: Vec::new(),
                off: Vec::new(),
            })),
            stop: None,
            watcher: None,
            guard: Some(guard),
            path,
        };
        let reloads = block
            .instance
            .reloads()
            .context("listen for config reloads")?;
        block.turn_off_new()?;
        tracing::info!(devices = ?block.off.lock().unwrap().off, "local input off");
        let (stop, stopped) = UnixStream::pair()?;
        let instance = block.instance.clone();
        let off = block.off.clone();
        block.stop = Some(stop);
        block.watcher = Some(
            std::thread::Builder::new()
                .name("gliff-privacy-input".into())
                .spawn(move || keep_off(&instance, &off, &stopped, reloads))?,
        );
        Ok(block)
    }

    fn turn_off_new(&self) -> Result<()> {
        turn_off_new(&self.instance, &self.off)
    }
}

/// Turn off new devices every second, and every device again as soon as a
/// config reload turned them back on, until `stopped` closes.
fn keep_off(
    instance: &hypr_ipc::Instance,
    off: &Mutex<Off>,
    stopped: &UnixStream,
    reloads: hypr_ipc::Reloads,
) {
    let mut reloads = Some(reloads);
    loop {
        let mut reloaded = false;
        if reloads.is_none() {
            reloads = instance.reloads().ok();
            // One may have gone unseen without the connection.
            reloaded = reloads.is_some();
        }
        let deadline = Instant::now() + DEVICE_CHECK;
        while !reloaded {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut fds = vec![PollFd::new(stopped, PollFlags::IN)];
            fds.extend(reloads.as_ref().map(|r| PollFd::new(r, PollFlags::IN)));
            let timeout = rustix::event::Timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: left.subsec_nanos() as _,
            };
            if let Err(e) = rustix::event::poll(&mut fds, Some(&timeout)) {
                if e != rustix::io::Errno::INTR {
                    tracing::warn!(error = %e, "cannot wait for config reloads");
                    std::thread::sleep(left);
                }
                continue;
            }
            if !fds[0].revents().is_empty() {
                return;
            }
            match reloads.as_mut().map(|r| r.take()) {
                Some(Ok(seen)) => reloaded = seen,
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "lost the compositor's events");
                    reloads = None;
                }
                None => {}
            }
        }
        if reloaded {
            off.lock().unwrap().off.clear();
        }
        if let Err(e) = turn_off_new(instance, off) {
            tracing::warn!(error = %format!("{e:#}"), "cannot turn an input off");
        }
    }
}

/// Turn off every physical device not off yet, and report the first that
/// would not go off.
fn turn_off_new(instance: &hypr_ipc::Instance, off: &Mutex<Off>) -> Result<()> {
    let devices = instance.input_devices()?;
    let mut off = off.lock().unwrap();
    let mut failed = Ok(());
    for device in devices.iter().filter(|d| is_physical(d)) {
        if !off.off.contains(device) {
            tracing::info!(device, "local input off");
            if let Err(e) = off.turn_off(instance, device) {
                failed = failed.and(Err(e));
            }
        }
    }
    failed
}

impl Drop for InputBlock {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let mut left = self.off.lock().unwrap().recorded.clone();
        for _ in 0..DROP_RESTORE_TRIES {
            left = enable(&self.instance, &left);
            if left.is_empty() {
                break;
            }
            std::thread::sleep(RESTORE_RETRY);
        }
        let Some(mut guard) = self.guard.take() else {
            return;
        };
        if left.is_empty() {
            let _ = guard.kill();
            let _ = guard.wait();
            return;
        }
        tracing::warn!(devices = ?left, "local input still off; the guard keeps trying");
        if let Err(e) = std::fs::File::create(restore_request(&self.path)) {
            tracing::warn!(error = %e, "cannot hand the local input to the guard");
        }
        let _ = std::thread::Builder::new()
            .name("gliff-privacy-guard".into())
            .spawn(move || guard.wait());
    }
}

/// How often new devices are looked for.
const DEVICE_CHECK: Duration = Duration::from_secs(1);

/// How often a device that would not come back on is tried again.
const RESTORE_RETRY: Duration = Duration::from_secs(1);

/// How long the guard keeps trying.
const RESTORE_GIVE_UP: Duration = Duration::from_secs(600);

/// Tries on privacy mode's end before the guard takes over.
const DROP_RESTORE_TRIES: usize = 3;

/// A file whose existence asks the guard to restore the input now.
fn restore_request(record: &std::path::Path) -> std::path::PathBuf {
    record.with_extension("restore")
}

/// Gliff's own and other programs' virtual devices carry the session's
/// input, or an input method's, and stay on.
fn is_physical(name: &str) -> bool {
    !name.starts_with("hl-virtual-")
        && !name.starts_with("virtual-")
        && !name.starts_with("unknown-device")
}

/// Turn `devices` back on; returns the ones still off that the compositor
/// still has.
fn enable(instance: &hypr_ipc::Instance, devices: &[String]) -> Vec<String> {
    let mut left: Vec<String> = devices
        .iter()
        .filter(|device| match instance.set_device_enabled(device, true) {
            Ok(()) => false,
            Err(e) => {
                tracing::warn!(device, error = %e, "cannot turn the local input back on");
                true
            }
        })
        .cloned()
        .collect();
    if !left.is_empty() {
        if let Ok(present) = instance.input_devices() {
            left.retain(|device| present.contains(device));
        }
    }
    left
}

/// The guard's whole life: wait for the server `pid` to end, or to ask for
/// it, then turn the devices in `record` back on, trying again until they
/// are all on, the compositor no longer answers, or ten minutes passed.
pub fn restore_input_after(
    pid: u32,
    instance: Option<&str>,
    record: &std::path::Path,
) -> Result<()> {
    let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
    let request = restore_request(record);
    while proc.exists() && !request.exists() {
        std::thread::sleep(Duration::from_millis(500));
    }
    let mut devices = String::new();
    std::fs::File::open(record)
        .context("open the privacy record")?
        .read_to_string(&mut devices)?;
    let devices: Vec<String> = devices.lines().map(str::to_string).collect();
    let instance = hypr_ipc::Instance::discover(instance)?;
    let since = std::time::Instant::now();
    let mut left = devices;
    loop {
        left = enable(&instance, &left);
        if left.is_empty() {
            break;
        }
        if std::os::unix::net::UnixStream::connect(instance.socket_path()).is_err() {
            tracing::warn!(devices = ?left, "the compositor is gone; local input left off");
            break;
        }
        if since.elapsed() >= RESTORE_GIVE_UP {
            tracing::warn!(devices = ?left, "giving up on turning the local input back on");
            break;
        }
        std::thread::sleep(RESTORE_RETRY);
    }
    let _ = std::fs::remove_file(&request);
    Ok(())
}

impl State {
    fn add_screen(
        &mut self,
        registry: &WlRegistry,
        global: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        let output: WlOutput = registry.bind(global, version.min(4), qh, ());
        self.screens.push(Screen {
            global,
            output,
            name: String::new(),
            cover: None,
        });
    }

    /// A screen to cover that shows no black buffer yet.
    fn uncovered(&self) -> Option<&str> {
        self.screens
            .iter()
            .filter(|s| !s.name.is_empty() && s.name != self.keep)
            .find(|s| s.cover.as_ref().is_none_or(|c| c.buffer.is_none()))
            .map(|s| s.name.as_str())
    }

    fn remove_screen(&mut self, global: u32) {
        if let Some(at) = self.screens.iter().position(|s| s.global == global) {
            let screen = self.screens.remove(at);
            if let Some(cover) = screen.cover {
                cover.destroy();
            }
            screen.output.release();
        }
    }

    fn cover(&mut self, global: u32, qh: &QueueHandle<Self>) {
        let Some(screen) = self.screens.iter_mut().find(|s| s.global == global) else {
            return;
        };
        if screen.cover.is_some() || screen.name.is_empty() || screen.name == self.keep {
            return;
        }
        let surface = self.compositor.create_surface(qh, ());
        let layer = self.layer_shell.get_layer_surface(
            &surface,
            Some(&screen.output),
            Layer::Overlay,
            "gliff-privacy".into(),
            qh,
            global,
        );
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();
        tracing::debug!(output = %screen.name, "covering output");
        screen.cover = Some(Cover {
            surface,
            layer,
            buffer: None,
        });
    }

    fn configure(
        &mut self,
        global: u32,
        serial: u32,
        width: u32,
        height: u32,
        qh: &QueueHandle<Self>,
    ) {
        let Some(cover) = self
            .screens
            .iter_mut()
            .find(|s| s.global == global)
            .and_then(|s| s.cover.as_mut())
        else {
            return;
        };
        cover.layer.ack_configure(serial);
        let (width, height) = (width.max(1), height.max(1));
        let black = match black_buffer(&self.shm, qh, width, height) {
            Ok(black) => black,
            Err(e) => {
                let name = self
                    .screens
                    .iter()
                    .find(|s| s.global == global)
                    .map_or_else(String::new, |s| s.name.clone());
                let _ = self.failures.send(format!("cannot cover {name}: {e}"));
                return;
            }
        };
        cover.surface.attach(Some(&black), 0, 0);
        cover
            .surface
            .damage_buffer(0, 0, width as i32, height as i32);
        cover.surface.commit();
        if let Some(old) = cover.buffer.replace(black) {
            old.destroy();
        }
    }
}

impl hypr_wl::LoopState for State {
    type Cmd = ();

    fn on_cmd(&mut self, _: ()) {}

    fn stop(&mut self) {
        for screen in &mut self.screens {
            if let Some(cover) = screen.cover.take() {
                cover.destroy();
            }
        }
        let _ = self.conn.flush();
        self.stopped = true;
    }

    fn stop_requested(&self) -> bool {
        self.stopped
    }
}

/// A buffer of `width` x `height` black pixels: a zero-filled XRGB file.
fn black_buffer(shm: &WlShm, qh: &QueueHandle<State>, width: u32, height: u32) -> Result<WlBuffer> {
    let stride = width * 4;
    let size = stride as u64 * height as u64;
    let fd = rustix::fs::memfd_create("gliff-privacy", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, size)?;
    let pool = shm.create_pool(std::os::fd::AsFd::as_fd(&fd), size as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Xrgb8888,
        qh,
        (),
    );
    pool.destroy();
    Ok(buffer)
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                state.add_screen(registry, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name } => state.remove_screen(name),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(screen) = state.screens.iter_mut().find(|s| &s.output == output) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => screen.name = name,
            wl_output::Event::Done => {
                let global = screen.global;
                state.cover(global, qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        global: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => state.configure(*global, serial, width, height, qh),
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(cover) = state
                    .screens
                    .iter_mut()
                    .find(|s| s.global == *global)
                    .and_then(|s| s.cover.take())
                {
                    cover.destroy();
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_physical_devices_are_turned_off() {
        for name in [
            "at-translated-set-2-keyboard",
            "pixa3854:00-093a:0274-touchpad",
            "wl_keyboard",
        ] {
            assert!(is_physical(name), "{name}");
        }
        for name in [
            "hl-virtual-keyboard-gliff-server",
            "hl-virtual-keyboard-fcitx5",
            "virtual-keyboard",
            "unknown-device",
            "unknown-device-1",
        ] {
            assert!(!is_physical(name), "{name}");
        }
    }

    #[test]
    fn a_device_that_will_not_come_back_on_is_tried_again() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("gliff-privacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let instance = hypr_ipc::Instance {
            signature: "sig".into(),
            dir: dir.clone(),
        };
        let listener = UnixListener::bind(instance.socket_path()).unwrap();
        let server = std::thread::spawn(move || {
            let mut refusals = 1;
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0u8; 512];
                let n = conn.read(&mut buf).unwrap();
                let cmd = String::from_utf8_lossy(&buf[..n]).into_owned();
                let reply = if cmd == "j/devices" {
                    r#"{"keyboards": [{"name": "kbd"}]}"#.to_string()
                } else if cmd == "keyword device[kbd]:enabled 1" && refusals > 0 {
                    refusals -= 1;
                    "busy".to_string()
                } else if cmd == "keyword device[kbd]:enabled 1" {
                    "ok".to_string()
                } else if cmd == "stop" {
                    return;
                } else {
                    "no such device".to_string()
                };
                conn.write_all(reply.as_bytes()).unwrap();
            }
        });
        let devices = vec!["kbd".to_string(), "unplugged".to_string()];
        assert_eq!(enable(&instance, &devices), vec!["kbd".to_string()]);
        assert!(enable(&instance, &["kbd".to_string()]).is_empty());
        let _ = instance.request("stop");
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_config_reload_turns_the_devices_off_again() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("gliff-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let instance = hypr_ipc::Instance {
            signature: "sig".into(),
            dir: dir.clone(),
        };
        let requests = UnixListener::bind(instance.socket_path()).unwrap();
        let events = UnixListener::bind(dir.join(".socket2.sock")).unwrap();
        let (turned_off, seen) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            for conn in requests.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0u8; 512];
                let n = conn.read(&mut buf).unwrap();
                let reply = match &buf[..n] {
                    b"j/devices" => r#"{"keyboards": [{"name": "kbd"}]}"#,
                    b"keyword device[kbd]:enabled 0" => {
                        turned_off.send(()).unwrap();
                        "ok"
                    }
                    b"stop" => return,
                    other => panic!("{}", String::from_utf8_lossy(other)),
                };
                conn.write_all(reply.as_bytes()).unwrap();
            }
        });
        let off = Mutex::new(Off {
            record: std::fs::File::create(dir.join("record")).unwrap(),
            recorded: Vec::new(),
            off: Vec::new(),
        });
        let reloads = instance.reloads().unwrap();
        let (mut compositor, _) = events.accept().unwrap();
        turn_off_new(&instance, &off).unwrap();
        seen.try_recv().unwrap();
        let (stop, stopped) = UnixStream::pair().unwrap();
        let wait = Duration::from_secs(10);
        std::thread::scope(|scope| {
            scope.spawn(|| keep_off(&instance, &off, &stopped, reloads));
            compositor.write_all(b"configreloaded>>\n").unwrap();
            let again = seen.recv_timeout(wait);
            drop(compositor);
            let reconnected = seen.recv_timeout(wait);
            drop(stop);
            again.expect("off again after a reload");
            reconnected.expect("off again after a new connection");
        });
        assert_eq!(off.lock().unwrap().recorded, ["kbd"]);
        let _ = instance.request("stop");
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
