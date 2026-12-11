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
use std::time::{Duration, Instant};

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
/// Suppress duplicate identical failure notifications while the previous one
/// is still open and newer than this window.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(1);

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
            let now = Instant::now();
            let Some(replaces) = notes.lock().unwrap().slot_for(job, &p, now) else {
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
                    replaces,
                    ICON,
                    note.summary.as_str(),
                    note.body.as_str(),
                    note.actions,
                    hints,
                    note.timeout,
                ),
            );
            match sent {
                Ok((id,)) => notes.lock().unwrap().shown(job, id, &p, Instant::now()),
                Err(e) => tracing::debug!(error = %e, "clipboard notification failed"),
            }
        }
        conn.process(POLL)?;
    }
}

struct FailureNote {
    id: u32,
    label: String,
    error: String,
    at: Instant,
}

/// Which notification shows which job. A notification the user closed stays
/// closed: its job is not shown again unless it fails. Failure notifications
/// share a single slot across jobs so repeated paste failures update one
/// notification instead of flooding the desktop.
#[derive(Default)]
struct Notes {
    by_job: HashMap<u32, u32>,
    by_note: HashMap<u32, u32>,
    silenced: Vec<u32>,
    last_failure: Option<FailureNote>,
}

impl Notes {
    /// The notification id to replace for this report, or `None` to skip it.
    fn slot_for(&mut self, job: u32, p: &Progress, now: Instant) -> Option<u32> {
        if self.silenced.contains(&job) {
            if matches!(p.state, State::Failed(_)) {
                self.silenced.retain(|&j| j != job);
            } else {
                if p.is_final() {
                    self.silenced.retain(|&j| j != job);
                }
                return None;
            }
        }
        if let Some(&id) = self.by_job.get(&job) {
            return Some(id);
        }
        if let State::Failed(ref err) = p.state {
            if let Some(ref last) = self.last_failure {
                if last.label == p.label
                    && last.error == *err
                    && now.saturating_duration_since(last.at) < FAILURE_COOLDOWN
                {
                    return None;
                }
                return Some(last.id);
            }
        }
        Some(0)
    }

    fn shown(&mut self, job: u32, note: u32, p: &Progress, now: Instant) {
        if p.is_final() {
            if let Some(old) = self.by_job.remove(&job) {
                self.by_note.remove(&old);
            }
            if let State::Failed(ref err) = p.state {
                self.last_failure = Some(FailureNote {
                    id: note,
                    label: p.label.clone(),
                    error: err.clone(),
                    at: now,
                });
            } else if self.last_failure.as_ref().is_some_and(|f| f.id == note) {
                self.last_failure = None;
            }
        } else {
            if self.last_failure.as_ref().is_some_and(|f| f.id == note) {
                self.last_failure = None;
            }
            if let Some(old) = self.by_job.insert(job, note) {
                if old != note {
                    self.by_note.remove(&old);
                }
            }
            self.by_note.insert(note, job);
        }
    }

    fn job_of(&self, note: u32) -> Option<u32> {
        self.by_note.get(&note).copied()
    }

    fn dismissed(&mut self, note: u32) {
        if let Some(job) = self.by_note.remove(&note) {
            self.by_job.remove(&job);
            self.silenced.push(job);
        }
        if self.last_failure.as_ref().is_some_and(|f| f.id == note) {
            self.last_failure = None;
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

    fn failed(label: &str, err: &str) -> Progress {
        Progress {
            label: label.into(),
            done: 0,
            total: None,
            rate: 0.0,
            state: State::Failed(err.into()),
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
    fn a_failed_paste_uses_normal_urgency() {
        let n = render(&failed("text", "io: Broken pipe"));
        assert_eq!(n.summary, "Paste of text failed");
        assert_eq!(n.body, "io: Broken pipe");
        assert_eq!(hint_i32(&n, "urgency"), Some(1));
        assert_eq!(n.timeout, -1);
    }

    #[test]
    fn a_dismissed_job_is_only_shown_again_when_it_fails() {
        let mut notes = Notes::default();
        let t0 = Instant::now();
        let run = running(None);
        assert_eq!(notes.slot_for(7, &run, t0), Some(0));
        notes.shown(7, 42, &run, t0);
        assert_eq!(notes.slot_for(7, &run, t0), Some(42));
        assert_eq!(notes.job_of(42), Some(7));
        notes.dismissed(42);
        assert_eq!(notes.slot_for(7, &run, t0), None);
        let err = failed("photos", "gone");
        assert_eq!(notes.slot_for(7, &err, t0), Some(0));

        // Finishing a silenced job clears it from the silenced list without showing.
        assert_eq!(notes.slot_for(8, &run, t0), Some(0));
        notes.shown(8, 43, &run, t0);
        notes.dismissed(43);
        let mut done = running(None);
        done.state = State::Done;
        assert_eq!(notes.slot_for(8, &done, t0), None);
        assert!(notes.silenced.is_empty());
    }

    #[test]
    fn repeated_failures_across_jobs_dedupe_and_replace_in_place() {
        let mut notes = Notes::default();
        let t0 = Instant::now();
        let pipe = failed("text", "io: Broken pipe");

        // First failure opens a new notification.
        assert_eq!(notes.slot_for(1, &pipe, t0), Some(0));
        notes.shown(1, 10, &pipe, t0);

        // Identical failure on a new job within the cooldown is suppressed.
        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(notes.slot_for(2, &pipe, t1), None);

        // A different failure updates the existing failure notification immediately.
        let disk = failed("photos", "no space left");
        assert_eq!(notes.slot_for(3, &disk, t1), Some(10));
        notes.shown(3, 10, &disk, t1);

        // After the cooldown, the same failure replaces the existing notification in-place.
        let t2 = t1 + FAILURE_COOLDOWN;
        assert_eq!(notes.slot_for(4, &disk, t2), Some(10));
        notes.shown(4, 10, &disk, t2);

        // Once the failure notification is dismissed, the next failure opens a fresh one.
        notes.dismissed(10);
        assert_eq!(notes.slot_for(5, &disk, t2), Some(0));
    }

    #[test]
    fn a_running_job_replaces_its_own_progress_notification_when_it_fails() {
        let mut notes = Notes::default();
        let t0 = Instant::now();
        let pipe = failed("text", "io: Broken pipe");

        // An earlier fast failure is currently shown on notification 10.
        assert_eq!(notes.slot_for(1, &pipe, t0), Some(0));
        notes.shown(1, 10, &pipe, t0);

        // A separate long-running job has its own progress bar on notification 42.
        let run = running(Some(100));
        assert_eq!(notes.slot_for(2, &run, t0), Some(0));
        notes.shown(2, 42, &run, t0);

        // When job 2 fails, even with the same error within cooldown, it must
        // replace its own progress bar (42) so the bar does not stay stuck.
        assert_eq!(notes.slot_for(2, &pipe, t0), Some(42));
        notes.shown(2, 42, &pipe, t0);
        assert_eq!(notes.job_of(42), None);

        // Dismissing the earlier notification 10 does not clear the newer failure 42.
        notes.dismissed(10);
        let t1 = t0 + FAILURE_COOLDOWN;
        assert_eq!(notes.slot_for(3, &pipe, t1), Some(42));
    }
}
