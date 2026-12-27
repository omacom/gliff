//! Use another machine's screen as one more screen of this one.
//!
//! A local `gliff-server --headless` adds an output to this desktop, and the
//! other machine shows it with `gliff --stdio`, started over ssh with the
//! server's stdout as its stdin and the other way around. Only this machine
//! needs ssh access to the other one; nothing connects back.
//!
//! A gliff without `--stdio` (0.4.1 and older) still shows it: it connects
//! to a host as usual, through an `ssh` on its PATH that is really a relay
//! to this stream. Hyprland makes its window fullscreen, and the screen
//! follows the window's size.
//!
//! Before spawning `gliff-server` and `ssh`, `Display::start` probes
//! `ssh -G` asynchronously so a slow `Match exec` in the user's SSH config
//! cannot freeze the GTK thread. The session children themselves are still
//! spawned on the GTK main thread so Linux's per-thread `PR_SET_PDEATHSIG`
//! stays tied to the UI thread's lifetime.
//!
//! Stopping kills only ssh (or the in-flight probe's process group). The
//! other window then sees its stream end and closes, and the server sees
//! stdin end and removes its output, so no signal can skip that cleanup,
//! not even this process exiting or crashing (`ssh` dies with this process
//! via `PR_SET_PDEATHSIG`).

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gtk4::glib;

/// How the other machine is reached and what runs there.
pub struct Target {
    pub host: String,
    /// The other machine's gliff.
    pub remote_bin: String,
}

type ProbeFinish = Box<dyn FnOnce(Option<Vec<u8>>)>;

/// Coordinates the `ssh -G` probe's exit (`child_watch`) with its stdout
/// reader thread so the session launches once both finish (or cancels
/// immediately on `Stop`).
struct ProbeWait {
    exited: bool,
    stdout: Option<Vec<u8>>,
    finish: Option<ProbeFinish>,
}

struct SpawnedSession {
    ssh: Child,
    server: Child,
}

enum State {
    /// Probing `ssh -G` asynchronously before spawning `gliff-server` and
    /// `ssh`. `probe_pgid` is the probe's own process group so stopping kills
    /// any slow `Match exec` subprocess too.
    Probing {
        probe: Child,
        probe_pgid: Option<rustix::process::Pid>,
        /// Set synchronously by the child-watch callback the moment glib
        /// reaps `probe`, so `stop()` never signals a reaped pid/pgid.
        probe_reaped: Arc<AtomicBool>,
        /// Set once the probe exit handler has run on the main context.
        probe_handled: bool,
        stopped: bool,
        wait: Rc<RefCell<ProbeWait>>,
        main_ctx: glib::MainContext,
    },
    /// Probe binary could not spawn (e.g. `ssh` missing); launch is queued
    /// on the main context so `ended` never fires synchronously inside
    /// `Display::start`.
    PendingLaunch { stopped: bool },
    /// Local `gliff-server` and remote `ssh` session are live.
    Running {
        ssh: Child,
        server: Option<Child>,
        /// Set synchronously by the child-watch callback the moment glib
        /// reaps `ssh`, so its pid may already belong to another process and
        /// must not be signalled.
        ssh_reaped: Arc<AtomicBool>,
    },
}

/// A starting or running screen on another machine. Dropping it stops the
/// screen.
pub struct Display {
    state: State,
}

impl Display {
    /// Start the local server and the window on `target`. `ended` runs once,
    /// on the main loop (unless the returned `Display` is dropped before the
    /// session starts), with why the screen stopped: `None` when the other
    /// window was closed or [`stop`](Self::stop) was called.
    pub fn start(
        target: &Target,
        side: &str,
        align: &str,
        ended: impl FnOnce(Option<String>) + 'static,
    ) -> Rc<RefCell<Option<Display>>> {
        let probe_cmd = gliff_transport::host_key_probe_command(&target.host, &[]);
        let target = Target {
            host: target.host.clone(),
            remote_bin: target.remote_bin.clone(),
        };
        let host = target.host.clone();
        let side = side.to_owned();
        let align = align.to_owned();
        Self::start_with(
            probe_cmd,
            move |accept_new| spawn_session(&target, &side, &align, accept_new),
            host,
            ended,
        )
    }

