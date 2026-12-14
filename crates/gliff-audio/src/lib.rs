//! PipeWire + Opus desktop audio capture and playback for gliff.
//!
//! All FFI to `libpipewire-0.3` and `libopus` is isolated in this crate
//! (`pw.c` and `opus.rs`) so callers stay free of `unsafe` and the workspace
//! builds without `clang` or `bindgen`.

pub mod jitter;
pub mod opus;
pub mod silence;

use std::ffi::{c_char, c_int, c_void, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use jitter::JitterBuffer;
use opus::{OpusDecoder, OpusEncoder};
use silence::{GateAction, SilenceGate};

/// Fixed audio format: 48 kHz stereo, 10 ms frames (aligned with PipeWire's
/// requested 480-sample quantum for tight lip-sync without delaying video).
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u8 = 2;
pub const FRAME_SAMPLES: u16 = 480;
const FRAME_FLOATS: usize = FRAME_SAMPLES as usize * CHANNELS as usize;
const MAX_OPUS_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("pipewire unavailable")]
    PipeWireUnavailable,
    #[error("opus error: {0}")]
    Opus(String),
    #[error("invalid PCM frame size: got {got} floats, expected {expected}")]
    InvalidFrameSize { got: usize, expected: usize },
}

pub type Result<T> = std::result::Result<T, Error>;

/// How server-side audio capture attached to PipeWire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Virtual `Audio/Sink` set as transient `default.audio.sink`; remote
    /// speakers are muted and restore automatically when the stream closes.
    VirtualSink,
    /// Passive monitor on the existing default sink; remote speakers stay
    /// audible. Used automatically when virtual-sink routing is unavailable.
    PassiveMonitor,
}

/// One encoded audio frame ready for the wire (`data` empty = silence marker).
#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub seq: u32,
    pub pts_us: u64,
    pub data: Vec<u8>,
}

/// Result of probing the local PipeWire daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeInfo {
    /// Random per-daemon identifier from `pw_core_info.cookie`, used to detect
    /// client and server sharing the same PipeWire daemon on localhost.
    pub cookie: u32,
    /// True when WirePlumber's `"default"` metadata object is present, which
    /// enables crash-safe virtual-sink speaker muting.
    pub has_default_metadata: bool,
}

#[repr(C)]
struct GliffProbeResult {
    ok: c_int,
    cookie: u32,
    has_default_metadata: c_int,
}

#[repr(C)]
struct GliffPwCapture {
    _private: [u8; 0],
}

#[repr(C)]
struct GliffPwPlayback {
    _private: [u8; 0],
}

type CaptureCb = unsafe extern "C" fn(*mut c_void, *const f32, usize);
type PlaybackCb = unsafe extern "C" fn(*mut c_void, *mut f32, usize);

extern "C" {
    fn gliff_pw_probe() -> GliffProbeResult;

    fn gliff_pw_capture_start(
        prefer_virtual: c_int,
        cb: CaptureCb,
        userdata: *mut c_void,
        out_mode: *mut c_int,
    ) -> *mut GliffPwCapture;
    fn gliff_pw_capture_set_streaming(c: *mut GliffPwCapture, enabled: c_int);
    fn gliff_pw_capture_stop(c: *mut GliffPwCapture);

    fn gliff_pw_playback_start(
        media_name: *const c_char,
        cb: PlaybackCb,
        userdata: *mut c_void,
    ) -> *mut GliffPwPlayback;
    fn gliff_pw_playback_set_active(p: *mut GliffPwPlayback, active: c_int);
    fn gliff_pw_playback_set_rate(p: *mut GliffPwPlayback, rate: f32);
    fn gliff_pw_playback_stop(p: *mut GliffPwPlayback);
}

/// Probe PipeWire connectivity, daemon cookie, and `"default"` metadata.
pub fn probe() -> Result<ProbeInfo> {
    // SAFETY: `gliff_pw_probe` takes no pointers and cleans up its own loop.
    let res = unsafe { gliff_pw_probe() };
    if res.ok == 0 {
        return Err(Error::PipeWireUnavailable);
    }
    Ok(ProbeInfo {
        cookie: res.cookie,
        has_default_metadata: res.has_default_metadata != 0,
    })
}

/// Read the local PipeWire daemon cookie, or `None` if PipeWire is unreachable.
pub fn daemon_cookie() -> Option<u32> {
    probe().ok().map(|p| p.cookie)
}

// ---------------------------------------------------------------------------
// Server Capture
// ---------------------------------------------------------------------------

