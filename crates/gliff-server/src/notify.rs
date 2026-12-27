//! Desktop notifications for pastes from the client that take a while, over
//! `org.freedesktop.Notifications` on the session bus. The remote side has no
//! gliff window, so a notification is where progress and cancel live. Daemons
//! such as mako, dunst and swaync draw the `value` hint as a bar.
//!
//! libdbus is blocking, so one thread owns the connection: it posts each
//! report as it arrives and dispatches the daemon's signals in between.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dbus::arg::{RefArg, Variant};
use dbus::blocking::Connection;
use dbus::message::MatchRule;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use gliff_transport::clipboard::progress::{describe, human_bytes, Jobs, Progress, State};

const APP: &str = "gliff";
const ICON: &str = "edit-paste-symbolic";
const CANCEL: &str = "cancel";
const BUS: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);

/// Start the notification thread. Every report sent to the first sender
/// becomes, or updates, one notification per job; a Cancel pressed on one
/// arrives as the job's id on the receiver.
pub fn start() -> (Sender<(u32, Progress)>, UnboundedReceiver<u32>) {
    let (report_tx, report_rx) = std::sync::mpsc::channel();
    let (cancel_tx, cancel_rx) = unbounded_channel();
    let spawned = std::thread::Builder::new()
        .name("gliff-notify".into())
        .spawn(move || {
            if let Err(e) = run(report_rx, cancel_tx) {
                tracing::warn!(error = %e, "clipboard notifications unavailable");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "clipboard notification thread");
    }
    (report_tx, cancel_rx)
}

/// Cancel, on the current `LocalSet`, every job whose id arrives.
pub fn forward_cancels(mut cancels: UnboundedReceiver<u32>, jobs: Jobs) {
    tokio::task::spawn_local(async move {
        while let Some(job) = cancels.recv().await {
            jobs.cancel(job);
        }
    });
}

fn run(reports: Receiver<(u32, Progress)>, cancels: UnboundedSender<u32>) -> dbus::Result<()> {
    let conn = Connection::new_session()?;
    let notes = Arc::new(Mutex::new(Notes::default()));
    let on_action = notes.clone();
    conn.add_match(
        MatchRule::new_signal(BUS, "ActionInvoked"),
        move |(id, key): (u32, String), _, _| {
            if key == CANCEL {
                if let Some(job) = on_action.lock().unwrap().job_of(id) {
                    let _ = cancels.send(job);
                }
            }
            true
        },
    )?;
    let on_close = notes.clone();
    conn.add_match(
        MatchRule::new_signal(BUS, "NotificationClosed"),
        move |(id, _reason): (u32, u32), _, _| {
            on_close.lock().unwrap().dismissed(id);
            true
        },
    )?;
    let proxy = conn.with_proxy(BUS, PATH, CALL_TIMEOUT);
    loop {
        loop {
            let (job, p) = match reports.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            };
            let Some(slot) = notes.lock().unwrap().slot_for(job, &p) else {
                continue;
            };
            let note = render(&p);
            let hints: HashMap<&str, Variant<Box<dyn RefArg>>> = note
                .hints
                .into_iter()
                .map(|(k, v)| (k, Variant(v)))
                .collect();
            let sent: dbus::Result<(u32,)> = proxy.method_call(
                BUS,
                "Notify",
                (
                    APP,
                    slot.replaces,
                    ICON,
                    note.summary.as_str(),
                    note.body.as_str(),
                    note.actions,
                    hints,
                    note.timeout,
                ),
            );
            match sent {
                Ok((id,)) => {
                    notes.lock().unwrap().shown(job, id, &p);
                    if let Some(stale) = slot.close {
                        let closed: dbus::Result<()> =
                            proxy.method_call(BUS, "CloseNotification", (stale,));
                        if let Err(e) = closed {
                            tracing::debug!(error = %e, "closing clipboard notification failed");
                        }
                    }
                }
                Err(e) => tracing::debug!(error = %e, "clipboard notification failed"),
            }
        }
        conn.process(POLL)?;
    }
}

/// Which notification shows which job. A notification the user closed stays
/// closed: its job is not shown again unless it fails. Failures of every job
/// share one notification, so a burst of them cannot flood the desktop.
#[derive(Default)]
struct Notes {
    by_job: HashMap<u32, u32>,
    by_note: HashMap<u32, u32>,
    silenced: Vec<u32>,
    /// The notification that shows the latest failure, while it is open.
    failure_note: Option<u32>,
}

/// Where to post a report.
#[derive(Debug, PartialEq)]
struct Slot {
    /// The notification id to replace; 0 posts a new one.
    replaces: u32,
    /// The job's own notification, which the shared one replaces, to close.
    close: Option<u32>,
}

impl Notes {
    /// Where to post this report, or `None` to skip it.
    fn slot_for(&mut self, job: u32, p: &Progress) -> Option<Slot> {
        let failed = matches!(p.state, State::Failed(_));
        if self.silenced.contains(&job) {
            if !failed {
                return None;
            }
            self.silenced.retain(|&j| j != job);
        }
        let own = self.by_job.get(&job).copied();
        if let Some(shared) = self.failure_note.filter(|_| failed) {
            return Some(Slot {
                replaces: shared,
                close: own.filter(|&n| n != shared),
            });
        }
        Some(Slot {
            replaces: own.unwrap_or(0),
            close: None,
        })
    }