    fn start_with(
        mut probe_cmd: Command,
        spawn_fn: impl FnOnce(bool) -> Result<SpawnedSession, String> + 'static,
        host: String,
        ended: impl FnOnce(Option<String>) + 'static,
    ) -> Rc<RefCell<Option<Display>>> {
        let main_ctx = glib::MainContext::ref_thread_default();
        probe_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        isolate_and_kill_with_parent(&mut probe_cmd);

        let display: Rc<RefCell<Option<Display>>> = Rc::new(RefCell::new(None));
        let watched = Rc::downgrade(&display);
        let main_ctx_finish = main_ctx.clone();
        let finish = move |stdout_opt: Option<Vec<u8>>| {
            let Some(display) = watched.upgrade() else {
                return;
            };
            let stopped = match display.borrow().as_ref().map(|d| &d.state) {
                Some(State::Probing { stopped, .. } | State::PendingLaunch { stopped }) => *stopped,
                _ => return,
            };
            if stopped {
                display.borrow_mut().take();
                ended(None);
                return;
            }
            let accept_new = stdout_opt
                .as_deref()
                .is_some_and(gliff_transport::host_key_checking_is_default_output);
            let mut session = match spawn_fn(accept_new) {
                Ok(session) => session,
                Err(reason) => {
                    display.borrow_mut().take();
                    ended(Some(reason));
                    return;
                }
            };
            // The last lines ssh and the other gliff wrote, to explain a failure.
            let said = Arc::new(Mutex::new(Vec::<String>::new()));
            let (stderr_done_tx, stderr_done_rx) = mpsc::channel::<()>();
            if let Some(stderr) = session.ssh.stderr.take() {
                let said = said.clone();
                std::thread::spawn(move || {
                    read_stderr_lines(stderr, &said);
                    let _ = stderr_done_tx.send(());
                });
            } else {
                let _ = stderr_done_tx.send(());
            }
            let pid = glib::Pid(session.ssh.id() as i32);
            let ssh_reaped = Arc::new(AtomicBool::new(false));
            if let Some(d) = display.borrow_mut().as_mut() {
                d.state = State::Running {
                    ssh: session.ssh,
                    server: Some(session.server),
                    ssh_reaped: ssh_reaped.clone(),
                };
            }
            let watched_ssh = Rc::downgrade(&display);
            attach_child_watch(&main_ctx_finish, pid, ssh_reaped, move |_, status| {
                // glib reaped ssh; let the server finish its own cleanup.
                if let Some(mut d) = watched_ssh.upgrade().and_then(|d| d.borrow_mut().take()) {
                    if let Some(server) = d.take_server() {
                        finish_server_child(server);
                    }
                }
                finish_after_stderr(host, status, said, stderr_done_rx, ended);
            });
        };

        let mut probe = match probe_cmd.spawn() {
            Ok(probe) => probe,
            Err(_) => {
                *display.borrow_mut() = Some(Display {
                    state: State::PendingLaunch { stopped: false },
                });
                main_ctx.spawn_local(async move {
                    finish(None);
                });
                return display;
            }
        };

        let probe_pid = glib::Pid(probe.id() as i32);
        let probe_pgid = rustix::process::Pid::from_raw(probe.id() as i32);
        let probe_reaped = Arc::new(AtomicBool::new(false));
        let mut probe_stdout = probe.stdout.take().expect("piped stdout");
        let wait = Rc::new(RefCell::new(ProbeWait {
            exited: false,
            stdout: None,
            finish: Some(Box::new(finish)),
        }));

        *display.borrow_mut() = Some(Display {
            state: State::Probing {
                probe,
                probe_pgid,
                probe_reaped: probe_reaped.clone(),
                probe_handled: false,
                stopped: false,
                wait: wait.clone(),
                main_ctx: main_ctx.clone(),
            },
        });

        let (stdout_tx, stdout_rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = probe_stdout.read_to_end(&mut buf);
            let _ = stdout_tx.send(buf);
        });

        let wait_io = wait.clone();
        main_ctx.spawn_local(async move {
            let bytes = stdout_rx.await.unwrap_or_default();
            let ready = {
                let mut w = wait_io.borrow_mut();
                w.stdout = Some(bytes);
                if w.exited {
                    w.finish.take().map(|f| (f, w.stdout.take()))
                } else {
                    None
                }
            };
            if let Some((f, bytes)) = ready {
                f(bytes);
            }
        });

        let watched_probe = Rc::downgrade(&display);
        let main_ctx_watch = main_ctx.clone();
        attach_child_watch(&main_ctx, probe_pid, probe_reaped, move |_, _| {
            let stopped = match watched_probe.upgrade() {
                Some(display) => {
                    let mut guard = display.borrow_mut();
                    match guard.as_mut().map(|d| &mut d.state) {
                        Some(State::Probing {
                            probe_handled,
                            stopped,
                            ..
                        }) => {
                            *probe_handled = true;
                            Some(*stopped)
                        }
                        _ => None,
                    }
                }
                None => None,
            };
            match stopped {
                None => {
                    wait.borrow_mut().finish.take();
                }
                Some(true) => {
                    let finish = wait.borrow_mut().finish.take();
                    if let Some(f) = finish {
                        f(None);
                    }
                }
                Some(false) => {
                    let ready = {
                        let mut w = wait.borrow_mut();
                        w.exited = true;
                        if w.stdout.is_some() {
                            w.finish.take().map(|f| (f, w.stdout.take()))
                        } else {
                            None
                        }
                    };
                    if let Some((f, bytes)) = ready {
                        f(bytes);
                    } else {
                        // Cap stdout wait in case a stray descendant of the
                        // probe kept stdout open after `ssh -G` exited.
                        let wait_timeout = wait.clone();
                        main_ctx_watch.spawn_local(async move {
                            glib::timeout_future(STDERR_DRAIN_WAIT).await;
                            let finish = wait_timeout.borrow_mut().finish.take();
                            if let Some(f) = finish {
                                f(None);
                            }
                        });
                    }
                }
            }
        });