struct CaptureState {
    encoder: OpusEncoder,
    gate: SilenceGate,
    pcm: Vec<f32>,
    encoded: Vec<u8>,
    seq: u32,
    pts_us: u64,
    pending_bitrate: Arc<AtomicI32>,
    pending_reset: Arc<AtomicBool>,
    emit: Box<dyn FnMut(AudioPacket) + Send>,
}

impl CaptureState {
    fn on_samples(&mut self, samples: &[f32]) {
        if self.pending_reset.swap(false, Ordering::AcqRel) {
            self.pcm.clear();
            let _ = self.encoder.reset();
            let _ = self.gate.on_inactive();
        }
        let bps = self.pending_bitrate.swap(0, Ordering::AcqRel);
        if bps > 0 {
            if let Err(e) = self.encoder.set_bitrate(bps) {
                tracing::warn!(bps, error = %e, "could not update audio bitrate");
            }
        }
        self.pcm.extend_from_slice(samples);
        while self.pcm.len() >= FRAME_FLOATS {
            let action = self.gate.classify(&self.pcm[..FRAME_FLOATS]);
            match action {
                GateAction::Encode => match self
                    .encoder
                    .encode(&self.pcm[..FRAME_FLOATS], &mut self.encoded)
                {
                    Ok(n) => {
                        self.seq = self.seq.wrapping_add(1);
                        let pkt = AudioPacket {
                            seq: self.seq,
                            pts_us: self.pts_us,
                            data: self.encoded[..n].to_vec(),
                        };
                        (self.emit)(pkt);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "opus encode failed");
                    }
                },
                GateAction::EmitSilenceMarker => {
                    self.seq = self.seq.wrapping_add(1);
                    (self.emit)(AudioPacket {
                        seq: self.seq,
                        pts_us: self.pts_us,
                        data: Vec::new(),
                    });
                }
                GateAction::Skip => {}
            }
            self.pts_us = self.pts_us.wrapping_add(10_000);
            self.pcm.drain(..FRAME_FLOATS);
        }
    }

    fn on_suspended(&mut self) {
        self.pcm.clear();
        if self.gate.on_inactive() {
            self.seq = self.seq.wrapping_add(1);
            (self.emit)(AudioPacket {
                seq: self.seq,
                pts_us: self.pts_us,
                data: Vec::new(),
            });
        }
    }
}

unsafe extern "C" fn capture_trampoline(
    userdata: *mut c_void,
    samples: *const f32,
    n_frames: usize,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `userdata` is a live `CaptureState` owned by `Capture` until
        // `gliff_pw_capture_stop` joins the PipeWire thread loop. PipeWire runs
        // stream callbacks sequentially on its loop thread.
        let state = unsafe { &mut *(userdata as *mut CaptureState) };
        if samples.is_null() || n_frames == 0 {
            state.on_suspended();
            return;
        }
        // SAFETY: `pw.c` passes `n_frames` aligned interleaved stereo floats.
        let slice = unsafe { std::slice::from_raw_parts(samples, n_frames * CHANNELS as usize) };
        state.on_samples(slice);
    }));
}

/// Captures desktop audio from PipeWire on its own thread and emits 20 ms
/// Opus frames through the callback supplied to [`Capture::start`].
pub struct Capture {
    raw: *mut GliffPwCapture,
    state: *mut CaptureState,
    mode: CaptureMode,
    pending_bitrate: Arc<AtomicI32>,
    pending_reset: Arc<AtomicBool>,
}

// SAFETY: `Capture` owns its PipeWire thread-loop handle and synchronizes all
// control calls through `pw_thread_loop_lock` or atomics.
unsafe impl Send for Capture {}

impl Capture {
    /// Start capturing desktop audio. Tries a virtual `Audio/Sink` first (which
    /// mutes remote speakers and restores them automatically on exit) and falls
    /// back to passive default-sink monitor capture if virtual-sink routing is
    /// unavailable.
    pub fn start(emit: impl FnMut(AudioPacket) + Send + 'static) -> Result<Self> {
        Self::start_with_preference(true, emit)
    }

