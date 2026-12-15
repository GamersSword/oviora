//! PCM to Opus for the microphone (`chiaki_opus_encoder`, `opusencoder.c`): 48 kHz stereo int16 in
//! 10 ms blocks (480 frames), each encoded at the constant bitrate that makes every frame exactly
//! the 40 bytes the console's audio sender takes. Frames of another size are dropped as in C.
//!
//! The encoder runs where the samples are captured (not on the session task); its frames go to
//! the session as [`crate::RpInput::MicOpus`].

pub use oviora_proto::audio_sender::{
    MIC_FRAME_SAMPLES, MIC_OPUS_BITRATE, MIC_OPUS_FRAME_SIZE, MIC_SAMPLE_RATE,
};

/// Channels of the microphone stream (the installed app's `chiaki_audio_header_set(.., 2, 16,
/// 48000, 480)`).
pub const MIC_CHANNELS: usize = 2;
/// Interleaved samples in one 10 ms block.
pub const MIC_BLOCK_SAMPLES: usize = MIC_FRAME_SAMPLES * MIC_CHANNELS;

/// Encodes microphone PCM into 40-byte Opus frames.
pub struct MicEncoder {
    #[cfg(feature = "opus")]
    encoder: opus::Encoder,
    /// Interleaved samples waiting for a full block.
    pending: Vec<i16>,
}

impl MicEncoder {
    /// `chiaki_opus_encoder_header`: restricted low delay, constant bitrate, music signal, phase
    /// inversion off. `None` without the `opus` feature or when libopus refuses.
    pub fn new() -> Option<Self> {
        #[cfg(feature = "opus")]
        {
            let mut encoder = opus::Encoder::new(
                MIC_SAMPLE_RATE,
                opus::Channels::Stereo,
                opus::Application::LowDelay,
            )
            .ok()?;
            // As in C a failed setting is only a warning.
            let _ = encoder.set_bitrate(opus::Bitrate::Bits(MIC_OPUS_BITRATE));
            let _ = encoder.set_vbr(false);
            let _ = encoder.set_signal(opus::Signal::Music);
            let _ = encoder.set_phase_inversion_disabled(true);
            Some(Self {
                encoder,
                pending: Vec::with_capacity(MIC_BLOCK_SAMPLES * 2),
            })
        }
        #[cfg(not(feature = "opus"))]
        {
            None
        }
    }

    /// `chiaki_opus_encoder_frame` for one 10 ms block (`MIC_BLOCK_SAMPLES` interleaved stereo
    /// samples): the 40-byte frame, or `None` when the block is the wrong length, encoding failed
    /// or the frame came out another size (a protocol violation C drops).
    pub fn encode_block(&mut self, block: &[i16]) -> Option<[u8; MIC_OPUS_FRAME_SIZE]> {
        if block.len() != MIC_BLOCK_SAMPLES {
            return None;
        }
        #[cfg(feature = "opus")]
        {
            let mut out = [0u8; MIC_OPUS_FRAME_SIZE];
            match self.encoder.encode(block, &mut out) {
                Ok(n) if n == MIC_OPUS_FRAME_SIZE => Some(out),
                _ => None,
            }
        }
        #[cfg(not(feature = "opus"))]
        {
            None
        }
    }

    /// Buffers interleaved stereo samples of any length and calls `frame` for every full 10 ms
    /// block encoded.
    pub fn push(&mut self, pcm: &[i16], mut frame: impl FnMut([u8; MIC_OPUS_FRAME_SIZE])) {
        let mut pending = std::mem::take(&mut self.pending);
        pending.extend_from_slice(pcm);
        let mut blocks = pending.chunks_exact(MIC_BLOCK_SAMPLES);
        for block in blocks.by_ref() {
            if let Some(f) = self.encode_block(block) {
                frame(f);
            }
        }
        let rest = blocks.remainder().len();
        let used = pending.len() - rest;
        pending.drain(..used);
        self.pending = pending;
    }

    /// Forgets buffered samples (the microphone was switched off).
    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

#[cfg(all(test, feature = "opus"))]
mod tests {
    use super::*;

    #[test]
    fn every_block_is_forty_bytes() {
        let mut enc = MicEncoder::new().unwrap();
        let mut frames = 0;
        // Silence, a tone and noise: all must fill the 40 bytes (constant bitrate).
        let mut seed = 1u32;
        let mut pcm = Vec::new();
        for i in 0..(MIC_FRAME_SAMPLES * 30) {
            let s = if i < MIC_FRAME_SAMPLES * 10 {
                0
            } else if i < MIC_FRAME_SAMPLES * 20 {
                ((i as f32 * 0.05).sin() * 12000.0) as i16
            } else {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as i16
            };
            pcm.push(s);
            pcm.push(s);
        }
        for chunk in pcm.chunks(700) {
            enc.push(chunk, |_| frames += 1);
        }
        assert_eq!(frames, 30);
    }
}