        display
    }

    /// Stop the screen: the child watch (or probe cancellation) reports it as
    /// ended by the user without invoking `ended` synchronously.
    pub fn stop(&mut self) {
        match &mut self.state {
            State::Probing {
                probe,
                probe_pgid,
                probe_reaped,
                probe_handled,
                stopped,
                wait,
                main_ctx,
            } => {
                if !*stopped {
                    *stopped = true;
                    if !probe_reaped.load(Ordering::Acquire) {
                        if let Some(pgid) = *probe_pgid {
                            let _ = rustix::process::kill_process_group(
                                pgid,
                                rustix::process::Signal::KILL,
                            );
                        }
                        let _ = probe.kill();
                    }
                    if *probe_handled {
                        let wait = wait.clone();
                        main_ctx.spawn_local(async move {
                            let finish = wait.borrow_mut().finish.take();
                            if let Some(f) = finish {
                                f(None);
                            }
                        });
                    }
                }
            }
            State::PendingLaunch { stopped } => {
                *stopped = true;
            }
            State::Running {
                ssh, ssh_reaped, ..
            } => {
                if !ssh_reaped.load(Ordering::Acquire) {
                    let _ = ssh.kill();
                }
            }
        }
    }

    fn take_server(&mut self) -> Option<Child> {
        if let State::Running { server, .. } = &mut self.state {
            server.take()
        } else {
            None
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.stop();
        if let Some(server) = self.take_server() {
            finish_server_child(server);
        }
    }
}

/// Spawn `gliff-server` and `ssh` on the calling (GTK main) thread so
/// `PR_SET_PDEATHSIG` stays bound to the UI thread.
fn spawn_session(
    target: &Target,
    side: &str,
    align: &str,
    accept_new: bool,
) -> Result<SpawnedSession, String> {
    let mut server = Command::new(local_server())
        .args([
            "--stdio",
            "--headless",
            "--position",
            side,
            "--align",
            align,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "gliff-server is not installed on this computer".to_string()
            } else {
                format!("cannot start gliff-server: {e}")
            }
        })?;
    let to_server = server.stdin.take().expect("piped stdin");
    let from_server = server.stdout.take().expect("piped stdout");
    let mut ssh_cmd = ssh_command(target, accept_new);
    ssh_cmd
        .stdin(Stdio::from(from_server))
        .stdout(Stdio::from(to_server))
        .stderr(Stdio::piped());
    kill_with_parent(&mut ssh_cmd);
    let ssh = match ssh_cmd.spawn() {
        Ok(ssh) => ssh,
        Err(e) => {
            // Its stdin is already closed, so it ends and removes its output
            // by itself; reap it with the same bounded wait.
            finish_server_child(server);
            return Err(if e.kind() == std::io::ErrorKind::NotFound {
                "ssh is not installed on this computer".to_string()
            } else {
                format!("cannot start ssh: {e}")
            });
        }
    };
    Ok(SpawnedSession { ssh, server })
}

/// Attach a `child_watch` source to `main_ctx` (not always the global default
/// context, so tests with a private `MainContext` receive the callback too).
/// `reaped` is set synchronously when glib reaps `pid` so callers never signal
/// a reaped pid between child reap and the local continuation.
fn attach_child_watch<F>(
    main_ctx: &glib::MainContext,
    pid: glib::Pid,
    reaped: Arc<AtomicBool>,
    func: F,
) where
    F: FnOnce(glib::Pid, i32) + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut tx = Some(tx);
    let source = glib::source::child_watch_source_new(
        pid,
        None,
        glib::Priority::DEFAULT,
        move |pid, status| {
            reaped.store(true, Ordering::Release);
            if let Some(tx) = tx.take() {
                let _ = tx.send((pid, status));
            }
        },
    );
    source.attach(Some(main_ctx));
    main_ctx.spawn_local(async move {
        if let Ok((pid, status)) = rx.await {
            func(pid, status);
        }
    });
}

