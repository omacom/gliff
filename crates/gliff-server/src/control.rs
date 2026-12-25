//! `--control SIDE`: no picture, only this machine's keyboard and pointer,
//! driven by a client whose screens lie on SIDE of this machine's. The
//! pointer is bound to the screen on that side, which the client's pointer
//! crosses into.

use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::time::Instant;

use gliff_bridge::Bridge;
use gliff_proto::{
    ClientMsg, OutputInfo as ProtoOutput, ServerMsg, SessionInfo, FEATURE_KEYBOARD_LOCKS,
    PROTOCOL_VERSION,
};
use gliff_transport::clipboard::progress::Jobs;
use gliff_transport::clipboard::{self, outbound_channel, Transfers};
use gliff_transport::Framed;
use hypr_edge::{screen_on, Side};
use hypr_input::{
    Axis as InAxis, Clipboard, ClipboardEvent, Input, InputCmd, InputConfig, InputEvent,
};
use hypr_wl::Target;

use crate::notify;
use crate::session::{
    ended_by_host, handshake, now_ms, report_setup, spawn_reader, Inbound, END_NOTICE_TIMEOUT,
};

/// How long the client may say nothing. It pings every two seconds and gives
/// a link up after six, so one that is silent for longer is gone, and the keys
/// and buttons it held are to be let go.
const CLIENT_SILENCE: Duration = Duration::from_secs(10);

pub async fn run<R, W>(
    rd: R,
    wr: W,
    target: Target,
    side: Side,
    shutdown: impl Future<Output = ()>,
) -> Result<()>
where
    R: AsyncRead + Unpin + 'static,
    W: AsyncWrite + Unpin + 'static,
{
    let mut shutdown = std::pin::pin!(shutdown);
    let mut reader = Framed::new(rd);
    let mut writer = Framed::new(wr);
    let (keymap, _) = tokio::select! {
        hello = handshake(&mut reader, &mut writer) => hello?,
        () = &mut shutdown => {
            end_by_host(&mut writer).await;
            return Ok(());
        }
    };
    let instance = report_setup(
        &mut writer,
        shutdown.as_mut(),
        target.instance().context("find Hyprland instance"),
    )
    .await?;
    let monitors = report_setup(
        &mut writer,
        shutdown.as_mut(),
        instance.monitors().context("list monitors"),
    )
    .await?;
    let screen = screen_on(&monitors, side)
        .and_then(|(name, _)| monitors.iter().find(|m| m.name == name))
        .with_context(|| format!("this machine has no screen on the {} side", side.name()));
    let monitor = report_setup(&mut writer, shutdown.as_mut(), screen)
        .await?
        .clone();
    let (_, rect) = screen_on(std::slice::from_ref(&monitor), side).expect("the screen just found");
    let (width, height) = (rect.width as u32, rect.height as u32);
    let mut config = InputConfig::new(monitor.name.clone());
    config.target = target.clone();
    config.keymap = (!keymap.is_empty()).then_some(keymap);
    let sink = Box::new(|event| {
        if let InputEvent::Error(e) = event {
            tracing::warn!(error = %e, "input");
        }
    });
    let input = report_setup(
        &mut writer,
        shutdown.as_mut(),
        Input::start(config, sink).context("start the virtual keyboard and pointer"),
    )
    .await?;
    input.send(InputCmd::SetExtent { width, height })?;
    tracing::info!(output = %monitor.name, width, height, side = side.name(), "controlled from that side");
    // The client works out the extent from these, so a rotated screen
    // names its size as it stands, the way `SetExtent` has it.
    let (mode_width, mode_height) = if monitor.transform % 2 == 1 {
        (monitor.height, monitor.width)
    } else {
        (monitor.width, monitor.height)
    };
    writer
        .write_msg(&ServerMsg::HelloAck {
            version: PROTOCOL_VERSION,
            session: SessionInfo {
                headless: false,
                output: monitor.name.clone(),
            },
            outputs: vec![ProtoOutput {
                name: monitor.name.clone(),
                width: mode_width,
                height: mode_height,
                scale_milli: (monitor.scale * 1000.0).round() as u32,
            }],
            features: vec![FEATURE_KEYBOARD_LOCKS.into()],
        })
        .await?;
    let (clip_ev_tx, mut clip_ev_rx) = mpsc::unbounded_channel::<ClipboardEvent>();
    let compositor = Clipboard::start(
        target,
        Box::new(move |ev| {
            let _ = clip_ev_tx.send(ev);
        }),
    )
    .map_err(|e| tracing::warn!(error = %e, "clipboard bridge unavailable"))
    .ok()
    .map(Rc::new);
    // What was copied here before the control started stays here: the
    // client's own clipboard is not to be replaced by connecting.
    while clip_ev_rx.try_recv().is_ok() {}
    let (clip_out_tx, mut clip_out_rx) = outbound_channel();
    let (report_tx, cancel_rx) = notify::start();
    let jobs = Jobs::new(move |id, progress| {
        let _ = report_tx.send((id, progress));
    });
    notify::forward_cancels(cancel_rx, jobs.clone());
    let bridge = Bridge::new(
        Transfers::new(clip_out_tx, clipboard::Side::Server),
        jobs,
        compositor,
    );
    let mut msg_rx = spawn_reader(reader);
    let mut clip_open = true;
    let mut heard = Instant::now();
    loop {
        let msg = tokio::select! {
            msg = unless_silent(heard, msg_rx.recv()) => msg?,
            () = &mut shutdown => {
                end_by_host(&mut writer).await;
                break;
            }
            out = clip_out_rx.recv() => {
                if let Some((msg, payload)) = out {
                    let msg = ServerMsg::from(msg);
                    // A client that takes nothing is as gone as a silent one.
                    let written = async {
                        if payload.is_empty() {
                            writer.write_msg(&msg).await
                        } else {
                            writer.write_msg_with_payloads(&msg, &[&payload]).await
                        }
                    };
                    unless_silent(Instant::now(), written).await??;
                }
                continue;
            }
            // Disarmed once the sender is gone, or a closed channel would
            // keep this arm always ready.
            ev = clip_ev_rx.recv(), if clip_open => {
                match ev {
                    Some(ev) => bridge.on_compositor_event(ev),
                    None => clip_open = false,
                }
                continue;
            }
        };
        heard = Instant::now();
        let msg = match msg {
            Some(Inbound::Msg(msg)) => msg,
            Some(Inbound::Clipboard(msg, payload)) => {
                bridge.on_peer_msg(msg, payload);
                continue;
            }
            None => break,
        };
        let cmd = match msg {
            ClientMsg::Key { keycode, pressed } => InputCmd::Key {
                code: keycode,
                pressed,
            },
            ClientMsg::PointerMotion { x, y } => InputCmd::Motion { x, y },
            ClientMsg::PointerButton { button, pressed } => InputCmd::Button { button, pressed },
            ClientMsg::PointerAxis {
                axis,
                value,
                discrete,
                stop,
            } => InputCmd::Axis {
                axis: match axis {
                    gliff_proto::Axis::Vertical => InAxis::Vertical,
                    gliff_proto::Axis::Horizontal => InAxis::Horizontal,
                },
                value,
                discrete,
                stop,
            },
            ClientMsg::Keymap { keymap } if !keymap.is_empty() => InputCmd::SetKeymap(keymap),
            ClientMsg::KeyboardLocks { layout, locked } => {
                InputCmd::SetKeyboardLocks { layout, locked }
            }
            ClientMsg::Ping { t } => {
                let pong = ServerMsg::Pong {
                    t,
                    server_now_ms: now_ms(),
                };
                answer(&mut writer, &pong).await?;
                continue;
            }
            ClientMsg::Bye => break,
            _ => continue,
        };
        input
            .send(cmd)
            .context("the virtual keyboard and pointer stopped")?;
    }
    // Dropping the input releases every key and button still held.
    Ok(())
}

