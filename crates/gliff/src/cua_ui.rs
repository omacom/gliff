//! The header's computer-use (CUA) popover for the shown ssh machine: the
//! host's status, and buttons to install the driver, copy the MCP client
//! config, and pull the kill switch.
//!
//! Every query is an ssh exec run with `gio::Subprocess` (the argv and the
//! port probe are prepared on gio's blocking pool), so the window never
//! waits on the network. ssh runs in batch mode, so it fails instead of
//! asking for a passphrase or password nobody can type, and each query is
//! killed after a time limit.

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gliff_cua::{CuaCommand, CuaInstallResult, CuaStatus, CuaStopResult};
use gliff_transport::{ssh_exec_argv, SshTarget};
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use crate::cua;

const TOOLTIP: &str = "AI Agent Control (CUA)";
const TOOLTIP_UNAVAILABLE: &str = "AI Agent Control (for machines reached over ssh)";
/// The rows of [`cua::status_rows`], in order.
const ROWS: [&str; 5] = ["Host", "Computer use", "Driver", "Mode", "Agents"];
/// A popover query gives up on an unreachable host after this many seconds.
const CONNECT_TIMEOUT: &str = "ConnectTimeout=5";
/// Never prompt: there is no terminal to answer a passphrase or password.
const BATCH_MODE: &str = "BatchMode=yes";
/// How long a status query or the kill switch may take in all.
const QUERY_LIMIT: Duration = Duration::from_secs(15);
/// How long an install (a download of tens of megabytes) may take.
const INSTALL_LIMIT: Duration = Duration::from_secs(180);

/// The ssh machine the popover talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub host: String,
    pub server_bin: String,
    pub ssh_args: Vec<String>,
}

impl From<&SshTarget> for Remote {
    fn from(t: &SshTarget) -> Self {
        Self {
            host: t.host.clone(),
            server_bin: t.server_bin.clone(),
            ssh_args: t.ssh_args.clone(),
        }
    }
}

/// The header button and its popover.
pub struct CuaControl {
    button: gtk::MenuButton,
    inner: Rc<Inner>,
}

struct Inner {
    popover: gtk::Popover,
    remote: RefCell<Option<Remote>>,
    /// Bumped when the machine changes, so a late answer about the previous
    /// one is dropped.
    generation: Cell<u64>,
    /// A status query is running.
    querying: Cell<bool>,
    /// Bumped by every status query, so only the newest one's answer is
    /// shown when a forced refresh overtakes one in flight.
    query_seq: Cell<u64>,
    /// An install or stop is running.
    busy: Cell<bool>,
    status: RefCell<Option<CuaStatus>>,
    values: Vec<gtk::Label>,
    /// The host's own notes (unrestricted mode, macOS permissions, …).
    notes: gtk::Label,
    guidance: gtk::Label,
    message: gtk::Label,
    install: gtk::Button,
    copy: gtk::Button,
    stop: gtk::Button,
    refresh: gtk::Button,
}

