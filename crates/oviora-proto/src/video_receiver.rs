//! Video frame reassembly, loss reporting and IDR recovery (`videoreceiver.c`).

use crate::bitstream::{Bitstream, BitstreamSlice, SliceType};
use crate::congestion::PacketStats;
use crate::frame_processor::{FlushResult, FrameProcessor};
use crate::takion::TakionAvPacket;
use crate::types::{Codec, ProtoError, seq_num_16_gt, seq_num_16_lt};

/// Maximum video profiles announced in `StreamInfo` (`CHIAKI_VIDEO_PROFILES_MAX`).
pub const VIDEO_PROFILES_MAX: usize = 8;

/// How often an IDR frame that never came is requested again (`VIDEO_IDR_RETRY_INTERVAL_MS`).
pub const VIDEO_IDR_RETRY_INTERVAL_MS: u64 = 1000;

/// One stream resolution with its codec header (`ChiakiVideoProfile`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StreamVideoProfile {
    pub width: u32,
    pub height: u32,
    /// SPS/PPS (and VPS) as sent by the console, without the C code's zero padding.
    pub header: Vec<u8>,
}

/// Per-frame metadata handed to the decoder (`ChiakiOvioraVideoSampleInfo`, `kind = FRAME`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoFrameInfo {
    pub frame_index: u16,
    pub width: u32,
    pub height: u32,
    pub frames_lost: i32,
    pub reference_recovered: bool,
}

/// Everything the receiver needs from its surroundings: the stream connection's senders and the
/// session's video callback / event sink.
pub trait VideoReceiverHost {
    /// `stream_connection_send_corrupt_frame`.
    fn send_corrupt_frame(&mut self, start: u16, end: u16) -> Result<(), ProtoError>;
    /// `stream_connection_send_idr_request`.
    fn send_idr_request(&mut self) -> Result<(), ProtoError>;
    /// A profile switch: the decoder gets the new header (`CHIAKI_OVIORA_SAMPLE_CONFIG`).
    fn video_config(&mut self, profile: &StreamVideoProfile);
    /// A complete frame; returns whether the decoder took it.
    fn video_frame(&mut self, frame: &[u8], info: &VideoFrameInfo) -> bool;
    /// `CHIAKI_EVENT_VIDEO_FEC_FAILURE` (only with `enable_idr_on_fec_failure`).
    fn video_fec_failure(&mut self, frame_index: i32, idr_request_sent: bool);
}

/// Sans-IO port of `ChiakiVideoReceiver`.
#[derive(Debug, Clone)]
pub struct VideoReceiver {
    profiles: Vec<StreamVideoProfile>,
    profile_cur: i32,
    frame_index_cur: i32,
    frame_index_prev: i32,
    frame_index_prev_complete: i32,
    frame_processor: FrameProcessor,
    frames_lost: i32,
    frames_lost_total: i32,
    reference_frames: [i32; 16],
    bitstream: Bitstream,
    waiting_for_idr: bool,
    idr_request_last_ms: u64,
    enable_idr_on_fec_failure: bool,
}

impl VideoReceiver {
    /// `chiaki_video_receiver_init` for the session's codec.
    pub fn new(codec: Codec, enable_idr_on_fec_failure: bool) -> Self {
        Self {
            profiles: Vec::new(),
            profile_cur: -1,
            frame_index_cur: -1,
            frame_index_prev: -1,
            frame_index_prev_complete: 0,
            frame_processor: FrameProcessor::new(),
            frames_lost: 0,
            frames_lost_total: 0,
            reference_frames: [-1; 16],
            bitstream: Bitstream::new(codec),
            waiting_for_idr: false,
            idr_request_last_ms: 0,
            enable_idr_on_fec_failure,
        }
    }

    #[inline]
    pub fn profiles(&self) -> &[StreamVideoProfile] {
        &self.profiles
    }

    #[inline]
    pub const fn frame_processor(&self) -> &FrameProcessor {
        &self.frame_processor
    }

    #[inline]
    pub fn frame_processor_mut(&mut self) -> &mut FrameProcessor {
        &mut self.frame_processor
    }