    pub fn start_with_preference(
        prefer_virtual: bool,
        emit: impl FnMut(AudioPacket) + Send + 'static,
    ) -> Result<Self> {
        let encoder = OpusEncoder::new()?;
        let pending_bitrate = Arc::new(AtomicI32::new(0));
        let pending_reset = Arc::new(AtomicBool::new(false));
        let state = Box::into_raw(Box::new(CaptureState {
            encoder,
            gate: SilenceGate::new(),
            pcm: Vec::with_capacity(FRAME_FLOATS * 2),
            encoded: vec![0u8; MAX_OPUS_BYTES],
            seq: 0,
            pts_us: 0,
            pending_bitrate: pending_bitrate.clone(),
            pending_reset: pending_reset.clone(),
            emit: Box::new(emit),
        }));

        let mut mode_raw: c_int = 0;
        // SAFETY: `state` stays valid until `gliff_pw_capture_stop` returns
        // (or immediately below on startup failure).
        let raw = unsafe {
            gliff_pw_capture_start(
                c_int::from(prefer_virtual),
                capture_trampoline,
                state as *mut c_void,
                &mut mode_raw,
            )
        };
        if raw.is_null() {
            // SAFETY: PipeWire never started; reclaim `state`.
            unsafe { drop(Box::from_raw(state)) };
            return Err(Error::PipeWireUnavailable);
        }
        let mode = match mode_raw {
            1 => CaptureMode::VirtualSink,
            _ => CaptureMode::PassiveMonitor,
        };
        Ok(Self {
            raw,
            state,
            mode,
            pending_bitrate,
            pending_reset,
        })
    }

    pub fn mode(&self) -> CaptureMode {
        self.mode
    }

    /// Enable or pause encoding/sending. In virtual-sink mode the sink stays
    /// attached so remote speakers remain muted; in passive-monitor mode the
    /// stream itself is paused.
    pub fn set_streaming(&self, enabled: bool) {
        if enabled {
            self.pending_reset.store(true, Ordering::Release);
        }
        // SAFETY: `self.raw` is a live capture handle; `pw.c` synchronizes it.
        unsafe { gliff_pw_capture_set_streaming(self.raw, c_int::from(enabled)) };
    }

    /// Adjust the Opus encoder's target bitrate (applied lock-free on the next frame).
    pub fn set_bitrate(&self, bps: i32) {
        self.pending_bitrate.store(bps, Ordering::Release);
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: `gliff_pw_capture_stop` destroys all PipeWire objects and
        // joins the thread loop before returning, so no callback can touch
        // `self.state` afterward.
        unsafe {
            gliff_pw_capture_stop(self.raw);
            drop(Box::from_raw(self.state));
        }
    }
}

// ---------------------------------------------------------------------------
// Client Playback
// ---------------------------------------------------------------------------

enum PlayCmd {
    Packet { gen: u64, seq: u32, data: Vec<u8> },
    Silence { gen: u64, seq: u32 },
    Stop,
}

struct LockedPlayback {
    jitter: JitterBuffer,
    generation: u64,
}

impl LockedPlayback {
    fn clear(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.jitter.clear();
        self.generation
    }

    fn push_pcm_if_current(&mut self, gen: u64, seq: u32, pcm: &[f32]) -> Option<bool> {
        if self.generation != gen {
            return None;
        }
        Some(self.jitter.push_pcm(seq, pcm))
    }

    fn push_plc_if_current(&mut self, gen: u64, pcm: &[f32]) -> bool {
        if self.generation != gen {
            return false;
        }
        self.jitter.push_plc(pcm);
        true
    }

    fn push_silence_if_current(&mut self, gen: u64, seq: u32) -> bool {
        if self.generation != gen {
            return false;
        }
        self.jitter.push_silence(seq);
        true
    }
}

struct SharedPlayback {
    state: Mutex<LockedPlayback>,
    /// Lock-free mirror of `state.generation` (always updated under `state`
    /// lock) so `Playback::push` can stamp packets without locking.
    generation: AtomicU64,
    /// Set by the RT callback or `clear()` when the stream should pause;
    /// applied by the decode thread (never from RT).
    want_pause: AtomicBool,
    /// Encoded `f32::to_bits` when the RT callback wants a rate nudge (0 = none).
    want_rate: AtomicU32,
}

/// Owns the PipeWire playback stream handle and the `Arc::into_raw` reference
/// handed to its C callback. Dropping it stops the PipeWire thread loop first
/// and then releases the `Arc`, preventing leaks on thread-spawn failure or
/// early exit.
struct PlayHandle {
    raw: *mut GliffPwPlayback,
    shared_ptr: *const SharedPlayback,
}

// SAFETY: All calls on `GliffPwPlayback` are synchronized via
// `pw_thread_loop_lock`, and `shared_ptr` points to a `Sync` `SharedPlayback`
// owned by this handle until `Drop`.
unsafe impl Send for PlayHandle {}

