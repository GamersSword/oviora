//! Video frame assembly from Takion units with Cauchy FEC recovery (`frameprocessor.c`).

use crate::congestion::PacketStats;
use crate::fec::fec_decode;
use crate::takion::TakionAvPacket;
use crate::types::ProtoError;

/// Zeroed slack after the assembled frame, as decoders may over-read
/// (`CHIAKI_VIDEO_BUFFER_PADDING_SIZE`).
pub const VIDEO_BUFFER_PADDING_SIZE: usize = 64;

/// Upper bound on source + FEC units in one frame (`UNIT_SLOTS_MAX`).
pub const UNIT_SLOTS_MAX: usize = 512;

/// Running bitrate statistics (`ChiakiStreamStats`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub frames: u64,
    pub bytes: u64,
}

impl StreamStats {
    /// `chiaki_stream_stats_reset`.
    pub fn reset(&mut self) {
        self.frames = 0;
        self.bytes = 0;
    }

    /// `chiaki_stream_stats_frame`.
    pub fn frame(&mut self, size: u64) {
        self.frames = self.frames.wrapping_add(1);
        self.bytes = self.bytes.wrapping_add(size);
    }

    /// Bits per second at `framerate` (`chiaki_stream_stats_bitrate`).
    pub fn bitrate(&self, framerate: u64) -> u64 {
        if self.frames == 0 {
            return 0;
        }
        self.bytes.wrapping_mul(8).wrapping_mul(framerate) / self.frames
    }
}

/// Outcome of [`FrameProcessor::flush`] (`ChiakiFrameProcessorFlushResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushResult {
    Success = 0,
    FecSuccess = 1,
    FecFailed = 2,
    Failed = 3,
}

/// Collects one frame's units and rebuilds the frame (`ChiakiFrameProcessor`).
#[derive(Debug, Clone)]
pub struct FrameProcessor {
    frame_buf: Vec<u8>,
    frame_buf_size: usize,
    buf_size_per_unit: usize,
    buf_stride_per_unit: usize,
    units_source_expected: u32,
    units_fec_expected: u32,
    units_source_received: u32,
    units_fec_received: u32,
    unit_slots: Vec<usize>,
    flushed: bool,
    stream_stats: StreamStats,
}

impl Default for FrameProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameProcessor {
    /// `chiaki_frame_processor_init`.
    pub fn new() -> Self {
        Self {
            frame_buf: Vec::new(),
            frame_buf_size: 0,
            buf_size_per_unit: 0,
            buf_stride_per_unit: 0,
            units_source_expected: 0,
            units_fec_expected: 0,
            units_source_received: 0,
            units_fec_received: 0,
            unit_slots: Vec::new(),
            flushed: true,
            stream_stats: StreamStats::default(),
        }
    }

    #[inline]
    pub const fn units_source_expected(&self) -> u32 {
        self.units_source_expected
    }

    #[inline]
    pub const fn units_fec_expected(&self) -> u32 {
        self.units_fec_expected
    }

    #[inline]
    pub const fn units_source_received(&self) -> u32 {
        self.units_source_received
    }

    #[inline]
    pub const fn units_fec_received(&self) -> u32 {
        self.units_fec_received
    }

    #[inline]
    pub const fn buf_size_per_unit(&self) -> usize {
        self.buf_size_per_unit
    }

    #[inline]
    pub const fn stream_stats(&self) -> &StreamStats {
        &self.stream_stats
    }

    #[inline]
    pub fn stream_stats_mut(&mut self) -> &mut StreamStats {
        &mut self.stream_stats
    }

    /// Starts a new frame sized from its first packet (`chiaki_frame_processor_alloc_frame`).
    pub fn alloc_frame(&mut self, packet: &TakionAvPacket) -> Result<(), ProtoError> {
        if packet.units_in_frame_total < packet.units_in_frame_fec {
            return Err(ProtoError::InvalidData);
        }

        self.flushed = false;
        self.units_source_expected =
            u32::from(packet.units_in_frame_total - packet.units_in_frame_fec);
        self.units_fec_expected = u32::from(packet.units_in_frame_fec).max(1);

        self.buf_size_per_unit = packet.data.len();
        if packet.is_video && u32::from(packet.unit_index) < self.units_source_expected {
            if packet.data.len() < 2 {
                return Err(ProtoError::BufferTooSmall);
            }
            self.buf_size_per_unit +=
                usize::from(u16::from_be_bytes([packet.data[0], packet.data[1]]));
        }
        self.buf_stride_per_unit = self.buf_size_per_unit.div_ceil(0x10) * 0x10;

        if self.buf_size_per_unit == 0 {
            return Err(ProtoError::BufferTooSmall);
        }

        self.units_source_received = 0;
        self.units_fec_received = 0;

        let slots = (self.units_source_expected + self.units_fec_expected) as usize;
        if slots > UNIT_SLOTS_MAX {
            return Err(ProtoError::InvalidData);
        }
        self.unit_slots.clear();
        self.unit_slots.resize(slots, 0);

        let frame_buf_size_required = slots
            .checked_mul(self.buf_stride_per_unit)
            .ok_or(ProtoError::BufferOverflow)?;
        if self.frame_buf_size < frame_buf_size_required {
            self.frame_buf_size = frame_buf_size_required;
        }
        self.frame_buf.clear();
        self.frame_buf
            .resize(self.frame_buf_size + VIDEO_BUFFER_PADDING_SIZE, 0);
        Ok(())
    }