impl CuaControl {
    pub fn new() -> Self {
        let title = gtk::Label::builder()
            .label("AI Agent (CUA)")
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        let grid = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(4)
            .build();
        let values: Vec<gtk::Label> = ROWS
            .iter()
            .zip(0..)
            .map(|(key, row)| {
                let key = gtk::Label::builder()
                    .label(*key)
                    .xalign(0.0)
                    .valign(gtk::Align::Start)
                    .css_classes(["dim-label"])
                    .build();
                let value = gtk::Label::builder()
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .max_width_chars(32)
                    .build();
                grid.attach(&key, 0, row, 1, 1);
                grid.attach(&value, 1, row, 1, 1);
                value
            })
            .collect();
        let note = |classes: &[&str]| {
            gtk::Label::builder()
                .xalign(0.0)
                .wrap(true)
                .max_width_chars(40)
                .visible(false)
                .css_classes(classes.to_vec())
                .build()
        };
        let notes = note(&["dim-label"]);
        let guidance = note(&["dim-label"]);
        let message = note(&[]);
        let install = gtk::Button::builder()
            .label("Install CUA Driver")
            .css_classes(["suggested-action"])
            .visible(false)
            .build();
        let copy = gtk::Button::builder()
            .label("Copy MCP Config")
            .tooltip_text("Copy the MCP server entry that runs `gliff mcp` for this machine")
            .build();
        let stop = gtk::Button::builder()
            .label("Stop CUA Agents")
            .css_classes(["destructive-action"])
            .tooltip_text("Kill switch: cut every agent session and stop the driver")
            .visible(false)
            .build();
        let refresh = gtk::Button::builder().label("Refresh").build();

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(10)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .build();
        let buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .build();
        for b in [&install, &copy, &stop, &refresh] {
            buttons.append(b);
        }
        content.append(&title);
        content.append(&grid);
        content.append(&notes);
        content.append(&guidance);
        content.append(&message);
        content.append(&buttons);
        let popover = gtk::Popover::builder().child(&content).build();
        let button = gtk::MenuButton::builder()
            .child(&ai_agent_button_child())
            .tooltip_text(TOOLTIP_UNAVAILABLE)
            .popover(&popover)
            .sensitive(false)
            .build();

        let inner = Rc::new(Inner {
            popover,
            remote: RefCell::new(None),
            generation: Cell::new(0),
            querying: Cell::new(false),
            query_seq: Cell::new(0),
            busy: Cell::new(false),
            status: RefCell::new(None),
            values,
            notes,
            guidance,
            message,
            install,
            copy,
            stop,
            refresh,
        });
        connect(&inner);
        show(&inner);
        Self { button, inner }
    }

    pub fn widget(&self) -> &gtk::MenuButton {
        &self.button
    }

    /// Follow the shown tab: an ssh machine, or `None` for anything else.
    pub fn set_remote(&self, remote: Option<Remote>) {
        let available = remote.is_some();
        self.button.set_sensitive(available);
        self.button.set_tooltip_text(Some(if available {
            TOOLTIP
        } else {
            TOOLTIP_UNAVAILABLE
        }));
        let inner = &self.inner;
        if *inner.remote.borrow() == remote {
            return;
        }
        inner.generation.set(inner.generation.get() + 1);
        inner.querying.set(false);
        inner.busy.set(false);
        *inner.remote.borrow_mut() = remote;
        *inner.status.borrow_mut() = None;
        set_message(inner, None);
        show(inner);
        if !available {
            inner.popover.popdown();
        } else if inner.popover.is_visible() {
            refresh(inner, Refresh::Fresh);
        }
    }
}