impl Drop for PlayHandle {
    fn drop(&mut self) {
        // SAFETY: `gliff_pw_playback_stop` destroys the stream and joins its
        // PipeWire thread loop before we balance `Arc::into_raw`.
        unsafe {
            gliff_pw_playback_stop(self.raw);
            drop(Arc::from_raw(self.shared_ptr));
        }
    }
}

unsafe extern "C" fn playback_trampoline(
    userdata: *mut c_void,
    samples: *mut f32,
    n_frames: usize,
) {
    if samples.is_null() || n_frames == 0 {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `userdata` is an `Arc<SharedPlayback>` raw pointer kept alive
        // by `PlayHandle` until `gliff_pw_playback_stop` joins the thread loop.
        let shared = unsafe { &*(userdata as *const SharedPlayback) };
        // SAFETY: `pw.c` grants writable access to `n_frames * CHANNELS` aligned floats.
        let out = unsafe { std::slice::from_raw_parts_mut(samples, n_frames * CHANNELS as usize) };
        let outcome = match shared.state.lock() {
            Ok(mut st) => st.jitter.pull(out),
            Err(poisoned) => poisoned.into_inner().jitter.pull(out),
        };
        if !outcome.keep_active {
            shared.want_pause.store(true, Ordering::Release);
        }
        if let Some(rate) = outcome.rate {
            shared.want_rate.store(rate.to_bits(), Ordering::Release);
        }
    }));
}

/// Decodes Opus packets on a dedicated OS thread and plays them through a
/// PipeWire playback stream. Pushing packets is non-blocking so the client's
/// video decode loop never stalls on audio.
pub struct Playback {
    tx: SyncSender<PlayCmd>,
    shared: Arc<SharedPlayback>,
    thread: Option<JoinHandle<()>>,
}