    /// Stores one unit (`chiaki_frame_processor_put_unit`).
    pub fn put_unit(&mut self, packet: &TakionAvPacket) -> Result<(), ProtoError> {
        let unit_index = usize::from(packet.unit_index);
        if packet.unit_index >= packet.units_in_frame_total {
            return Err(ProtoError::InvalidData);
        }
        if unit_index >= self.unit_slots.len() {
            return Err(ProtoError::InvalidData);
        }
        if packet.data.is_empty() {
            return Err(ProtoError::InvalidData);
        }
        if packet.data.len() > self.buf_size_per_unit {
            return Err(ProtoError::InvalidData);
        }
        if self.unit_slots[unit_index] != 0 {
            return Err(ProtoError::InvalidData); // duplicate
        }

        let start = unit_index * self.buf_stride_per_unit;
        if !self.flushed && start + packet.data.len() > self.frame_buf.len() {
            // Only after a failed alloc_frame left stale sizes; C would write out of bounds.
            return Err(ProtoError::BufferOverflow);
        }
        self.unit_slots[unit_index] = packet.data.len();
        if !self.flushed {
            self.frame_buf[start..start + packet.data.len()].copy_from_slice(&packet.data);
        }

        if (unit_index as u32) < self.units_source_expected {
            self.units_source_received += 1;
        } else {
            self.units_fec_received += 1;
        }
        Ok(())
    }

    /// Adds this frame's received / lost unit counts (`chiaki_frame_processor_report_packet_stats`).
    pub fn report_packet_stats(&self, packet_stats: &mut PacketStats) {
        let received = u64::from(self.units_source_received + self.units_fec_received);
        let expected = u64::from(self.units_source_expected + self.units_fec_expected);
        packet_stats.push_generation(received, expected.wrapping_sub(received));
    }

    /// Whether enough units arrived to rebuild the frame (`chiaki_frame_processor_flush_possible`).
    #[inline]
    pub fn flush_possible(&self) -> bool {
        self.units_source_received + self.units_fec_received >= self.units_source_expected
    }

    fn fec(&mut self) -> Result<(), ProtoError> {
        let total = (self.units_source_expected + self.units_fec_expected) as usize;
        let erasures: Vec<usize> = (0..total)
            .filter(|&i| self.unit_slots.get(i).copied().unwrap_or(0) == 0)
            .collect();

        if fec_decode(
            &mut self.frame_buf,
            self.buf_size_per_unit,
            self.buf_stride_per_unit,
            self.units_source_expected as usize,
            self.units_fec_expected as usize,
            &erasures,
        )
        .is_err()
        {
            return Err(ProtoError::FecFailed);
        }

        // Restore the unit sizes from each unit's leading padding count.
        for i in 0..self.units_source_expected as usize {
            let start = self.buf_stride_per_unit * i;
            if start + 2 > self.frame_buf.len() || i >= self.unit_slots.len() {
                continue;
            }
            let padding = usize::from(u16::from_be_bytes([
                self.frame_buf[start],
                self.frame_buf[start + 1],
            ]));
            if padding >= self.buf_size_per_unit {
                continue;
            }
            self.unit_slots[i] = self.buf_size_per_unit - padding;
        }
        Ok(())
    }

    /// Rebuilds the frame, using FEC when source units are missing (`chiaki_frame_processor_flush`).
    ///
    /// On anything but [`FlushResult::Failed`] the frame is `frame_buf()[..len]`.
    pub fn flush(&mut self) -> (FlushResult, usize) {
        if self.units_source_expected == 0 || self.flushed {
            return (FlushResult::Failed, 0);
        }

        let mut result = FlushResult::Success;
        if self.units_source_received < self.units_source_expected {
            result = match self.fec() {
                Ok(()) => FlushResult::FecSuccess,
                Err(_) => FlushResult::FecFailed,
            };
        }

        let mut cur = 0usize;
        for i in 0..self.units_source_expected as usize {
            let size = self.unit_slots.get(i).copied().unwrap_or(0);
            if size < 2 {
                continue; // missing, or too small to hold the padding count
            }
            let part_size = size - 2;
            let src = i * self.buf_stride_per_unit + 2;
            if src + part_size > self.frame_buf.len() {
                continue; // stale sizes after a failed alloc_frame
            }
            self.frame_buf.copy_within(src..src + part_size, cur);
            cur += part_size;
        }

        self.stream_stats.frame(cur as u64);
        (result, cur)
    }

    /// The internal frame buffer (valid frame bytes are at the start after [`Self::flush`]).
    #[inline]
    pub fn frame_buf(&self) -> &[u8] {
        &self.frame_buf
    }

    #[inline]
    pub fn frame_buf_mut(&mut self) -> &mut [u8] {
        &mut self.frame_buf
    }
}