    fn shown(&mut self, job: u32, note: u32, p: &Progress) {
        if p.is_final() {
            if let Some(old) = self.by_job.remove(&job) {
                self.by_note.remove(&old);
            }
            if matches!(p.state, State::Failed(_)) {
                self.failure_note = Some(note);
            }
        } else {
            self.by_job.insert(job, note);
            self.by_note.insert(note, job);
        }
    }

    fn job_of(&self, note: u32) -> Option<u32> {
        self.by_note.get(&note).copied()
    }

    fn dismissed(&mut self, note: u32) {
        if self.failure_note == Some(note) {
            self.failure_note = None;
        }
        if let Some(job) = self.by_note.remove(&note) {
            self.by_job.remove(&job);
            self.silenced.push(job);
        }
    }
}

struct Note {
    summary: String,
    body: String,
    actions: Vec<&'static str>,
    hints: Vec<(&'static str, Box<dyn RefArg>)>,
    /// Milliseconds; 0 never expires, -1 is the daemon's default.
    timeout: i32,
}

fn render(p: &Progress) -> Note {
    let mut hints: Vec<(&'static str, Box<dyn RefArg>)> = Vec::new();
    match &p.state {
        State::Running => {
            if let Some(pct) = p.percent() {
                hints.push(("value", Box::new(pct as i32)));
            }
            Note {
                summary: format!("Pasting {}", p.label),
                body: describe(p),
                actions: vec![CANCEL, "Cancel"],
                hints,
                timeout: 0,
            }
        }
        State::Done => Note {
            summary: format!("Pasted {}", p.label),
            body: human_bytes(p.done),
            actions: vec![],
            hints,
            timeout: -1,
        },
        State::Cancelled => Note {
            summary: format!("Paste of {} cancelled", p.label),
            body: String::new(),
            actions: vec![],
            hints,
            timeout: -1,
        },
        State::Failed(e) => {
            hints.push(("urgency", Box::new(1u8)));
            Note {
                summary: format!("Paste of {} failed", p.label),
                body: e.clone(),
                actions: vec![],
                hints,
                timeout: -1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(pct_of: Option<u64>) -> Progress {
        Progress {
            label: "photos".into(),
            done: 25,
            total: pct_of,
            rate: 0.0,
            state: State::Running,
        }
    }

    fn failed() -> Progress {
        let mut p = running(None);
        p.state = State::Failed("gone".into());
        p
    }

    fn slot(replaces: u32) -> Slot {
        Slot {
            replaces,
            close: None,
        }
    }

    fn hint_i32(n: &Note, key: &str) -> Option<i32> {
        n.hints
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.as_i64())
            .map(|v| v as i32)
    }

    #[test]
    fn a_running_paste_has_a_bar_and_a_cancel_action() {
        let n = render(&running(Some(100)));
        assert_eq!(n.summary, "Pasting photos");
        assert_eq!(n.actions, vec!["cancel", "Cancel"]);
        assert_eq!(hint_i32(&n, "value"), Some(25));
        assert_eq!(n.timeout, 0);
        let unknown = render(&running(None));
        assert_eq!(hint_i32(&unknown, "value"), None);
    }

    #[test]
    fn a_dismissed_job_is_only_shown_again_when_it_fails() {
        let mut notes = Notes::default();
        assert_eq!(notes.slot_for(7, &running(None)), Some(slot(0)));
        notes.shown(7, 42, &running(None));
        assert_eq!(notes.slot_for(7, &running(None)), Some(slot(42)));
        assert_eq!(notes.job_of(42), Some(7));
        notes.dismissed(42);
        assert_eq!(notes.slot_for(7, &running(None)), None);
        assert_eq!(notes.slot_for(7, &failed()), Some(slot(0)));
    }

    #[test]
    fn failures_of_different_jobs_share_one_notification() {
        let mut notes = Notes::default();
        assert_eq!(notes.slot_for(1, &failed()), Some(slot(0)));
        notes.shown(1, 10, &failed());
        assert_eq!(notes.slot_for(2, &failed()), Some(slot(10)));
        notes.shown(2, 10, &failed());
        // Once it is closed, the next failure posts a new one.
        notes.dismissed(10);
        assert_eq!(notes.slot_for(3, &failed()), Some(slot(0)));
    }

    #[test]
    fn a_failure_closes_the_running_notification_of_its_job() {
        let mut notes = Notes::default();
        notes.shown(1, 10, &failed());
        notes.shown(2, 20, &running(None));
        assert_eq!(
            notes.slot_for(2, &failed()),
            Some(Slot {
                replaces: 10,
                close: Some(20)
            })
        );
        notes.shown(2, 10, &failed());
        // The closed running notification must not silence anything.
        notes.dismissed(20);
        assert!(notes.silenced.is_empty());
    }

    #[test]
    fn a_failed_paste_is_not_critical() {
        let n = render(&failed());
        assert_eq!(hint_i32(&n, "urgency"), Some(1));
    }
}
