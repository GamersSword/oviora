//! Opus audio / haptics frame extraction with a small jitter buffer (`audioreceiver.c`, `audio.c`).

use crate::congestion::PacketStats;
use crate::takion::TakionAvPacket;
use crate::types::{seq_num_16_gt, seq_num_16_lt};

/// Wire size of the audio header in `StreamInfo` (`CHIAKI_AUDIO_HEADER_SIZE`).
pub const AUDIO_HEADER_SIZE: usize = 0xe;

/// Frames buffered before playback starts (`CHIAKI_AUDIO_JITTER_PREFILL`).
pub const AUDIO_JITTER_PREFILL: usize = 3;

/// Jitter buffer slots (`CHIAKI_AUDIO_JITTER_BUFFER_SIZE`).
pub const AUDIO_JITTER_BUFFER_SIZE: usize = 8;

/// Audio stream parameters (`ChiakiAudioHeader`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioHeader {
    pub channels: u8,
    pub bits: u8,
    pub rate: u32,
    pub frame_size: u32,
    pub unknown: u32,
}

impl AudioHeader {
    /// `chiaki_audio_header_set` (sets `unknown = 1`).
    pub const fn new(channels: u8, bits: u8, rate: u32, frame_size: u32) -> Self {
        Self {
            channels,
            bits,
            rate,
            frame_size,
            unknown: 1,
        }
    }

    /// `chiaki_audio_header_load`.
    pub fn load(buf: &[u8; AUDIO_HEADER_SIZE]) -> Self {
        Self {
            channels: buf[0],
            bits: buf[1],
            rate: u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]),
            frame_size: u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]),
            unknown: u32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]),
        }
    }

    /// `chiaki_audio_header_save`. Note the C code writes `bits` first and `channels` second,
    /// the reverse of [`Self::load`]; kept as is since the console receives exactly this.
    pub fn save(&self) -> [u8; AUDIO_HEADER_SIZE] {
        let mut buf = [0u8; AUDIO_HEADER_SIZE];
        buf[0] = self.bits;
        buf[1] = self.channels;
        buf[2..6].copy_from_slice(&self.rate.to_be_bytes());
        buf[6..10].copy_from_slice(&self.frame_size.to_be_bytes());
        buf[10..14].copy_from_slice(&self.unknown.to_be_bytes());
        buf
    }
}

/// Output of an [`AudioReceiver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioOutput {
    /// `audio_sink.header_cb`.
    Header(AudioHeader),
    /// `audio_sink.frame_cb`; `None` asks the decoder to conceal one lost frame.
    Frame(Option<Vec<u8>>),
    /// `haptics_sink.frame_cb`.
    Haptics(Vec<u8>),
}

#[derive(Debug, Clone, Default)]
struct JitterSlot {
    occupied: bool,
    frame_index: u16,
    buf: Vec<u8>,
}

/// Sans-IO port of `ChiakiAudioReceiver` (one instance for audio, one for haptics).
#[derive(Debug, Clone)]
pub struct AudioReceiver {
    frame_index_prev: u16,
    next_frame_index: u16,
    next_frame_index_valid: bool,
    playback_started: bool,
    frame_index_startup: bool,
    jitter_buffer: [JitterSlot; AUDIO_JITTER_BUFFER_SIZE],
    jitter_buffer_count: usize,
    concealed_frames: u64,
}

impl Default for AudioReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioReceiver {
    /// `chiaki_audio_receiver_init`.
    pub fn new() -> Self {
        Self {
            frame_index_prev: 0,
            next_frame_index: 0,
            next_frame_index_valid: false,
            playback_started: false,
            frame_index_startup: true,
            jitter_buffer: Default::default(),
            jitter_buffer_count: 0,
            concealed_frames: 0,
        }
    }

    /// Frames replaced by Opus loss concealment so far.
    #[inline]
    pub const fn concealed_frames(&self) -> u64 {
        self.concealed_frames
    }

    fn clear_jitter_buffer(&mut self) {
        for slot in &mut self.jitter_buffer {
            *slot = JitterSlot::default();
        }
        self.jitter_buffer_count = 0;
    }

    /// `chiaki_audio_receiver_stream_info`: resets playback and forwards the header.
    pub fn stream_info(&mut self, header: &AudioHeader, sink: &mut dyn FnMut(AudioOutput)) {
        self.frame_index_prev = 0;
        self.next_frame_index = 0;
        self.next_frame_index_valid = false;
        self.playback_started = false;
        self.frame_index_startup = true;
        self.clear_jitter_buffer();
        sink(AudioOutput::Header(*header));
    }

    /// Splits one audio AV packet into source and FEC-copy frames (`chiaki_audio_receiver_av_packet`).
    pub fn av_packet(
        &mut self,
        packet: &TakionAvPacket,
        packet_stats: Option<&mut PacketStats>,
        sink: &mut dyn FnMut(AudioOutput),
    ) {
        if packet.codec != 5 {
            return;
        }
        let source_units_count = usize::from(packet.audio_source_units_count());
        let fec_units_count = usize::from(packet.audio_fec_units_count());
        let unit_size = usize::from(packet.audio_unit_size());

        if packet.data.is_empty() {
            return;
        }
        if fec_units_count + source_units_count != usize::from(packet.units_in_frame_total) {
            return;
        }
        if packet.data.len() != unit_size * usize::from(packet.units_in_frame_total) {
            return;
        }

        if packet.frame_index > (1 << 15) {
            self.frame_index_startup = false;
        }

        // FEC units (copies of earlier frames) first, then the new frames.
        for n in 0..source_units_count + fec_units_count {
            let i = if n < fec_units_count {
                source_units_count + n
            } else {
                n - fec_units_count
            };
            let frame_index = if i < source_units_count {
                packet.frame_index.wrapping_add(i as u16)
            } else {
                let fec_index = i - source_units_count;
                if self.frame_index_startup
                    && usize::from(packet.frame_index) + fec_index < fec_units_count + 1
                {
                    continue;
                }
                packet
                    .frame_index
                    .wrapping_sub(fec_units_count as u16)
                    .wrapping_add(fec_index as u16)
            };
            let unit = &packet.data[unit_size * i..unit_size * (i + 1)];
            self.frame(frame_index, packet.is_haptics, Some(unit), sink);
        }

        if let Some(stats) = packet_stats {
            stats.push_seq(packet.frame_index);
        }
    }