/// The server ends when its stdin does; give it time to remove its output,
/// then make sure it is gone.
fn finish_server_child(mut server: Child) {
    std::thread::spawn(move || {
        for _ in 0..50 {
            if !matches!(server.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = server.kill();
        let _ = server.wait();
    });
}

/// Read stderr lines lossily so invalid UTF-8 bytes from ssh or a remote
/// shell never stop capturing later diagnostic lines.
fn read_stderr_lines(stderr: impl Read, said: &Arc<Mutex<Vec<String>>>) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\r', '\n']);
                eprintln!("{line}");
                if !line.trim().is_empty() {
                    let mut said = said.lock().unwrap();
                    if said.len() == STDERR_LINES {
                        said.remove(0);
                    }
                    said.push(line.to_owned());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Runs on the other machine as `sh -c` with its gliff as `$1` and this
/// machine's name as `$2`. A gliff that knows `--stdio` takes the stream
/// itself. An older one gets `ssh` on its PATH replaced by a relay: `ssh -G`
/// config probes (gliff >= 0.4.2) exit immediately without touching the
/// stream, while the session call relays fds 3 and 4 and closes the window
/// when the stream ends, as `--stdio` does. Its window is made fullscreen
/// through Hyprland once it maps, with a Lua config or an older one. That gliff
/// keeps its own list of machines, so it gets a config directory that has
/// everything but it. It cannot leave a GPU whose decoding fails, as every
/// NVIDIA one does through VA-API, so where all GPUs are NVIDIA it decodes
/// on the CPU.
///
/// It must hold no `'` or `\`, which the remote login shell would not keep.
const REMOTE_SCRIPT: &str = r#"if "$1" --help 2>/dev/null | grep -q -- --stdio; then exec "$1" --stdio --fullscreen; fi
d=$(mktemp -d) || exit 1
cleanup() { rm -rf -- "$d"; }
trap cleanup EXIT
trap "exit 143" TERM
trap "exit 129" HUP
trap "exit 130" INT
cat >"$d/ssh" <<"END" || exit 1
#!/bin/sh
for a in "$@"; do case "$a" in --) break;; -G) exit 0;; esac; done
st() { read -r s </proc/$PPID/stat && set -- ${s##*) } && shift 19 && echo "$1"; } 2>/dev/null
t=$(st)
{ cat <&3; [ -n "$t" ] && [ "$(st)" = "$t" ] && kill "$PPID"; } 4>&- 2>/dev/null &
exec cat 3<&- >&4 2>/dev/null
END
chmod +x "$d/ssh" || exit 1
c=${XDG_CONFIG_HOME:-$HOME/.config}
mkdir "$d/config" || exit 1
for f in "$c"/* "$c"/.[!.]*; do [ -e "$f" ] && ln -s "$f" "$d/config/"; done
rm -f "$d/config/gliff"
# The newest Hyprland that answers and its Wayland display, as --stdio
# finds them.
r=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
if [ -z "$HYPRLAND_INSTANCE_SIGNATURE" ]; then
  for i in $(ls -t "$r/hypr" 2>/dev/null); do
    [ -S "$r/hypr/$i/.socket.sock" ] && HYPRLAND_INSTANCE_SIGNATURE=$i hyprctl version >/dev/null 2>&1 &&
      HYPRLAND_INSTANCE_SIGNATURE=$i && break
  done
fi
[ -n "$HYPRLAND_INSTANCE_SIGNATURE" ] || { echo "No Hyprland session is running there" >&2; exit 1; }
[ -n "$WAYLAND_DISPLAY" ] || [ ! -r "$r/hypr/$HYPRLAND_INSTANCE_SIGNATURE/hyprland.lock" ] ||
  WAYLAND_DISPLAY=$(sed -n 2p "$r/hypr/$HYPRLAND_INSTANCE_SIGNATURE/hyprland.lock" 2>/dev/null)
export XDG_RUNTIME_DIR="$r" HYPRLAND_INSTANCE_SIGNATURE WAYLAND_DISPLAY
v=
for n in /sys/class/drm/renderD*/device/driver; do
  [ -e "$n" ] || continue
  case $(readlink "$n" 2>/dev/null) in */nvidia) v=${v:-cpu} ;; *) v=gpu; break ;; esac
done
[ -n "$GLIFF_VIDEO" ] || [ "$v" != cpu ] || export GLIFF_VIDEO=cpu
exec 3<&0 4>&1
PATH="$d:$PATH" XDG_CONFIG_HOME="$d/config" "$1" --headless "$2" </dev/null >/dev/null &
g=$!
{
  found=
  for i in $(seq 50); do
    [ -d "$d" ] || exit 0
    hyprctl clients | grep -q "pid: $g$" && { found=1; break; }
    sleep 0.2
  done
  # A Lua config sets it; an older one only toggles the focused window.
  [ -n "$found" ] && [ -d "$d" ] && {
    hyprctl dispatch "hl.dsp.window.fullscreen({ window = [[pid:$g]], action = [[set]] })" | grep -qx ok ||
      { hyprctl dispatch focuswindow pid:$g | grep -qx ok &&
        hyprctl activewindow | grep -q "pid: $g$" && hyprctl activewindow | grep -q "fullscreen: 0$" &&
        hyprctl dispatch fullscreen 0; }
  }
} </dev/null >/dev/null 2>&1 3<&- 4>&- &
wait "$g"
"#;

/// This machine's name for the other window's title: a host name, which
/// the remote shell takes as one plain word.
fn this_machine() -> String {
    let name = glib::host_name();
    let plain = !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if plain {
        name.to_string()
    } else {
        "gliff".into()
    }
}

/// How many of the last stderr lines are kept to explain a failure.
const STDERR_LINES: usize = 16;

/// How long to wait on the main loop for the stderr reader thread to finish
/// draining after ssh exits, in case a stray descendant still holds stderr.
const STDERR_DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Build the ssh command that starts the remote screen window.
fn ssh_command(target: &Target, accept_new_host_key: bool) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]);
    if accept_new_host_key {
        cmd.args(["-o", "StrictHostKeyChecking=accept-new"]);
    }
    cmd.arg("--")
        .arg(&target.host)
        // The remote shell joins these words and parses them again: the
        // script is quoted for it, the gliff path is left to it, as
        // `--server-bin` is, and the name is a plain word.
        .args(["sh", "-c", &format!("'{REMOTE_SCRIPT}'"), "gliff"])
        .arg(&target.remote_bin)
        .arg(this_machine());
    cmd
}

