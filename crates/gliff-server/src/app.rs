//! A session that runs one app on its private screen: the app starts on a
//! workspace of its own pinned to the session's headless output, and its
//! first window opens fullscreen, above the bar the remote's shell puts on
//! every screen. The session follows the
//! app's title and ends when its last window closes; ending the session
//! first closes the app as its close button would, waiting for a window
//! still to come for as long as the app may take to open one.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// How long an app may take to open its first window.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the app's windows are listed.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub enum Poll {
    Title(String),
    Closed,
}

/// The running app. A thread lists its windows, since a slow compositor
/// would hold up the session's loop, and reports a new title or the close.
pub struct App {
    instance: hypr_ipc::Instance,
    workspace: String,
    stop: Option<std::sync::mpsc::Sender<()>>,
    watcher: Option<std::thread::JoinHandle<Watch>>,
    launched: bool,
    pub input: AppInput,
}

#[derive(PartialEq)]
pub enum AppInput {
    Waiting,
    Ready,
    Active,
}

struct Watch {
    instance: hypr_ipc::Instance,
    workspace: String,
    started: Instant,
    opened: bool,
    title: String,
}

impl App {
    /// Start `command`; its title changes and its close arrive on the
    /// returned channel.
    pub fn launch(
        instance: &hypr_ipc::Instance,
        output: &str,
        command: &str,
    ) -> Result<(Self, tokio::sync::mpsc::UnboundedReceiver<Poll>)> {
        let workspace = output.to_owned();
        anyhow::ensure!(
            instance.monitors()?.iter().any(|m| m.name == output
                && m.active_workspace
                    .as_ref()
                    .is_some_and(|w| w.name == workspace)),
            "app workspace is not visible on the private screen"
        );
        anyhow::ensure!(
            on_workspace(instance.clients()?, &workspace).is_empty(),
            "app workspace is already occupied"
        );
        let (polls, polled) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = std::sync::mpsc::channel();
        let mut watch = Watch {
            instance: instance.clone(),
            workspace: workspace.clone(),
            started: Instant::now(),
            opened: false,
            title: String::new(),
        };
        let watcher = std::thread::Builder::new()
            .name("gliff-app".into())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(POLL_INTERVAL)
                {
                    let poll = watch.poll();
                    let closed = matches!(poll, Some(Poll::Closed));
                    if let Some(poll) = poll {
                        if polls.send(poll).is_err() || closed {
                            break;
                        }
                    }
                }
                watch
            })?;
        // The app exists before the command runs, so a failed start below
        // still closes whatever opened.
        let mut app = Self {
            instance: instance.clone(),
            workspace,
            stop: Some(stop),
            watcher: Some(watcher),
            launched: false,
            input: AppInput::Waiting,
        };
        instance
            .exec_on_workspace(&app.workspace, command)
            .context("start the app")?;
        app.launched = true;
        tracing::info!(command, workspace = app.workspace, "app started");
        Ok((app, polled))
    }
}

impl Watch {
    fn poll(&mut self) -> Option<Poll> {
        let windows = match self.instance.clients() {
            Ok(clients) => on_workspace(clients, &self.workspace),
            Err(e) => {
                tracing::debug!(error = %e, "cannot list the app's windows");
                return None;
            }
        };
        let Some(first) = windows.first() else {
            if self.opened || self.started.elapsed() >= OPEN_TIMEOUT {
                tracing::info!(opened = self.opened, "app closed");
                return Some(Poll::Closed);
            }
            return None;
        };
        if !self.opened || first.title != self.title {
            self.opened = true;
            self.title = first.title.clone();
            return Some(Poll::Title(self.title.clone()));
        }
        None
    }
}

impl Drop for App {
    fn drop(&mut self) {
        drop(self.stop.take());
        let watch = self.watcher.take().and_then(|w| w.join().ok());
        let (started, mut opened) = watch.map_or((Instant::now(), true), |w| (w.started, w.opened));
        if !self.launched {
            return;
        }
        if !opened {
            tracing::info!("waiting for the app's first window to close it");
        }
        loop {
            let windows = self
                .instance
                .clients()
                .map(|clients| on_workspace(clients, &self.workspace))
                .unwrap_or_default();
            opened |= !windows.is_empty();
            for window in windows {
                if let Err(e) = self.instance.close_window(&window.address) {
                    tracing::warn!(error = %e, "cannot close the app's window");
                }
            }
            if opened || started.elapsed() >= OPEN_TIMEOUT {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

fn on_workspace(clients: Vec<hypr_ipc::Client>, workspace: &str) -> Vec<hypr_ipc::Client> {
    clients
        .into_iter()
        .filter(|c| c.workspace.name == workspace)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apps_own_workspace_counts() {
        let clients: Vec<hypr_ipc::Client> = serde_json::from_str(
            r#"[
                {"address": "0x1", "title": "app", "workspace": {"id": -1337, "name": "gliff-app-7"}},
                {"address": "0x2", "title": "other", "workspace": {"id": 1, "name": "1"}},
                {"address": "0x3", "title": "else", "workspace": {"id": -1338, "name": "gliff-app-77"}}
            ]"#,
        )
        .unwrap();
        let ours = on_workspace(clients, "gliff-app-7");
        assert_eq!(ours.len(), 1);
        assert_eq!(ours[0].address, "0x1");
    }
}
