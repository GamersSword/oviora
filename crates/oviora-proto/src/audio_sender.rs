//! Sans-IO microphone audio sender (`audiosender.c`): turns 40-byte Opus frames into the
//! upstream Takion audio datagrams the console expects.
//!
//! Each packet carries the new frame followed by the two frames before it (oldest first), so the
//! console can fill a lost packet from the next one. The packet is built here unsealed; the Takion
//! machine encrypts the payload and writes the key position and GMAC
//! ([`crate::takion::seal_mic_packet`]).

use crate::takion::TakionPacketType;

/// Size of one Opus frame the sender accepts (`buf_size_per_unit`).
pub const MIC_OPUS_FRAME_SIZE: usize = 40;
/// Frames carried per packet: the new one plus two of history.
pub const MIC_FRAMES_PER_PACKET: usize = 3;
/// Header bytes before the payload (PS4); the PS5 adds one more zero byte.
pub const MIC_PACKET_HEADER_SIZE: usize = 19;
/// Microphone sample rate the console is told about (`stream_connection_enable_microphone`).
pub const MIC_SAMPLE_RATE: u32 = 48_000;
/// Samples per channel in one Opus frame (10 ms at 48 kHz).
pub const MIC_FRAME_SAMPLES: usize = 480;
/// Opus bitrate that makes every 10 ms frame exactly [`MIC_OPUS_FRAME_SIZE`] bytes
/// (`40 * 8 * rate / frame_size`, `opusencoder.c`).
pub const MIC_OPUS_BITRATE: i32 = (MIC_OPUS_FRAME_SIZE * 8) as i32 * MIC_SAMPLE_RATE as i32
    / MIC_FRAME_SAMPLES as i32;

const UNITS_IN_FRAME_TOTAL: u32 = 3;
const UNITS_IN_FRAME_FEC_RAW: u32 = 10273;
const UNIT_INDEX: u32 = 0;
const AUDIO_CODEC: u8 = 5;

/// Port of `ChiakiAudioSender` without the mutex and the Takion pointer.
#[derive(Debug, Clone)]
pub struct AudioSender {
    ps5: bool,
    frame_index: u16,
    /// One frame back.
    framea: Option<[u8; MIC_OPUS_FRAME_SIZE]>,
    /// Two frames back.
    frameb: Option<[u8; MIC_OPUS_FRAME_SIZE]>,
}

impl AudioSender {
    /// `chiaki_audio_sender_init`.
    pub const fn new(ps5: bool) -> Self {
        Self {
            ps5,
            frame_index: 0,
            framea: None,
            frameb: None,
        }
    }

    #[inline]
    pub const fn ps5(&self) -> bool {
        self.ps5
    }

    /// Index the next packet will carry.
    #[inline]
    pub const fn frame_index(&self) -> u16 {
        self.frame_index
    }

    /// Sets the next packet index (test vectors start from arbitrary indices).
    pub fn set_frame_index(&mut self, index: u16) {
        self.frame_index = index;
    }

    /// `chiaki_audio_sender_opus_data` up to the send: returns the unsealed datagram, or `None`
    /// when the frame is not exactly [`MIC_OPUS_FRAME_SIZE`] bytes (C drops those silently).
    ///
    /// The frame index advances whenever a packet is returned, as `chiaki_audio_sender_frame`
    /// advances it after the send whatever the send returned.
    pub fn opus_data(&mut self, opus: &[u8]) -> Option<Vec<u8>> {
        let frame: [u8; MIC_OPUS_FRAME_SIZE] = opus.try_into().ok()?;
        let framea = *self.framea.get_or_insert(frame);
        let frameb = *self.frameb.get_or_insert(frame);

        let header_len = MIC_PACKET_HEADER_SIZE + usize::from(self.ps5);
        let mut buf = vec![0u8; header_len + MIC_FRAMES_PER_PACKET * MIC_OPUS_FRAME_SIZE];
        buf[0] = TakionPacketType::Audio as u8;
        buf[1..3].copy_from_slice(&self.frame_index.to_be_bytes());
        buf[3..5].copy_from_slice(&self.frame_index.wrapping_add(1).to_be_bytes());
        let units_number = (UNITS_IN_FRAME_FEC_RAW & 0xffff)
            | (((UNITS_IN_FRAME_TOTAL - 1) & 0xff) << 0x10)
            | ((UNIT_INDEX & 0xff) << 0x18);
        buf[5..9].copy_from_slice(&units_number.to_be_bytes());
        buf[9] = AUDIO_CODEC;
        // 10..14 GMAC, 14..18 key position, 18 (and 19 on PS5) zero.
        let payload = &mut buf[header_len..];
        payload[..MIC_OPUS_FRAME_SIZE].copy_from_slice(&frame);
        payload[MIC_OPUS_FRAME_SIZE..2 * MIC_OPUS_FRAME_SIZE].copy_from_slice(&frameb);
        payload[2 * MIC_OPUS_FRAME_SIZE..].copy_from_slice(&framea);
        self.frameb = Some(framea);
        self.framea = Some(frame);

        self.frame_index = self.frame_index.wrapping_add(1);
        Some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_history() {
        let mut s = AudioSender::new(true);
        let a = [1u8; 40];
        let b = [2u8; 40];
        let p0 = s.opus_data(&a).unwrap();
        assert_eq!(p0.len(), 20 + 120);
        assert_eq!(&p0[..10], &[3, 0, 0, 0, 1, 0, 2, 0x28, 0x21, 5]);
        assert!(p0[20..].iter().all(|&x| x == 1));
        let p1 = s.opus_data(&b).unwrap();
        assert_eq!(&p1[1..5], &[0, 1, 0, 2]);
        assert_eq!(&p1[20..60], &b);
        assert_eq!(&p1[60..100], &a);
        assert_eq!(&p1[100..140], &a);
        assert!(s.opus_data(&[0u8; 3]).is_none());
        assert_eq!(s.frame_index(), 2);
        assert_eq!(MIC_OPUS_BITRATE, 32_000);
    }
}
