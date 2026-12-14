//! Pure-Rust silence gate so an idle desktop sends zero audio packets.

/// Peak sample amplitude below ~-80 dBFS counts as silent.
const SILENCE_THRESHOLD: f32 = 1e-4;
/// Wait 500 ms (50 x 10 ms frames) of continuous quiet before declaring silence,
/// so natural pauses between words or quiet tails are never clipped.
const HANGOVER_FRAMES: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAction {
    /// Encode and send this frame.
    Encode,
    /// Transitioned to silent: emit one 0-byte silence marker and stop sending.
    EmitSilenceMarker,
    /// Still silent: send nothing.
    Skip,
}

#[derive(Debug, Default)]
pub struct SilenceGate {
    active: bool,
    quiet_frames: u32,
}

impl SilenceGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn classify(&mut self, pcm: &[f32]) -> GateAction {
        let audible = pcm.iter().any(|&s| s.abs() >= SILENCE_THRESHOLD);
        if audible {
            self.active = true;
            self.quiet_frames = 0;
            return GateAction::Encode;
        }
        if !self.active {
            return GateAction::Skip;
        }
        self.quiet_frames += 1;
        if self.quiet_frames >= HANGOVER_FRAMES {
            self.active = false;
            self.quiet_frames = 0;
            GateAction::EmitSilenceMarker
        } else {
            GateAction::Encode
        }
    }

    /// Called when PipeWire suspends the stream or streaming is paused: if we
    /// were actively sending audio, emit a single silence marker and go idle.
    pub fn on_inactive(&mut self) -> bool {
        self.quiet_frames = 0;
        std::mem::replace(&mut self.active, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_silent_and_skips_until_audible() {
        let mut gate = SilenceGate::new();
        let silent = [0.0f32; 16];
        for _ in 0..50 {
            assert_eq!(gate.classify(&silent), GateAction::Skip);
        }
        assert!(!gate.on_inactive());
    }

    #[test]
    fn encodes_through_hangover_then_emits_one_silence_marker() {
        let mut gate = SilenceGate::new();
        let loud = [0.25f32; 16];
        let silent = [0.0f32; 16];
        assert_eq!(gate.classify(&loud), GateAction::Encode);
        for _ in 0..(HANGOVER_FRAMES - 1) {
            assert_eq!(gate.classify(&silent), GateAction::Encode);
        }
        assert_eq!(gate.classify(&silent), GateAction::EmitSilenceMarker);
        for _ in 0..10 {
            assert_eq!(gate.classify(&silent), GateAction::Skip);
        }
        assert_eq!(gate.classify(&loud), GateAction::Encode);
    }

    #[test]
    fn inactive_emits_marker_only_when_previously_active() {
        let mut gate = SilenceGate::new();
        assert_eq!(gate.classify(&[0.5f32; 4]), GateAction::Encode);
        assert!(gate.on_inactive());
        assert!(!gate.on_inactive());
        assert_eq!(gate.classify(&[0.0f32; 4]), GateAction::Skip);
    }
}
