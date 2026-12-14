//! Safe wrappers around `libopus` for low-delay 48 kHz stereo audio.

use std::ffi::{c_char, c_int, CStr};
use std::ptr::NonNull;

use crate::{Error, Result, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE};

/// `OPUS_APPLICATION_RESTRICTED_LOWDELAY` from `opus_defines.h`.
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;

/// Default VBR target bitrate: transparent for desktop audio, speech and music.
pub const DEFAULT_BITRATE_BPS: i32 = 96_000;
/// Lower bitrate when the link's video rate controller drops below 1 Mbit/s.
pub const LOW_BITRATE_BPS: i32 = 48_000;
/// Encoder complexity (0..=10); 5 halves CPU cost with negligible quality loss.
const DEFAULT_COMPLEXITY: i32 = 5;

#[repr(C)]
struct OpusEncoderRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct OpusDecoderRaw {
    _private: [u8; 0],
}

extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut OpusEncoderRaw;
    fn opus_encoder_destroy(st: *mut OpusEncoderRaw);
    fn opus_encode_float(
        st: *mut OpusEncoderRaw,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut u8,
        max_data_bytes: i32,
    ) -> i32;

    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoderRaw;
    fn opus_decoder_destroy(st: *mut OpusDecoderRaw);
    fn opus_decode_float(
        st: *mut OpusDecoderRaw,
        data: *const u8,
        len: i32,
        pcm: *mut f32,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;

    fn opus_strerror(error: c_int) -> *const c_char;

    fn gliff_opus_encoder_set_bitrate(enc: *mut OpusEncoderRaw, bps: i32) -> c_int;
    fn gliff_opus_encoder_set_complexity(enc: *mut OpusEncoderRaw, complexity: i32) -> c_int;
    fn gliff_opus_encoder_reset(enc: *mut OpusEncoderRaw) -> c_int;
    fn gliff_opus_decoder_reset(dec: *mut OpusDecoderRaw) -> c_int;
}

fn opus_err(code: c_int) -> Error {
    // SAFETY: `opus_strerror` always returns a valid static NUL-terminated string.
    let msg = unsafe { CStr::from_ptr(opus_strerror(code)) }
        .to_string_lossy()
        .into_owned();
    Error::Opus(msg)
}

/// Low-delay 48 kHz stereo Opus encoder.
pub struct OpusEncoder {
    raw: NonNull<OpusEncoderRaw>,
}

// SAFETY: `OpusEncoder` has exclusive ownership of its `OpusEncoderRaw` state
// and exposes no interior mutability across threads.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn new() -> Result<Self> {
        let mut err: c_int = 0;
        // SAFETY: Valid sample rate, channels, application, and out-pointer.
        let ptr = unsafe {
            opus_encoder_create(
                SAMPLE_RATE as i32,
                CHANNELS as c_int,
                OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            )
        };
        if err != 0 {
            return Err(opus_err(err));
        }
        let raw = NonNull::new(ptr).ok_or_else(|| Error::Opus("null encoder".into()))?;
        let mut enc = Self { raw };
        enc.set_bitrate(DEFAULT_BITRATE_BPS)?;
        // SAFETY: `self.raw` is a live encoder created above.
        let rc = unsafe { gliff_opus_encoder_set_complexity(enc.raw.as_ptr(), DEFAULT_COMPLEXITY) };
        if rc != 0 {
            return Err(opus_err(rc));
        }
        Ok(enc)
    }

    pub fn set_bitrate(&mut self, bps: i32) -> Result<()> {
        // SAFETY: `self.raw` is a live encoder.
        let rc = unsafe { gliff_opus_encoder_set_bitrate(self.raw.as_ptr(), bps) };
        if rc != 0 {
            return Err(opus_err(rc));
        }
        Ok(())
    }

    pub fn reset(&mut self) -> Result<()> {
        // SAFETY: `self.raw` is a live encoder.
        let rc = unsafe { gliff_opus_encoder_reset(self.raw.as_ptr()) };
        if rc != 0 {
            return Err(opus_err(rc));
        }
        Ok(())
    }

    /// Encode one interleaved stereo 20 ms frame (`FRAME_SAMPLES * CHANNELS` floats).
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize> {
        let expected = FRAME_SAMPLES as usize * CHANNELS as usize;
        if pcm.len() != expected {
            return Err(Error::InvalidFrameSize {
                got: pcm.len(),
                expected,
            });
        }
        // SAFETY: `pcm` has `FRAME_SAMPLES * CHANNELS` floats and `out` has
        // `out.len()` writable bytes.
        let n = unsafe {
            opus_encode_float(
                self.raw.as_ptr(),
                pcm.as_ptr(),
                FRAME_SAMPLES as c_int,
                out.as_mut_ptr(),
                out.len().min(i32::MAX as usize) as i32,
            )
        };
        if n < 0 {
            return Err(opus_err(n as c_int));
        }
        Ok(n as usize)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `opus_encoder_create` and is
        // destroyed exactly once here.
        unsafe { opus_encoder_destroy(self.raw.as_ptr()) };
    }
}