    #[inline]
    pub const fn frames_lost_total(&self) -> i32 {
        self.frames_lost_total
    }

    #[inline]
    pub const fn waiting_for_idr(&self) -> bool {
        self.waiting_for_idr
    }

    /// `chiaki_video_receiver_set_waiting_for_idr`.
    pub fn set_waiting_for_idr(&mut self, waiting_for_idr: bool, now_ms: u64) {
        self.waiting_for_idr = waiting_for_idr;
        if waiting_for_idr {
            self.idr_request_last_ms = now_ms;
        }
    }

    /// Takes the profiles from `StreamInfo` once (`chiaki_video_receiver_stream_info`).
    pub fn stream_info(&mut self, profiles: Vec<StreamVideoProfile>) {
        if !self.profiles.is_empty() {
            return;
        }
        self.profiles = profiles;
        self.profiles.truncate(VIDEO_PROFILES_MAX);
    }

    fn add_ref_frame(&mut self, frame: i32) {
        if self.reference_frames[0] != -1 {
            self.reference_frames.copy_within(0..15, 1);
            self.reference_frames[0] = frame;
            return;
        }
        for i in (0..16).rev() {
            if self.reference_frames[i] == -1 {
                self.reference_frames[i] = frame;
                return;
            }
        }
    }

    fn have_ref_frame(&self, frame: i32) -> bool {
        self.reference_frames.contains(&frame)
    }

    fn retry_idr_request(&mut self, now_ms: u64, host: &mut dyn VideoReceiverHost) {
        let due = self.waiting_for_idr
            && now_ms.wrapping_sub(self.idr_request_last_ms) >= VIDEO_IDR_RETRY_INTERVAL_MS;
        if due {
            self.idr_request_last_ms = now_ms;
            let _ = host.send_idr_request();
        }
    }

    /// Handles one decrypted video unit (`chiaki_video_receiver_av_packet`).
    pub fn av_packet(
        &mut self,
        packet: &TakionAvPacket,
        packet_stats: Option<&mut PacketStats>,
        now_ms: u64,
        host: &mut dyn VideoReceiverHost,
    ) {
        let frame_index = packet.frame_index;
        if self.frame_index_cur >= 0 && seq_num_16_lt(frame_index, self.frame_index_cur as u16) {
            return; // old frame
        }

        if self.profile_cur < 0 || self.profile_cur != i32::from(packet.adaptive_stream_index) {
            if usize::from(packet.adaptive_stream_index) >= self.profiles.len() {
                return;
            }
            self.profile_cur = i32::from(packet.adaptive_stream_index);
            let profile = &self.profiles[self.profile_cur as usize];
            host.video_config(profile);
            let header = profile.header.clone();
            let _ = self.bitstream.header(&header);
        }

        let mut flush_ok = true;
        if self.frame_index_cur < 0 || seq_num_16_gt(frame_index, self.frame_index_cur as u16) {
            if let Some(stats) = packet_stats {
                self.frame_processor.report_packet_stats(stats);
            }

            // Last frame not flushed yet?
            if self.frame_index_cur >= 0 && self.frame_index_prev != self.frame_index_cur {
                flush_ok = self.flush_frame(now_ms, host);
            }
            let _ = flush_ok;

            let next_frame_expected = (self.frame_index_prev_complete + 1) as u16;
            if seq_num_16_gt(frame_index, next_frame_expected)
                && !(frame_index == 1 && self.frame_index_cur < 0)
            {
                let _ = host.send_corrupt_frame(next_frame_expected, frame_index.wrapping_sub(1));
            }

            self.frame_index_cur = i32::from(frame_index);
            let _ = self.frame_processor.alloc_frame(packet);
        }

        let _ = self.frame_processor.put_unit(packet);

        // Building up a frame: flush as soon as it is complete.
        if self.frame_index_cur != self.frame_index_prev
            && (self.frame_processor.flush_possible()
                || packet.unit_index == packet.units_in_frame_total.wrapping_sub(1))
        {
            self.flush_frame(now_ms, host);
        }
    }