/// What `read` gives, or an error once the client has been silent for
/// [`CLIENT_SILENCE`] since `heard`.
async fn unless_silent<T>(heard: Instant, read: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout_at(heard + CLIENT_SILENCE, read)
        .await
        .context("the client stopped answering")
}

/// Write `msg`. A client that takes nothing for [`CLIENT_SILENCE`] is as gone
/// as a silent one, and must not keep its keys and buttons held.
async fn answer<W: AsyncWrite + Unpin>(writer: &mut Framed<W>, msg: &ServerMsg) -> Result<()> {
    unless_silent(Instant::now(), writer.write_msg(msg)).await??;
    Ok(())
}

/// Tell the client that this machine ended the control.
async fn end_by_host<W: AsyncWrite + Unpin>(writer: &mut Framed<W>) {
    tracing::info!("control ended by signal");
    let _ = tokio::time::timeout(END_NOTICE_TIMEOUT, writer.write_msg(&ended_by_host())).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_given_up_and_a_late_message_is_not_lost() {
        let heard = Instant::now();
        let silent = unless_silent(heard, std::future::pending::<()>()).await;
        assert!(silent.is_err());
        assert_eq!(heard.elapsed(), CLIENT_SILENCE);
        // What had arrived by the time this looks still counts.
        assert_eq!(unless_silent(heard, async { 7 }).await.unwrap(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_takes_no_answers_is_given_up() {
        let (ours, _theirs) = tokio::io::duplex(1);
        let mut writer = Framed::new(ours);
        let started = Instant::now();
        let pong = ServerMsg::Pong {
            t: 1,
            server_now_ms: 2,
        };
        assert!(answer(&mut writer, &pong).await.is_err());
        assert_eq!(started.elapsed(), CLIENT_SILENCE);
    }
}