/// Header-bar button content: a theme-colored symbolic robot icon next to an
/// "AI" label so the computer-use agent control is immediately recognizable.
fn ai_agent_button_child() -> gtk::Box {
    let icon = gtk::DrawingArea::builder()
        .content_width(16)
        .content_height(16)
        .valign(gtk::Align::Center)
        .build();
    icon.set_draw_func(|area, cr, width, height| {
        let color = area.color();
        cr.set_source_rgba(
            f64::from(color.red()),
            f64::from(color.green()),
            f64::from(color.blue()),
            f64::from(color.alpha()),
        );
        cr.scale(f64::from(width) / 16.0, f64::from(height) / 16.0);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        cr.set_line_join(gtk::cairo::LineJoin::Round);

        // Antenna tip + stem.
        cr.arc(8.0, 2.0, 1.15, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
        cr.set_line_width(1.4);
        cr.move_to(8.0, 3.0);
        cr.line_to(8.0, 4.8);
        let _ = cr.stroke();

        // Rounded robot head (2.6, 4.8) -> 10.8 x 9.0, radius 2.5.
        let (x, y, w, h, r) = (2.6, 4.8, 10.8, 9.0, 2.5);
        let pi = std::f64::consts::PI;
        cr.new_sub_path();
        cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
        cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
        cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
        cr.arc(x + r, y + r, r, pi, 1.5 * pi);
        cr.close_path();
        cr.set_line_width(1.45);
        let _ = cr.stroke();

        // Side ear nubs.
        cr.set_line_width(1.4);
        cr.move_to(1.1, 9.3);
        cr.line_to(2.4, 9.3);
        cr.move_to(13.6, 9.3);
        cr.line_to(14.9, 9.3);
        let _ = cr.stroke();

        // Robot eyes.
        cr.arc(6.0, 8.6, 1.15, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
        cr.arc(10.0, 8.6, 1.15, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();

        // Mouth bar.
        cr.set_line_width(1.25);
        cr.move_to(6.2, 11.4);
        cr.line_to(9.8, 11.4);
        let _ = cr.stroke();
    });

    let label = gtk::Label::builder()
        .label("AI")
        .valign(gtk::Align::Center)
        .css_classes(["caption-heading"])
        .build();
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(5)
        .build();
    row.append(&icon);
    row.append(&label);
    row
}

fn connect(inner: &Rc<Inner>) {
    let weak = Rc::downgrade(inner);
    inner.popover.connect_show(move |_| {
        if let Some(inner) = weak.upgrade() {
            refresh(&inner, Refresh::Fresh);
        }
    });
    let weak = Rc::downgrade(inner);
    inner.refresh.connect_clicked(move |_| {
        if let Some(inner) = weak.upgrade() {
            refresh(&inner, Refresh::Fresh);
        }
    });
    let weak = Rc::downgrade(inner);
    inner.install.connect_clicked(move |_| {
        if let Some(inner) = weak.upgrade() {
            act(&inner, CuaCommand::Install { version: None });
        }
    });
    let weak = Rc::downgrade(inner);
    inner.stop.connect_clicked(move |_| {
        if let Some(inner) = weak.upgrade() {
            act(&inner, CuaCommand::Stop);
        }
    });
    let weak = Rc::downgrade(inner);
    inner.copy.connect_clicked(move |_| {
        if let Some(inner) = weak.upgrade() {
            copy_config(&inner);
        }
    });
}

/// What a status refresh does with the query in flight and the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    /// Opened or asked for: join a query in flight; a successful answer
    /// clears the message left by an earlier one.
    Fresh,
    /// After an install or the kill switch: always query anew (a query in
    /// flight may predate the action), keeping the action's message.
    AfterAction,
}

/// Ask the host for its status.
fn refresh(inner: &Rc<Inner>, kind: Refresh) {
    let Some(remote) = inner.remote.borrow().clone() else {
        return;
    };
    if inner.querying.replace(true) && kind == Refresh::Fresh {
        return;
    }
    let seq = inner.query_seq.get() + 1;
    inner.query_seq.set(seq);
    let generation = inner.generation.get();
    show(inner);
    let inner = inner.clone();
    glib::spawn_future_local(async move {
        let result = run(&remote, CuaCommand::Status)
            .await
            .and_then(|a| cua::interpret::<CuaStatus>(&remote.host, &a));
        if inner.generation.get() != generation || inner.query_seq.get() != seq {
            return;
        }
        inner.querying.set(false);
        match result {
            Ok(status) => {
                *inner.status.borrow_mut() = Some(status);
                if kind == Refresh::Fresh {
                    set_message(&inner, None);
                }
            }
            Err(e) => {
                *inner.status.borrow_mut() = None;
                set_message(&inner, Some(&e));
            }
        }
        show(&inner);
    });
}

/// Run an install or the kill switch, then refresh the status.
fn act(inner: &Rc<Inner>, cmd: CuaCommand) {
    let Some(remote) = inner.remote.borrow().clone() else {
        return;
    };
    if inner.busy.replace(true) {
        return;
    }
    let generation = inner.generation.get();
    set_message(
        inner,
        Some(match cmd {
            CuaCommand::Install { .. } => "Installing cua-driver…",
            _ => "Stopping computer use…",
        }),
    );
    show(inner);
    let inner = inner.clone();
    glib::spawn_future_local(async move {
        let answer = run(&remote, cmd.clone()).await;
        if inner.generation.get() != generation {
            return;
        }
        inner.busy.set(false);
        let text = answer.and_then(|a| match cmd {
            CuaCommand::Install { .. } => cua::interpret::<CuaInstallResult>(&remote.host, &a)
                .map(|r| format!("Installed cua-driver {}.", r.version)),
            _ => cua::interpret::<CuaStopResult>(&remote.host, &a).map(|r| cua::stop_message(&r)),
        });
        set_message(&inner, Some(&text.unwrap_or_else(|e| e)));
        refresh(&inner, Refresh::AfterAction);
    });
}

fn copy_config(inner: &Inner) {
    let Some(remote) = inner.remote.borrow().clone() else {
        return;
    };
    let entry = cua::mcp_server_entry(&remote.host, &remote.server_bin);
    inner.popover.clipboard().set_text(&entry);
    set_message(
        inner,
        Some(&format!(
            "Copied. Add it to your MCP client's mcpServers as \"{}\", or run `gliff mcp --config {}` for more forms.",
            cua::mcp_server_name(&remote.host),
            remote.host
        )),
    );
}

fn set_message(inner: &Inner, text: Option<&str>) {
    inner.message.set_label(text.unwrap_or_default());
    inner.message.set_visible(text.is_some());
}

/// Update every row and button from the state.
fn show(inner: &Inner) {
    let remote = inner.remote.borrow();
    let status = inner.status.borrow();
    let host = remote.as_ref().map_or("", |r| r.host.as_str());
    let filler = if inner.querying.get() {
        "Checking…"
    } else {
        "—"
    };
    let rows = match status.as_ref() {
        Some(status) => cua::status_rows(host, status)
            .into_iter()
            .map(|(_, v)| v)
            .collect(),
        None => std::iter::once(host.to_owned())
            .chain(std::iter::repeat_n(filler.to_owned(), ROWS.len() - 1))
            .collect::<Vec<_>>(),
    };
    for (label, value) in inner.values.iter().zip(rows) {
        label.set_label(&value);
    }
    let notes = status.as_ref().map_or_else(String::new, notes_text);
    inner.notes.set_visible(!notes.is_empty());
    inner.notes.set_label(&notes);

    let disabled = status.as_ref().filter(|s| !s.enabled);
    inner.guidance.set_visible(disabled.is_some());
    if let Some(s) = disabled {
        inner.guidance.set_label(&cua::enable_hint(&s.os));
    }
    let idle = !inner.busy.get();
    inner
        .install
        .set_visible(status.as_ref().is_some_and(|s| s.enabled && !s.installed));
    inner.install.set_sensitive(idle);
    inner.stop.set_visible(
        status
            .as_ref()
            .is_some_and(|s| s.enabled || s.running || s.active_clients > 0),
    );
    inner.stop.set_sensitive(idle);
    inner.copy.set_sensitive(remote.is_some());
    inner
        .refresh
        .set_sensitive(remote.is_some() && !inner.querying.get());
}

/// The host's notes, one per line, except the ones the rows and the
/// guidance already say.
fn notes_text(status: &CuaStatus) -> String {
    status
        .notes
        .iter()
        .filter(|n| {
            !(n.starts_with("computer use is disabled")
                || n.starts_with("cua-driver is not installed"))
        })
        .map(|n| format!("• {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How long `cmd` may run before it is killed.
fn time_limit(cmd: &CuaCommand) -> Duration {
    match cmd {
        CuaCommand::Install { .. } => INSTALL_LIMIT,
        _ => QUERY_LIMIT,
    }
}

/// Run one exec command on the remote and collect its answer. ssh never
/// prompts, and is killed if it runs past [`time_limit`].
async fn run(remote: &Remote, cmd: CuaCommand) -> Result<cua::Answer, String> {
    let limit = time_limit(&cmd);
    let started = Instant::now();
    let timeout_msg = || {
        format!(
            "{} did not answer within {} seconds",
            remote.host,
            limit.as_secs()
        )
    };
    let (host, server_bin) = (remote.host.clone(), remote.server_bin.clone());
    let mut ssh_args = remote.ssh_args.clone();
    // Appended, so the machine's own options win.
    for option in [CONNECT_TIMEOUT, BATCH_MODE] {
        ssh_args.extend(["-o".to_owned(), option.to_owned()]);
    }
    let argv: Vec<OsString> = match glib::future_with_timeout(
        limit,
        gio::spawn_blocking(move || {
            ssh_exec_argv(&cua::exec_target(&host, &server_bin, &cmd, ssh_args))
        }),
    )
    .await
    {
        Ok(Ok(argv)) => argv,
        Ok(Err(_)) => return Err("preparing the ssh command failed".to_owned()),
        Err(_) => return Err(timeout_msg()),
    };
    let remaining = limit.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(timeout_msg());
    }
    let argv: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
    // A piped stdin that is closed at once: ssh must not read the
    // terminal gliff was started from.
    let flags = gio::SubprocessFlags::STDIN_PIPE
        | gio::SubprocessFlags::STDOUT_PIPE
        | gio::SubprocessFlags::STDERR_PIPE;
    let process =
        gio::Subprocess::newv(&argv, flags).map_err(|e| format!("cannot run ssh: {e}"))?;
    let (stdout, stderr) =
        match glib::future_with_timeout(remaining, process.communicate_utf8_future(None)).await {
            Ok(answer) => answer.map_err(|e| format!("ssh failed: {e}"))?,
            Err(_) => {
                process.force_exit();
                return Err(timeout_msg());
            }
        };
    let code = if process.has_exited() {
        process.exit_status()
    } else {
        -1
    };
    Ok(cua::Answer {
        code,
        stdout: stdout.map(String::from).unwrap_or_default(),
        stderr: stderr.map(String::from).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_match_the_status_rows() {
        let status = CuaStatus {
            enabled: true,
            installed: true,
            driver_path: None,
            driver_version: None,
            running: false,
            permission_mode: Default::default(),
            active_clients: 0,
            os: "linux".into(),
            arch: "x86_64".into(),
            socket_path: String::new(),
            notes: vec![],
        };
        let keys: Vec<&str> = cua::status_rows("h", &status)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(keys, ROWS);
    }

    #[test]
    fn notes_skip_what_the_rows_say() {
        let status = CuaStatus {
            enabled: false,
            installed: false,
            driver_path: None,
            driver_version: None,
            running: false,
            permission_mode: gliff_cua::PermissionMode::Unrestricted,
            active_clients: 0,
            os: "linux".into(),
            arch: "x86_64".into(),
            socket_path: String::new(),
            notes: vec![
                "computer use is disabled on this host; …".into(),
                "cua-driver is not installed on this host; …".into(),
                "unrestricted mode: cua-driver approvals are bypassed".into(),
            ],
        };
        assert_eq!(
            notes_text(&status),
            "• unrestricted mode: cua-driver approvals are bypassed"
        );
    }

    #[test]
    fn installs_get_longer_than_queries() {
        assert_eq!(time_limit(&CuaCommand::Status), QUERY_LIMIT);
        assert_eq!(time_limit(&CuaCommand::Stop), QUERY_LIMIT);
        assert_eq!(
            time_limit(&CuaCommand::Install { version: None }),
            INSTALL_LIMIT
        );
    }

    #[test]
    fn a_remote_follows_its_ssh_target() {
        let mut t = SshTarget::new("me@box");
        t.server_bin = "~/.local/bin/gliff-server".into();
        t.ssh_args = vec!["-J".into(), "jump".into()];
        assert_eq!(
            Remote::from(&t),
            Remote {
                host: "me@box".into(),
                server_bin: "~/.local/bin/gliff-server".into(),
                ssh_args: vec!["-J".into(), "jump".into()],
            }
        );
    }
}