    /// `chiaki_video_receiver_flush_frame`; returns `false` where C returns an error.
    fn flush_frame(&mut self, now_ms: u64, host: &mut dyn VideoReceiverHost) -> bool {
        let (flush_result, frame_size) = self.frame_processor.flush();

        if flush_result == FlushResult::Failed || flush_result == FlushResult::FecFailed {
            if flush_result == FlushResult::FecFailed {
                let next_frame_expected = (self.frame_index_prev_complete + 1) as u16;
                let _ = host.send_corrupt_frame(next_frame_expected, self.frame_index_cur as u16);
                if self.enable_idr_on_fec_failure {
                    let waiting_for_idr = self.waiting_for_idr;
                    let mut idr_request_sent = waiting_for_idr;
                    if !waiting_for_idr {
                        let sent = host.send_idr_request().is_ok();
                        idr_request_sent = sent;
                        if sent {
                            self.set_waiting_for_idr(true, now_ms);
                        }
                    } else {
                        self.retry_idr_request(now_ms, host);
                    }
                    host.video_fec_failure(self.frame_index_cur, idr_request_sent);
                }
                let lost = self
                    .frame_index_cur
                    .wrapping_sub(i32::from(next_frame_expected))
                    .wrapping_add(1);
                self.frames_lost = self.frames_lost.wrapping_add(lost);
                self.frames_lost_total = self.frames_lost_total.wrapping_add(lost);
                self.frame_index_prev = self.frame_index_cur;
            }
            return false;
        }

        let mut succ = flush_result != FlushResult::FecFailed;
        let mut recovered = false;

        let mut slice = BitstreamSlice::default();
        let parsed = {
            let frame = &self.frame_processor.frame_buf()[..frame_size];
            self.bitstream.slice(frame, &mut slice)
        };
        if parsed {
            if self.waiting_for_idr {
                if slice.slice_type == SliceType::I {
                    self.set_waiting_for_idr(false, now_ms);
                } else {
                    // Skip P frames until the IDR frame arrives.
                    self.retry_idr_request(now_ms, host);
                    self.frame_index_prev = self.frame_index_cur;
                    return true;
                }
            }

            if slice.slice_type == SliceType::P {
                let ref_frame_index = (self.frame_index_cur as u32)
                    .wrapping_sub(slice.reference_frame)
                    .wrapping_sub(1) as u16;
                if slice.reference_frame != 0xff && !self.have_ref_frame(i32::from(ref_frame_index))
                {
                    let mut i = slice.reference_frame.wrapping_add(1);
                    while i < 16 {
                        let ref_frame_index_new = (self.frame_index_cur as u32)
                            .wrapping_sub(i)
                            .wrapping_sub(1)
                            as u16;
                        if self.have_ref_frame(i32::from(ref_frame_index_new)) {
                            let bitstream = self.bitstream;
                            let frame = &mut self.frame_processor.frame_buf_mut()[..frame_size];
                            if bitstream.slice_set_reference_frame(frame, i) {
                                recovered = true;
                            }
                            break;
                        }
                        i += 1;
                    }
                    if !recovered {
                        succ = false;
                        self.frames_lost = self.frames_lost.wrapping_add(1);
                        self.frames_lost_total = self.frames_lost_total.wrapping_add(1);
                    }
                }
            }
        }

        if succ {
            let mut info = VideoFrameInfo {
                frame_index: self.frame_index_cur as u16,
                frames_lost: self.frames_lost,
                reference_recovered: recovered,
                ..VideoFrameInfo::default()
            };
            if self.profile_cur >= 0 && (self.profile_cur as usize) < self.profiles.len() {
                let profile = &self.profiles[self.profile_cur as usize];
                info.width = profile.width;
                info.height = profile.height;
            }
            let cb_succ = host.video_frame(&self.frame_processor.frame_buf()[..frame_size], &info);
            self.frames_lost = 0;
            if !cb_succ {
                succ = false;
            } else {
                self.add_ref_frame(self.frame_index_cur);
            }
        }

        self.frame_index_prev = self.frame_index_cur;
        if succ {
            self.frame_index_prev_complete = self.frame_index_cur;
        }
        true
    }
}