impl Playback {
    pub fn start(media_name: &str) -> Result<Self> {
        let mut decoder = OpusDecoder::new()?;
        let shared = Arc::new(SharedPlayback {
            state: Mutex::new(LockedPlayback {
                jitter: JitterBuffer::new(),
                generation: 0,
            }),
            generation: AtomicU64::new(0),
            want_pause: AtomicBool::new(false),
            want_rate: AtomicU32::new(0),
        });
        let label = CString::new(media_name.replace('\0', " "))
            .unwrap_or_else(|_| CString::new("Gliff").unwrap());

        let shared_ptr = Arc::into_raw(shared.clone());
        // SAFETY: `shared_ptr` remains valid until `PlayHandle::drop` joins
        // the PipeWire thread loop (or immediately below on startup failure).
        let raw = unsafe {
            gliff_pw_playback_start(
                label.as_ptr(),
                playback_trampoline,
                shared_ptr as *mut c_void,
            )
        };
        if raw.is_null() {
            // SAFETY: PipeWire never started; balance `Arc::into_raw`.
            unsafe { drop(Arc::from_raw(shared_ptr)) };
            return Err(Error::PipeWireUnavailable);
        }

        // `PlayHandle` owns cleanup for both `raw` and `shared_ptr`, so even
        // if spawning the decode thread fails below, neither resource leaks.
        let handle = PlayHandle { raw, shared_ptr };
        let worker_shared = shared.clone();
        let (tx, rx) = mpsc::sync_channel::<PlayCmd>(24);
        let thread = std::thread::Builder::new()
            .name("gliff-audio-dec".into())
            .spawn(move || {
                let handle = handle;
                let shared = worker_shared;
                let mut pcm = vec![0.0f32; FRAME_FLOATS];
                let mut active = false;
                let mut seen_gen = 0u64;
                loop {
                    let cmd = if active {
                        match rx.recv_timeout(Duration::from_millis(25)) {
                            Ok(c) => Some(c),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(c) => Some(c),
                            Err(_) => break,
                        }
                    };

                    let cur_gen = shared.generation.load(Ordering::Acquire);
                    if cur_gen != seen_gen {
                        seen_gen = cur_gen;
                        let _ = decoder.reset();
                        shared.want_rate.store(0, Ordering::Release);
                        if active {
                            // SAFETY: `handle.raw` is live until `handle` drops.
                            unsafe {
                                gliff_pw_playback_set_rate(handle.raw, 1.0);
                                gliff_pw_playback_set_active(handle.raw, 0);
                            }
                            active = false;
                        }
                    }

                    if let Some(cmd) = cmd {
                        match cmd {
                            PlayCmd::Packet { gen, seq, data } => {
                                if gen != seen_gen {
                                    continue;
                                }
                                let missing = {
                                    let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                                    if st.generation != gen {
                                        None
                                    } else {
                                        st.jitter.missing_before(seq)
                                    }
                                };
                                let Some(missing) = missing else {
                                    continue;
                                };
                                // Conceal up to MAX_PLC_FRAMES missing packets.
                                let mut stale = false;
                                for _ in 0..missing {
                                    if let Ok(n) = decoder.decode_plc(&mut pcm) {
                                        let mut st =
                                            shared.state.lock().unwrap_or_else(|e| e.into_inner());
                                        if !st
                                            .push_plc_if_current(gen, &pcm[..n * CHANNELS as usize])
                                        {
                                            stale = true;
                                            break;
                                        }
                                    }
                                }
                                if stale {
                                    continue;
                                }
                                match decoder.decode(&data, &mut pcm) {
                                    Ok(n) => {
                                        let activate = {
                                            let mut st = shared
                                                .state
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            st.push_pcm_if_current(
                                                gen,
                                                seq,
                                                &pcm[..n * CHANNELS as usize],
                                            )
                                        };
                                        let Some(activate) = activate else {
                                            continue;
                                        };
                                        if activate || !active {
                                            shared.want_pause.store(false, Ordering::Release);
                                            // SAFETY: `handle.raw` is live until `handle` drops.
                                            unsafe { gliff_pw_playback_set_active(handle.raw, 1) };
                                            // If `clear()` raced with activation, immediately pause
                                            // again so stale work never leaves PipeWire running.
                                            if shared.generation.load(Ordering::Acquire) != gen {
                                                // SAFETY: `handle.raw` is live until `handle` drops.
                                                unsafe {
                                                    gliff_pw_playback_set_active(handle.raw, 0);
                                                }
                                                active = false;
                                            } else {
                                                active = true;
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, "opus decode failed");
                                    }
                                }
                            }
                            PlayCmd::Silence { gen, seq } => {
                                if gen != seen_gen {
                                    continue;
                                }
                                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.push_silence_if_current(gen, seq);
                            }
                            PlayCmd::Stop => break,
                        }
                    }

                    // Apply RT-requested pause or clock-drift rate adjustment off the RT thread.
                    if shared.want_pause.swap(false, Ordering::AcqRel) && active {
                        let is_idle = shared
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .jitter
                            .is_idle();
                        if is_idle {
                            // SAFETY: `handle.raw` is live until `handle` drops.
                            unsafe { gliff_pw_playback_set_active(handle.raw, 0) };
                            active = false;
                        }
                    }
                    let rate_bits = shared.want_rate.swap(0, Ordering::AcqRel);
                    if rate_bits != 0 {
                        let rate = f32::from_bits(rate_bits);
                        // SAFETY: `handle.raw` is live until `handle` drops.
                        unsafe { gliff_pw_playback_set_rate(handle.raw, rate) };
                    }
                }
                drop(handle);
            })
            .map_err(|_| Error::PipeWireUnavailable)?;

        Ok(Self {
            tx,
            shared,
            thread: Some(thread),
        })
    }

    /// Queue one coded Opus packet (or empty silence marker) without blocking.
    pub fn push(&self, seq: u32, data: Vec<u8>) {
        let gen = self.shared.generation.load(Ordering::Acquire);
        let cmd = if data.is_empty() {
            PlayCmd::Silence { gen, seq }
        } else {
            PlayCmd::Packet { gen, seq, data }
        };
        let _ = self.tx.try_send(cmd);
    }

    /// Pause playback and discard buffered samples immediately (lossless even
    /// when the decode channel is full).
    pub fn clear(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let next = st.clear();
        self.shared.generation.store(next, Ordering::Release);
        self.shared.want_pause.store(true, Ordering::Release);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.tx.send(PlayCmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod playback_state_tests {
    use super::*;

    #[test]
    fn clear_rejects_stale_generation_under_lock() {
        let mut st = LockedPlayback {
            jitter: JitterBuffer::new(),
            generation: 0,
        };
        let pcm = vec![0.5f32; FRAME_FLOATS];
        assert_eq!(st.push_pcm_if_current(0, 1, &pcm), Some(true));
        let next = st.clear();
        assert_eq!(next, 1);
        assert!(st.jitter.is_idle());
        // A stale packet decoded before `clear()` cannot re-enter the buffer.
        assert_eq!(st.push_pcm_if_current(0, 2, &pcm), None);
        assert!(!st.push_plc_if_current(0, &pcm));
        assert!(!st.push_silence_if_current(0, 3));
        assert!(st.jitter.is_idle());
        // Fresh packets for the new generation proceed normally.
        assert_eq!(st.push_pcm_if_current(next, 4, &pcm), Some(true));
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use std::process::Command;

    static LIVE_LOCK: Mutex<()> = Mutex::new(());

    fn default_meta(key: &str) -> String {
        let out = Command::new("pw-metadata")
            .args(["-n", "default", "0", key])
            .output()
            .expect("pw-metadata");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Exercises the real PipeWire + WirePlumber virtual sink, verifies remote
    /// default sink redirection without touching `default.configured.audio.sink`,
    /// verifies Opus packets arrive when a stream plays into the default sink,
    /// and verifies automatic restoration when Capture is dropped.
    #[test]
    #[ignore = "uses the live PipeWire session"]
    fn virtual_sink_redirects_captures_and_restores() {
        let _guard = LIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let configured_before = default_meta("default.configured.audio.sink");
        let active_before = default_meta("default.audio.sink");

        let (tx, rx) = mpsc::channel::<AudioPacket>();
        let cap = Capture::start(move |pkt| {
            let _ = tx.send(pkt);
        })
        .expect("start capture");
        assert_eq!(cap.mode(), CaptureMode::VirtualSink);

        // Give WirePlumber a moment to finish any rescan and verify our sink won.
        std::thread::sleep(Duration::from_millis(200));
        let active_during = default_meta("default.audio.sink");
        let configured_during = default_meta("default.configured.audio.sink");
        assert!(
            active_during.contains("gliff-audio-"),
            "expected gliff-audio virtual sink to be default.audio.sink, got: {active_during}"
        );
        assert_eq!(
            configured_before, configured_during,
            "default.configured.audio.sink must never be mutated"
        );

        // Play a short 440 Hz tone through our own Playback stream (which connects
        // to the default sink = gliff-audio virtual sink) and confirm real Opus
        // packets arrive on the capture channel!
        let play = Playback::start("Gliff Self-Test").expect("start playback");
        let mut enc = OpusEncoder::new().unwrap();
        let mut pcm = vec![0.0f32; FRAME_FLOATS];
        let mut pkt_buf = [0u8; MAX_OPUS_BYTES];
        let step = 2.0 * std::f32::consts::PI * 440.0 / SAMPLE_RATE as f32;
        let mut phase = 0.0f32;
        for seq in 1..=50u32 {
            for frame in pcm.chunks_exact_mut(CHANNELS as usize) {
                let s = 0.25 * phase.sin();
                frame[0] = s;
                frame[1] = s;
                phase = (phase + step) % (2.0 * std::f32::consts::PI);
            }
            let n = enc.encode(&pcm, &mut pkt_buf).unwrap();
            play.push(seq, pkt_buf[..n].to_vec());
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut received_packets = 0usize;
        let mut received_bytes = 0usize;
        while let Ok(pkt) = rx.try_recv() {
            if !pkt.data.is_empty() {
                received_packets += 1;
                received_bytes += pkt.data.len();
            }
        }
        assert!(
            received_packets >= 5,
            "expected captured Opus packets from virtual sink, got {received_packets} ({received_bytes} B)"
        );

        // Drop playback and capture; WirePlumber must restore default.audio.sink.
        drop(play);
        drop(cap);
        std::thread::sleep(Duration::from_millis(300));
        let active_after = default_meta("default.audio.sink");
        let configured_after = default_meta("default.configured.audio.sink");
        assert_eq!(
            active_before, active_after,
            "default.audio.sink did not restore after drop"
        );
        assert_eq!(configured_before, configured_after);
    }

    #[test]
    #[ignore = "uses the live PipeWire session"]
    fn passive_monitor_fallback_starts_and_stops_cleanly() {
        let _guard = LIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let active_before = default_meta("default.audio.sink");
        let cap = Capture::start_with_preference(false, |_| {}).expect("start passive monitor");
        assert_eq!(cap.mode(), CaptureMode::PassiveMonitor);
        assert_eq!(active_before, default_meta("default.audio.sink"));
        cap.set_streaming(false);
        cap.set_streaming(true);
        drop(cap);
        assert_eq!(active_before, default_meta("default.audio.sink"));
    }
}