/// Report the screen's exit reason once the stderr reader thread has finished
/// saving its final lines, without blocking the UI thread.
fn finish_after_stderr(
    host: String,
    status: i32,
    said: Arc<Mutex<Vec<String>>>,
    done_rx: mpsc::Receiver<()>,
    ended: impl FnOnce(Option<String>) + 'static,
) {
    // Killed by Stop or exited cleanly: `failure` never uses stderr lines, so
    // report immediately even if a descendant still holds stderr open.
    if !libc_exited(status) || ((status >> 8) & 0xff) == 0 {
        ended(None);
        return;
    }
    if !matches!(done_rx.try_recv(), Err(TryRecvError::Empty)) {
        let why = failure(&host, status, &said.lock().unwrap());
        ended(why);
        return;
    }
    glib::MainContext::ref_thread_default().spawn_local(async move {
        let deadline = Instant::now() + STDERR_DRAIN_WAIT;
        while matches!(done_rx.try_recv(), Err(TryRecvError::Empty)) && Instant::now() < deadline {
            glib::timeout_future(Duration::from_millis(10)).await;
        }
        let why = failure(&host, status, &said.lock().unwrap());
        ended(why);
    });
}

/// Put the probe in its own process group (so `Stop` kills any `Match exec`
/// subprocess too) and tie it to the spawning thread's lifetime.
fn isolate_and_kill_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    cmd.process_group(0);
    kill_with_parent(cmd);
}

/// Ask the kernel to kill `cmd` if the spawning thread exits, so a crash of
/// this process closes `gliff-server`'s stdin and lets it remove its output.
fn kill_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    let parent = rustix::process::getpid();
    // SAFETY: runs in the forked child before exec and calls only
    // async-signal-safe syscalls (`prctl(PR_SET_PDEATHSIG)` and `getppid`)
    // without allocating or taking locks.
    unsafe {
        cmd.pre_exec(move || {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))
                .map_err(std::io::Error::from)?;
            if rustix::process::getppid() != Some(parent) {
                return Err(std::io::Error::from(rustix::io::Errno::SRCH));
            }
            Ok(())
        });
    }
}

/// The gliff-server next to this gliff, so a build runs its own server, or
/// the one on PATH.
fn local_server() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("gliff-server")))
        .filter(|server| server.is_file())
        .unwrap_or_else(|| "gliff-server".into())
}

/// Why ssh ended, for the user, from its wait status and the last lines it
/// wrote; `None` for a normal end.
fn failure(host: &str, status: i32, said: &[String]) -> Option<String> {
    // A killed ssh (Stop) or the other window closing ends the screen
    // without an error.
    let code = if libc_exited(status) {
        (status >> 8) & 0xff
    } else {
        return None;
    };
    // clap ends an unknown-flag error with usage and help lines.
    let unknown_flag = said.iter().any(|l| l.contains("unexpected argument '--"));
    let reason = said.iter().rev().map(|l| l.trim()).find(|l| {
        !l.starts_with("Usage:") && !l.starts_with("For more information") && !l.starts_with("tip:")
    });
    match code {
        0 => None,
        127 => Some(format!("gliff is not installed on {host}")),
        _ if unknown_flag => Some(format!(
            "gliff on {host} is too old to show another machine's screen"
        )),
        _ => Some(match reason {
            Some(line) => line.to_string(),
            None => format!("The screen on {host} stopped (exit {code})"),
        }),
    }
}