/// 48 kHz stereo Opus decoder with packet-loss concealment (PLC).
pub struct OpusDecoder {
    raw: NonNull<OpusDecoderRaw>,
}

// SAFETY: `OpusDecoder` owns its `OpusDecoderRaw` exclusively.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new() -> Result<Self> {
        let mut err: c_int = 0;
        // SAFETY: Valid sample rate, channels, and out-pointer.
        let ptr = unsafe { opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as c_int, &mut err) };
        if err != 0 {
            return Err(opus_err(err));
        }
        let raw = NonNull::new(ptr).ok_or_else(|| Error::Opus("null decoder".into()))?;
        Ok(Self { raw })
    }

    pub fn reset(&mut self) -> Result<()> {
        // SAFETY: `self.raw` is a live decoder.
        let rc = unsafe { gliff_opus_decoder_reset(self.raw.as_ptr()) };
        if rc != 0 {
            return Err(opus_err(rc));
        }
        Ok(())
    }

    /// Decode one Opus packet into interleaved stereo `pcm` (at least
    /// `FRAME_SAMPLES * CHANNELS` floats). Returns decoded frames per channel.
    pub fn decode(&mut self, packet: &[u8], pcm: &mut [f32]) -> Result<usize> {
        let max_frames = pcm.len() / CHANNELS as usize;
        // SAFETY: `packet` is readable for `packet.len()` bytes and `pcm` has
        // space for `max_frames * CHANNELS` floats.
        let n = unsafe {
            opus_decode_float(
                self.raw.as_ptr(),
                packet.as_ptr(),
                packet.len().min(i32::MAX as usize) as i32,
                pcm.as_mut_ptr(),
                max_frames.min(c_int::MAX as usize) as c_int,
                0,
            )
        };
        if n < 0 {
            return Err(opus_err(n));
        }
        Ok(n as usize)
    }

    /// Generate one 20 ms packet-loss concealment frame.
    pub fn decode_plc(&mut self, pcm: &mut [f32]) -> Result<usize> {
        let expected = FRAME_SAMPLES as usize * CHANNELS as usize;
        if pcm.len() < expected {
            return Err(Error::InvalidFrameSize {
                got: pcm.len(),
                expected,
            });
        }
        // SAFETY: Passing NULL/0 invokes Opus PLC for `FRAME_SAMPLES` frames
        // per channel; `pcm` holds at least `FRAME_SAMPLES * CHANNELS` floats.
        let n = unsafe {
            opus_decode_float(
                self.raw.as_ptr(),
                std::ptr::null(),
                0,
                pcm.as_mut_ptr(),
                FRAME_SAMPLES as c_int,
                0,
            )
        };
        if n < 0 {
            return Err(opus_err(n));
        }
        Ok(n as usize)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `opus_decoder_create` and is
        // destroyed exactly once here.
        unsafe { opus_decoder_destroy(self.raw.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_frame(phase: &mut f32, freq_hz: f32) -> Vec<f32> {
        let mut pcm = Vec::with_capacity(FRAME_SAMPLES as usize * CHANNELS as usize);
        let step = 2.0 * std::f32::consts::PI * freq_hz / SAMPLE_RATE as f32;
        for _ in 0..FRAME_SAMPLES {
            let s = 0.5 * phase.sin();
            pcm.push(s);
            pcm.push(s);
            *phase = (*phase + step) % (2.0 * std::f32::consts::PI);
        }
        pcm
    }

    #[test]
    fn opus_round_trips_stereo_sine_and_plc_and_bitrate_change() {
        let mut enc = OpusEncoder::new().unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let mut pkt = [0u8; 4096];
        let mut out = vec![0.0f32; FRAME_SAMPLES as usize * CHANNELS as usize];
        let mut phase = 0.0f32;

        // Warm up 3 frames so codec delay settles, then check energy survives.
        let mut last_energy = 0.0f32;
        for i in 0..6 {
            if i == 3 {
                enc.set_bitrate(LOW_BITRATE_BPS).unwrap();
            }
            let pcm = sine_frame(&mut phase, 440.0);
            let n = enc.encode(&pcm, &mut pkt).unwrap();
            assert!(n > 0 && n < 1000);
            let decoded = dec.decode(&pkt[..n], &mut out).unwrap();
            assert_eq!(decoded, FRAME_SAMPLES as usize);
            last_energy = out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32;
        }
        assert!(
            last_energy > 0.05,
            "decoded sine energy too low: {last_energy}"
        );

        // PLC produces a full frame without error.
        let plc = dec.decode_plc(&mut out).unwrap();
        assert_eq!(plc, FRAME_SAMPLES as usize);
        assert!(out.iter().all(|s| s.is_finite()));

        enc.reset().unwrap();
        dec.reset().unwrap();
    }
}