    fn find_slot(&self, frame_index: u16) -> Option<usize> {
        self.jitter_buffer
            .iter()
            .position(|s| s.occupied && s.frame_index == frame_index)
    }

    fn find_oldest_slot(&self) -> Option<usize> {
        let mut oldest: Option<usize> = None;
        for (i, s) in self.jitter_buffer.iter().enumerate() {
            if !s.occupied {
                continue;
            }
            match oldest {
                Some(o) if !seq_num_16_lt(s.frame_index, self.jitter_buffer[o].frame_index) => {}
                _ => oldest = Some(i),
            }
        }
        oldest
    }

    fn find_newest_slot(&self) -> Option<usize> {
        let mut newest: Option<usize> = None;
        for (i, s) in self.jitter_buffer.iter().enumerate() {
            if !s.occupied {
                continue;
            }
            match newest {
                Some(o) if !seq_num_16_gt(s.frame_index, self.jitter_buffer[o].frame_index) => {}
                _ => newest = Some(i),
            }
        }
        newest
    }

    fn store_frame(&mut self, frame_index: u16, buf: &[u8]) -> bool {
        if self.find_slot(frame_index).is_some() {
            return false;
        }
        let free_slot = match self.jitter_buffer.iter().position(|s| !s.occupied) {
            Some(i) => i,
            None => {
                // Full: a frame older than the newest one replaces the newest.
                let Some(newest) = self.find_newest_slot() else {
                    return false;
                };
                if !seq_num_16_lt(frame_index, self.jitter_buffer[newest].frame_index) {
                    return false;
                }
                self.jitter_buffer[newest] = JitterSlot::default();
                self.jitter_buffer_count -= 1;
                newest
            }
        };
        self.jitter_buffer[free_slot] = JitterSlot {
            occupied: true,
            frame_index,
            buf: buf.to_vec(),
        };
        self.jitter_buffer_count += 1;
        true
    }

    /// `chiaki_audio_receiver_frame`: stores the frame, then delivers whatever became playable.
    fn frame(
        &mut self,
        frame_index: u16,
        is_haptics: bool,
        mut buf: Option<&[u8]>,
        sink: &mut dyn FnMut(AudioOutput),
    ) {
        loop {
            if is_haptics {
                if seq_num_16_gt(frame_index, self.frame_index_prev) {
                    self.frame_index_prev = frame_index;
                    sink(AudioOutput::Haptics(buf.unwrap_or_default().to_vec()));
                }
                return;
            }

            if let Some(b) = buf.take() {
                if self.next_frame_index_valid && seq_num_16_lt(frame_index, self.next_frame_index)
                {
                    return; // late
                }
                if !self.store_frame(frame_index, b) {
                    return;
                }
            }

            if !self.playback_started
                && self.jitter_buffer_count >= AUDIO_JITTER_PREFILL
                && let Some(oldest) = self.find_oldest_slot()
            {
                self.next_frame_index = self.jitter_buffer[oldest].frame_index;
                self.next_frame_index_valid = true;
                self.playback_started = true;
            }

            let mut deliver: Option<Option<Vec<u8>>> = None;
            if self.playback_started && self.next_frame_index_valid {
                if let Some(slot) = self.find_slot(self.next_frame_index) {
                    let s = core::mem::take(&mut self.jitter_buffer[slot]);
                    self.jitter_buffer_count -= 1;
                    self.frame_index_prev = self.next_frame_index;
                    self.next_frame_index = self.next_frame_index.wrapping_add(1);
                    deliver = Some(Some(s.buf));
                } else if self.jitter_buffer_count > 0 {
                    let oldest = self.find_oldest_slot();
                    let newest = self.find_newest_slot();
                    let newer_audio_buffered = oldest.is_some_and(|o| {
                        seq_num_16_gt(self.jitter_buffer[o].frame_index, self.next_frame_index)
                    });
                    let mut can_conceal_loss = false;
                    if newer_audio_buffered && let Some(n) = newest {
                        can_conceal_loss = if self.jitter_buffer_count >= AUDIO_JITTER_PREFILL {
                            let required_lookahead = self
                                .next_frame_index
                                .wrapping_add(AUDIO_JITTER_PREFILL as u16);
                            seq_num_16_gt(
                                self.jitter_buffer[n].frame_index,
                                required_lookahead.wrapping_sub(1),
                            )
                        } else {
                            true
                        };
                    }
                    if can_conceal_loss {
                        self.concealed_frames += 1;
                        self.frame_index_prev = self.next_frame_index;
                        self.next_frame_index = self.next_frame_index.wrapping_add(1);
                        deliver = Some(None);
                    }
                }
            }

            match deliver {
                Some(frame) => sink(AudioOutput::Frame(frame)),
                None => return,
            }
        }
    }
}