/// `WIFEXITED` for the wait status glib passes to a child watch.
fn libc_exited(status: i32) -> bool {
    status & 0x7f == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn pump_until(main_ctx: &glib::MainContext, timeout: Duration, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for main loop");
            if !main_ctx.iteration(false) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Spawn a trivial server+ssh pair that exits immediately with code 0.
    fn dummy_session() -> Result<SpawnedSession, String> {
        let server = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let ssh = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(SpawnedSession { ssh, server })
    }

    #[test]
    fn exit_statuses_explain_themselves() {
        let exited = |code: i32| code << 8;
        let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(failure("h", exited(0), &[]), None);
        // Killed by Stop: SIGKILL, not an exit.
        assert_eq!(failure("h", 9, &lines("anything")), None);
        assert_eq!(
            failure("h", exited(127), &lines("bash: gliff: command not found")),
            Some("gliff is not installed on h".into())
        );
        // What clap prints for a flag an older gliff does not know.
        let old = "error: unexpected argument '--headless' found\n  tip: to pass '--headless' as a value, use '-- --headless'\nUsage: gliff [OPTIONS] [HOST]\nFor more information, try '--help'.";
        assert_eq!(
            failure("h", exited(2), &lines(old)),
            Some("gliff on h is too old to show another machine's screen".into())
        );
        assert_eq!(
            failure(
                "h",
                exited(255),
                &lines("ssh: connect to host h port 22: No route to host")
            ),
            Some("ssh: connect to host h port 22: No route to host".into())
        );
        assert_eq!(
            failure("h", exited(1), &[]),
            Some("The screen on h stopped (exit 1)".into())
        );
    }

    #[test]
    fn remote_script_survives_the_remote_shell() {
        // Single quotes keep it whole in sh, bash, zsh and fish, as long
        // as it holds no quote or backslash of its own.
        assert!(!REMOTE_SCRIPT.contains(['\'', '\\']));
        let name = this_machine();
        assert!(!name.is_empty() && !name.starts_with('-'));
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'));
    }

    #[test]
    fn ssh_relay_ignores_config_probe_and_relays_session() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let (_, rest) = REMOTE_SCRIPT
            .split_once("cat >\"$d/ssh\" <<\"END\" || exit 1\n")
            .expect("REMOTE_SCRIPT should define the ssh relay");
        let (shim, _) = rest
            .split_once("\nEND\n")
            .expect("REMOTE_SCRIPT ssh relay should end with END");

        let dir = std::env::temp_dir().join(format!("gliff-ssh-relay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shim_path = dir.join("ssh");
        std::fs::write(&shim_path, format!("{shim}\n")).unwrap();
        std::fs::set_permissions(&shim_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let harness = r#"
exec 3<&0 4>&1
probe=$( "$1" -G -- example </dev/null 2>&1 ) || exit 11
[ -z "$probe" ] || exit 12
probe_opts=$( "$1" -o BatchMode=yes -G -- example </dev/null 2>&1 ) || exit 13
[ -z "$probe_opts" ] || exit 14
trap "" TERM
got=$( printf "from-client\n" | "$1" -T -- example gliff-server -G )
[ "$got" = "from-server" ] || exit 15
"#;

        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(harness)
            .arg("test")
            .arg(&shim_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"from-server\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            output.status.success(),
            "harness failed with {:?}: stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"from-client\n");
    }

    #[test]
    fn child_dies_when_spawning_thread_exits() {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::mpsc;

        let (child_tx, child_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let spawner = std::thread::spawn(move || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf ready; exec cat"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            kill_with_parent(&mut cmd);
            let child = cmd.spawn().expect("spawn test child");
            child_tx.send(child).unwrap();
            let _ = release_rx.recv();
        });

        let mut child = child_rx.recv().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut ready = [0u8; 5];
        stdout.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");

        // Keep child's stdin open so EOF cannot be what ends `cat`.
        let _keep_stdin_open = child.stdin.take().unwrap();
        drop(release_tx);
        spawner.join().unwrap();

        let status = child.wait().unwrap();
        assert_eq!(
            status.signal(),
            Some(rustix::process::Signal::KILL.as_raw())
        );
    }

    #[test]
    fn ssh_command_adds_accept_new_only_when_policy_is_default() {
        let target = Target {
            host: "new-host".into(),
            remote_bin: "gliff".into(),
        };
        let with_default: Vec<_> = ssh_command(&target, true)
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        let host_pos = with_default.iter().position(|a| a == "new-host").unwrap();
        assert_eq!(with_default[host_pos - 1], "--");
        assert!(with_default[..host_pos]
            .windows(2)
            .any(|w| w == ["-o", "StrictHostKeyChecking=accept-new"]));

        let with_override: Vec<_> = ssh_command(&target, false)
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        assert!(!with_override
            .iter()
            .any(|a| a.contains("StrictHostKeyChecking")));
    }

    #[test]
    fn read_stderr_lines_survives_invalid_utf8() {
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let bytes: &[u8] = b"\xff\xfe banner\nerror: unexpected argument '--headless' found\n";
        read_stderr_lines(bytes, &said);
        let lines = said.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("unexpected argument '--headless'"));
    }

    #[test]
    fn finish_after_stderr_waits_for_final_lines_on_main_loop() {
        let main_ctx = glib::MainContext::new();
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let (tx, rx) = mpsc::channel::<()>();
        let got = Rc::new(RefCell::new(None::<Option<String>>));

        let said_writer = said.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            said_writer
                .lock()
                .unwrap()
                .push("error: unexpected argument '--headless' found".into());
            let _ = tx.send(());
        });

        let got_cb = got.clone();
        main_ctx
            .with_thread_default(|| {
                finish_after_stderr("h".into(), 2 << 8, said, rx, move |why| {
                    *got_cb.borrow_mut() = Some(why);
                });
                pump_until(&main_ctx, Duration::from_secs(5), || got.borrow().is_some());
            })
            .unwrap();

        assert_eq!(
            got.borrow().as_ref(),
            Some(&Some(
                "gliff on h is too old to show another machine's screen".into()
            ))
        );
    }

    #[test]
    fn finish_after_stderr_returns_immediately_on_stop_or_zero_exit() {
        for status in [9, 0] {
            let main_ctx = glib::MainContext::new();
            let said = Arc::new(Mutex::new(vec!["ignored".to_string()]));
            // Sender stays open forever; must not block or wait for timeout.
            let (_tx, rx) = mpsc::channel::<()>();
            let got = Rc::new(RefCell::new(None::<Option<String>>));
            let got_cb = got.clone();
            let start = Instant::now();
            main_ctx
                .with_thread_default(|| {
                    finish_after_stderr("h".into(), status, said, rx, move |why| {
                        *got_cb.borrow_mut() = Some(why);
                    });
                })
                .unwrap();
            assert_eq!(*got.borrow(), Some(None));
            assert!(start.elapsed() < Duration::from_millis(200));
        }
    }

    #[test]
    fn start_returns_before_probe_finishes_and_spawns_on_main_thread() {
        let main_ctx = glib::MainContext::new();
        let main_thread = std::thread::current().id();
        let spawned = Rc::new(RefCell::new(Vec::<(bool, std::thread::ThreadId)>::new()));
        let ended = Rc::new(RefCell::new(Vec::<Option<String>>::new()));
        let idle_ran = Rc::new(Cell::new(false));

        main_ctx
            .with_thread_default(|| {
                let mut probe = Command::new("/bin/sh");
                probe.args(["-c", "sleep 1; printf 'stricthostkeychecking ask\\n'"]);
                let spawned_cb = spawned.clone();
                let ended_cb = ended.clone();
                let t0 = Instant::now();
                let _display = Display::start_with(
                    probe,
                    move |accept_new| {
                        spawned_cb
                            .borrow_mut()
                            .push((accept_new, std::thread::current().id()));
                        dummy_session()
                    },
                    "host".into(),
                    move |why| ended_cb.borrow_mut().push(why),
                );
                // Must return immediately while the probe is still running.
                assert!(t0.elapsed() < Duration::from_millis(500));
                assert!(spawned.borrow().is_empty());

                // Main loop stays responsive while the probe is running.
                let idle_flag = idle_ran.clone();
                main_ctx.spawn_local(async move {
                    idle_flag.set(true);
                });
                pump_until(&main_ctx, Duration::from_secs(1), || idle_ran.get());
                assert!(spawned.borrow().is_empty());

                pump_until(&main_ctx, Duration::from_secs(5), || {
                    !ended.borrow().is_empty()
                });
            })
            .unwrap();

        assert_eq!(*spawned.borrow(), vec![(true, main_thread)]);
        assert_eq!(*ended.borrow(), vec![None]);
    }

    #[test]
    fn stop_during_probe_kills_process_group_and_never_spawns() {
        let main_ctx = glib::MainContext::new();
        let spawned = Rc::new(Cell::new(0usize));
        let ended = Rc::new(RefCell::new(Vec::<Option<String>>::new()));
        let pid_file =
            std::env::temp_dir().join(format!("gliff-probe-pgid-test-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);

        main_ctx
            .with_thread_default(|| {
                // Simulate `ssh -G` whose `Match exec` spawns a slow child
                // inheriting stdout: killing only the probe without its
                // process group would leave the child alive.
                let mut probe = Command::new("/bin/sh");
                probe.args([
                    "-c",
                    &format!("sleep 60 & echo $! > '{}' ; wait", pid_file.display()),
                ]);
                let spawned_cb = spawned.clone();
                let ended_cb = ended.clone();
                let display = Display::start_with(
                    probe,
                    move |_| {
                        spawned_cb.set(spawned_cb.get() + 1);
                        dummy_session()
                    },
                    "host".into(),
                    move |why| ended_cb.borrow_mut().push(why),
                );

                // Wait until the background `sleep 60` has actually started.
                let deadline = Instant::now() + Duration::from_secs(5);
                let child_pid: u32 = loop {
                    assert!(Instant::now() < deadline, "background sleep never started");
                    if let Ok(text) = std::fs::read_to_string(&pid_file) {
                        if let Ok(pid) = text.trim().parse::<u32>() {
                            break pid;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                };

                // Stop while holding a borrow that `ended` would also touch:
                // `stop()` must never invoke `ended` synchronously.
                {
                    let _ended_guard = ended.borrow();
                    if let Some(d) = display.borrow_mut().as_mut() {
                        d.stop();
                    }
                    assert!(ended.borrow().is_empty());
                }

                let t0 = Instant::now();
                pump_until(&main_ctx, Duration::from_secs(5), || {
                    !ended.borrow().is_empty()
                });
                assert!(t0.elapsed() < Duration::from_secs(2));

                // The background child in the probe's process group must be gone.
                // A killed orphan stays a zombie where PID 1 reaps nothing (as
                // in a CI container), so a zombie counts as gone too.
                let stat_path = format!("/proc/{child_pid}/stat");
                let gone = || match std::fs::read_to_string(&stat_path) {
                    Ok(stat) => stat
                        .rsplit_once(") ")
                        .is_some_and(|(_, rest)| rest.starts_with(['Z', 'X'])),
                    Err(_) => true,
                };
                let kill_deadline = Instant::now() + Duration::from_secs(2);
                while !gone() && Instant::now() < kill_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(gone(), "probe child {child_pid} survived stop()");
            })
            .unwrap();

        let _ = std::fs::remove_file(&pid_file);
        assert_eq!(spawned.get(), 0);
        assert_eq!(*ended.borrow(), vec![None]);
    }

    #[test]
    fn stop_while_waiting_for_probe_stdout_reports_immediately() {
        let main_ctx = glib::MainContext::new();
        let spawned = Rc::new(Cell::new(0usize));
        let ended = Rc::new(RefCell::new(Vec::<Option<String>>::new()));

        main_ctx
            .with_thread_default(|| {
                // Probe exits immediately while a background child still holds
                // stdout open, exercising the `probe_handled == true` branch of
                // `stop()` without waiting for the 2 s stdout drain cap.
                let mut probe = Command::new("/bin/sh");
                probe.args(["-c", "sleep 4 & printf 'stricthostkeychecking ask\\n'"]);
                let spawned_cb = spawned.clone();
                let ended_cb = ended.clone();
                let display = Display::start_with(
                    probe,
                    move |_| {
                        spawned_cb.set(spawned_cb.get() + 1);
                        dummy_session()
                    },
                    "host".into(),
                    move |why| ended_cb.borrow_mut().push(why),
                );

                // Pump until `probe` has exited and its child watch ran.
                pump_until(&main_ctx, Duration::from_secs(5), || {
                    matches!(
                        display.borrow().as_ref().map(|d| &d.state),
                        Some(State::Probing {
                            probe_handled: true,
                            ..
                        })
                    )
                });
                assert_eq!(spawned.get(), 0);
                assert!(ended.borrow().is_empty());

                let t0 = Instant::now();
                if let Some(d) = display.borrow_mut().as_mut() {
                    d.stop();
                }
                pump_until(&main_ctx, Duration::from_secs(5), || {
                    !ended.borrow().is_empty()
                });
                assert!(t0.elapsed() < Duration::from_millis(500));
            })
            .unwrap();

        assert_eq!(spawned.get(), 0);
        assert_eq!(*ended.borrow(), vec![None]);
    }

    #[test]
    fn stop_after_probe_exit_before_dispatch_never_spawns() {
        let main_ctx = glib::MainContext::new();
        let spawned = Rc::new(Cell::new(0usize));
        let ended = Rc::new(RefCell::new(Vec::<Option<String>>::new()));

        main_ctx
            .with_thread_default(|| {
                let mut probe = Command::new("/bin/sh");
                probe.args(["-c", "printf 'stricthostkeychecking ask\\n'"]);
                let spawned_cb = spawned.clone();
                let ended_cb = ended.clone();
                let display = Display::start_with(
                    probe,
                    move |_| {
                        spawned_cb.set(spawned_cb.get() + 1);
                        dummy_session()
                    },
                    "host".into(),
                    move |why| ended_cb.borrow_mut().push(why),
                );
                // Let the probe exit completely before pumping the main context.
                std::thread::sleep(Duration::from_millis(80));
                if let Some(d) = display.borrow_mut().as_mut() {
                    d.stop();
                }
                pump_until(&main_ctx, Duration::from_secs(5), || {
                    !ended.borrow().is_empty()
                });
            })
            .unwrap();

        assert_eq!(spawned.get(), 0);
        assert_eq!(*ended.borrow(), vec![None]);
    }

    #[test]
    fn drop_during_probe_cancels_without_spawning() {
        let main_ctx = glib::MainContext::new();
        let spawned = Rc::new(Cell::new(0usize));

        main_ctx
            .with_thread_default(|| {
                let mut probe = Command::new("/bin/sh");
                probe.args(["-c", "sleep 60 & wait"]);
                let spawned_cb = spawned.clone();
                let display = Display::start_with(
                    probe,
                    move |_| {
                        spawned_cb.set(spawned_cb.get() + 1);
                        dummy_session()
                    },
                    "host".into(),
                    |_| {},
                );
                drop(display);

                // Pump briefly to ensure no stale launch fires.
                let deadline = Instant::now() + Duration::from_millis(150);
                while Instant::now() < deadline {
                    main_ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
            .unwrap();

        assert_eq!(spawned.get(), 0);
    }

    #[test]
    fn spawn_failure_after_probe_reports_once() {
        let main_ctx = glib::MainContext::new();
        let ended = Rc::new(RefCell::new(Vec::<Option<String>>::new()));

        main_ctx
            .with_thread_default(|| {
                let mut probe = Command::new("/bin/sh");
                probe.args(["-c", "printf 'stricthostkeychecking yes\\n'"]);
                let ended_cb = ended.clone();
                let _display = Display::start_with(
                    probe,
                    |accept_new| {
                        assert!(!accept_new);
                        Err("gliff-server is not installed on this computer".into())
                    },
                    "host".into(),
                    move |why| ended_cb.borrow_mut().push(why),
                );
                pump_until(&main_ctx, Duration::from_secs(5), || {
                    !ended.borrow().is_empty()
                });
            })
            .unwrap();

        assert_eq!(
            *ended.borrow(),
            vec![Some(
                "gliff-server is not installed on this computer".into()
            )]
        );
    }

    #[test]
    fn missing_probe_binary_still_launches_asynchronously_with_false() {
        let main_ctx = glib::MainContext::new();
        let spawned = Rc::new(RefCell::new(Vec::<bool>::new()));
        let ended = Rc::new(RefCell::new(Vec::<Option<String>>::new()));

        main_ctx
            .with_thread_default(|| {
                let probe = Command::new("/nonexistent/gliff-probe-binary");
                let spawned_cb = spawned.clone();
                let ended_cb = ended.clone();
                let _display = Display::start_with(
                    probe,
                    move |accept_new| {
                        spawned_cb.borrow_mut().push(accept_new);
                        Err("ssh is not installed on this computer".into())
                    },
                    "host".into(),
                    move |why| ended_cb.borrow_mut().push(why),
                );
                // Must not run `ended` synchronously before `start_with` returns.
                assert!(ended.borrow().is_empty());
                pump_until(&main_ctx, Duration::from_secs(5), || {
                    !ended.borrow().is_empty()
                });
            })
            .unwrap();

        assert_eq!(*spawned.borrow(), vec![false]);
        assert_eq!(
            *ended.borrow(),
            vec![Some("ssh is not installed on this computer".into())]
        );
    }
}
