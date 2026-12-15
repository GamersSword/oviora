// SPDX-License-Identifier: GPL-3.0-only

//! H.264 / H.265 Annex-B inspection, SPS/VPS parsing, access unit scanning, parameter-set
//! relay caching, and test-stream frame splitting.
//!
//! Pure port of `apps/oviora-gecit/H264RelayCache.cpp/.h` and `src/remoteplay/AnnexB.cpp`.

use std::path::Path;

/// Video codec of a web session's stream (contract v3 G).
/// The PS5's HDR variant is never requested because browsers cannot signal HDR10 over WebRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

/// Mirrors `oviora::remoteplay::Codec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteplayCodec {
    H264,
    H265,
    H265Hdr,
}

/// `"h264"` / `"h265"` (also `"hevc"`, `"avc"`; ASCII case-insensitive); `None` for anything else.
pub fn parse_video_codec(text: &str) -> Option<VideoCodec> {
    if text.len() > 8 {
        return None;
    }
    if text.eq_ignore_ascii_case("h264") || text.eq_ignore_ascii_case("avc") {
        Some(VideoCodec::H264)
    } else if text.eq_ignore_ascii_case("h265") || text.eq_ignore_ascii_case("hevc") {
        Some(VideoCodec::H265)
    } else {
        None
    }
}

pub fn video_codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::H265 => "h265",
    }
}

pub fn to_remoteplay_codec(codec: VideoCodec) -> RemoteplayCodec {
    match codec {
        VideoCodec::H264 => RemoteplayCodec::H264,
        VideoCodec::H265 => RemoteplayCodec::H265,
    }
}

/// Checks whether a mock-source file path has an HEVC extension (`.h265`, `.hevc`, `.265`).
pub fn is_hevc_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("h265")
                || ext.eq_ignore_ascii_case("hevc")
                || ext.eq_ignore_ascii_case("265")
        })
}

/// Summary of NAL units in an Annex-B buffer (mirrors `oviora::remoteplay::NalInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NalInfo {
    pub valid: bool,
    pub has_picture: bool,
    pub has_config: bool,
    pub idr: bool,
}

/// Annex-B inspection matching `oviora::remoteplay::inspectAnnexB`.
/// H.265 CRA (21) is intentionally NOT considered a clean IDR.
pub fn inspect_annex_b(b: &[u8], codec: RemoteplayCodec) -> NalInfo {
    let mut out = NalInfo::default();
    let mut pos = 0usize;
    let mut any = false;

    while pos + 3 <= b.len() {
        let prefix = match_start_code(b, pos);
        if prefix == 0 {
            if !any && b[pos] != 0 {
                return NalInfo::default();
            }
            pos += 1;
            continue;
        }
        let h = pos + prefix;
        if h >= b.len() || (b[h] & 0x80) != 0 {
            return NalInfo::default();
        }
        if codec == RemoteplayCodec::H264 {
            let nal_type = b[h] & 31;
            if nal_type == 0 || nal_type > 23 {
                return NalInfo::default();
            }
            out.has_picture |= (1..=5).contains(&nal_type);
            out.idr |= nal_type == 5;
            out.has_config |= nal_type == 7 || nal_type == 8;
            pos = h + 1;
        } else {
            // nuh_temporal_id_plus1 != 0
            if h + 1 >= b.len() || (b[h + 1] & 7) == 0 {
                return NalInfo::default();
            }
            let nal_type = (b[h] >> 1) & 63;
            out.has_picture |= nal_type <= 31;
            out.idr |= nal_type == 19 || nal_type == 20;
            out.has_config |= (32..=34).contains(&nal_type);
            pos = h + 2;
        }
        any = true;
    }

    out.valid = any;
    out
}

/// Fields of an H.264 sequence parameter set needed by the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct H264SpsInfo {
    pub profile_idc: u8,
    /// `constraint_set0..5` flags byte as in `profile-level-id`.
    pub constraint_flags: u8,
    pub level_idc: u8,
    /// Coded width after frame cropping; 0 when the SPS could not be fully parsed.
    pub width: u32,
    pub height: u32,
}

/// HEVC general `profile_tier_level` (from VPS or SPS) plus picture size (from SPS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct H265StreamInfo {
    pub profile_space: u8,
    pub tier_flag: u8,
    /// 1 Main, 2 Main 10, 3 Main Still Picture, 4 RExt ...
    pub profile_idc: u8,
    /// 30 * level (e.g. Level 4.1 = 123).
    pub level_idc: u8,
    /// SPS only, after conformance window; 0 when unknown.
    pub width: u32,
    pub height: u32,
    /// SPS only; 0 when unknown.
    pub bit_depth_luma: u8,
}

/// Cheap scan of one Annex-B access unit up to its first slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoAuScan<'a> {
    pub has_slice: bool,
    pub idr: bool,
    /// NAL bytes (header included), empty if none.
    pub sps: &'a [u8],
    /// H.265 only.
    pub vps: &'a [u8],
}

pub type H264AuScan<'a> = VideoAuScan<'a>;

struct NalRange {
    start_offset: usize,
    payload_offset: usize,
    end_offset: usize,
    nal_type: u8,
}

fn match_start_code(b: &[u8], pos: usize) -> usize {
    if pos + 3 <= b.len() && b[pos] == 0 && b[pos + 1] == 0 {
        if b[pos + 2] == 1 {
            return 3;
        }
        if pos + 4 <= b.len() && b[pos + 2] == 0 && b[pos + 3] == 1 {
            return 4;
        }
    }
    0
}

fn nal_type_at(b: &[u8], hdr: usize, codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => b[hdr] & 0x1F,
        VideoCodec::H265 => (b[hdr] >> 1) & 0x3F,
    }
}

fn find_nals(b: &[u8], codec: VideoCodec) -> Vec<NalRange> {
    let mut out: Vec<NalRange> = Vec::new();
    let mut pos = 0usize;
    while pos < b.len() {
        let prefix = match_start_code(b, pos);
        if prefix == 0 {
            pos += 1;
            continue;
        }
        let hdr = pos + prefix;
        if hdr >= b.len() {
            break;
        }
        if let Some(prev) = out.last_mut() {
            prev.end_offset = pos;
        }
        out.push(NalRange {
            start_offset: pos,
            payload_offset: hdr,
            end_offset: b.len(),
            nal_type: nal_type_at(b, hdr, codec),
        });
        pos = hdr + 1;
    }
    out
}

fn is_h265_vcl(nal_type: u8) -> bool {
    nal_type <= 31
}

fn is_h265_idr(nal_type: u8) -> bool {
    nal_type == 19 || nal_type == 20
}

/// Exp-Golomb reader over an RBSP (emulation prevention bytes already removed).
struct BitReader<'a> {
    b: &'a [u8],
    pos: usize,
    ok: bool,
}

impl<'a> BitReader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self {
            b,
            pos: 0,
            ok: true,
        }
    }

    fn ok(&self) -> bool {
        self.ok
    }

    fn bit(&mut self) -> u32 {
        let total_bits = self.b.len().saturating_mul(8);
        if self.pos >= total_bits {
            self.ok = false;
            return 0;
        }
        let v = u32::from((self.b[self.pos >> 3] >> (7 - (self.pos & 7))) & 1);
        self.pos += 1;
        v
    }

    fn bits(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit();
        }
        v
    }

    fn skip(&mut self, n: u32) {
        for _ in 0..n {
            if !self.ok {
                break;
            }
            let _ = self.bit();
        }
    }

    fn ue(&mut self) -> u32 {
        let mut zeros = 0u32;
        while self.ok && self.bit() == 0 {
            zeros += 1;
            if zeros > 31 {
                self.ok = false;
                return 0;
            }
        }
        if zeros == 0 {
            return 0;
        }
        let base = (1u32 << zeros).wrapping_sub(1);
        base.wrapping_add(self.bits(zeros))
    }

    fn se(&mut self) -> i32 {
        let k = self.ue();
        if (k & 1) != 0 {
            k.wrapping_add(1).wrapping_div(2) as i32
        } else {
            0i32.wrapping_sub((k / 2) as i32)
        }
    }
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) {
    let mut last: i32 = 8;
    let mut next: i32 = 8;
    for _ in 0..size {
        if !r.ok() {
            break;
        }
        if next != 0 {
            next = (last.wrapping_add(r.se()).wrapping_add(256)).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
}

/// Copies a NAL payload (after `header_bytes`) without emulation prevention bytes.
fn to_rbsp(nal: &[u8], header_bytes: usize, out: &mut [u8]) -> usize {
    let mut n = 0usize;
    let mut zeros = 0u32;
    let mut i = header_bytes;
    while i < nal.len() && n < out.len() {
        let byte = nal[i];
        i += 1;
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out[n] = byte;
        n += 1;
    }
    n
}

/// H.265 `profile_tier_level(1, maxSubLayersMinus1)`, general part kept (ITU-T H.265 7.3.3).
fn read_h265_ptl(
    r: &mut BitReader<'_>,
    max_sub_layers_minus1: u32,
    out: &mut H265StreamInfo,
) -> bool {
    out.profile_space = r.bits(2) as u8;
    out.tier_flag = r.bit() as u8;
    out.profile_idc = r.bits(5) as u8;
    r.skip(32); // general_profile_compatibility_flag[32]
    r.skip(48); // progressive/interlaced/non_packed/frame_only + 43 constraint bits + 1
    out.level_idc = r.bits(8) as u8;

    let mut profile_present = [false; 8];
    let mut level_present = [false; 8];
    let count = (max_sub_layers_minus1 as usize).min(7);
    for i in 0..count {
        profile_present[i] = r.bit() != 0;
        level_present[i] = r.bit() != 0;
    }
    if count > 0 {
        for _ in count..8 {
            r.skip(2); // reserved_zero_2bits
        }
    }
    for i in 0..count {
        if profile_present[i] {
            r.skip(88);
        }
        if level_present[i] {
            r.skip(8);
        }
    }
    r.ok()
}

/// Parses an H.264 SPS NAL (`nal` starts at NAL header byte of type 7, without start code).
pub fn parse_h264_sps(nal: &[u8]) -> Option<H264SpsInfo> {
    if nal.len() < 4 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    let mut info = H264SpsInfo {
        profile_idc: nal[1],
        constraint_flags: nal[2],
        level_idc: nal[3],
        width: 0,
        height: 0,
    };

    // The profile triple is enough for SDP; the size is best-effort (keeps 0 on parse failure).
    let mut rbsp = [0u8; 256];
    let n = to_rbsp(nal, 4, &mut rbsp);
    let mut r = BitReader::new(&rbsp[..n]);
    let _ = r.ue(); // seq_parameter_set_id

    let mut chroma_format_idc = 1u32;
    let p = info.profile_idc;
    if matches!(
        p,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue();
        if chroma_format_idc == 3 {
            let _ = r.bit(); // separate_colour_plane_flag
        }
        let _ = r.ue(); // bit_depth_luma_minus8
        let _ = r.ue(); // bit_depth_chroma_minus8
        let _ = r.bit(); // qpprime_y_zero_transform_bypass_flag
        if r.bit() != 0 {
            // seq_scaling_matrix_present_flag
            let lists = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..lists {
                if !r.ok() {
                    break;
                }
                if r.bit() != 0 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 });
                }
            }
        }
    }

    let _ = r.ue(); // log2_max_frame_num_minus4
    let poc_type = r.ue();
    if poc_type == 0 {
        let _ = r.ue();
    } else if poc_type == 1 {
        let _ = r.bit();
        let _ = r.se();
        let _ = r.se();
        let cycle = r.ue();
        for _ in 0..cycle.min(256) {
            if !r.ok() {
                break;
            }
            let _ = r.se();
        }
    }
    let _ = r.ue(); // max_num_ref_frames
    let _ = r.bit(); // gaps_in_frame_num_value_allowed_flag
    let w_mbs = r.ue().saturating_add(1);
    let h_map_units = r.ue().saturating_add(1);
    let frame_mbs_only = r.bit();
    if frame_mbs_only == 0 {
        let _ = r.bit(); // mb_adaptive_frame_field_flag
    }
    let _ = r.bit(); // direct_8x8_inference_flag
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
    if r.bit() != 0 {
        crop_l = r.ue();
        crop_r = r.ue();
        crop_t = r.ue();
        crop_b = r.ue();
    }
    if !r.ok() || w_mbs > 1024 || h_map_units > 1024 {
        return Some(info);
    }

    let crop_unit_x: u64 = if chroma_format_idc == 1 || chroma_format_idc == 2 {
        2
    } else {
        1
    };
    let crop_unit_y: u64 =
        (if chroma_format_idc == 1 { 2 } else { 1 }) * u64::from(2 - frame_mbs_only);
    let w = u64::from(w_mbs) * 16;
    let h = u64::from(h_map_units) * 16 * u64::from(2 - frame_mbs_only);
    let cw = (u64::from(crop_l) + u64::from(crop_r)) * crop_unit_x;
    let ch = (u64::from(crop_t) + u64::from(crop_b)) * crop_unit_y;
    if cw < w && ch < h {
        info.width = (w - cw) as u32;
        info.height = (h - ch) as u32;
    }
    Some(info)
}

/// Parses an H.265 SPS NAL (`nal` starts at the 2-byte NAL header of type 33, without start code).
pub fn parse_h265_sps(nal: &[u8]) -> Option<H265StreamInfo> {
    if nal.len() < 4 || ((nal[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    let mut rbsp = [0u8; 256];
    let n = to_rbsp(nal, 2, &mut rbsp);
    let mut r = BitReader::new(&rbsp[..n]);
    let mut info = H265StreamInfo::default();
    r.skip(4); // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3);
    r.skip(1); // sps_temporal_id_nesting_flag
    if max_sub_layers_minus1 > 6 || !read_h265_ptl(&mut r, max_sub_layers_minus1, &mut info) {
        return None;
    }

    // The profile is enough for SDP; the size is best-effort (0 on a parse failure past here).
    let _ = r.ue(); // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue();
    let separate_colour_plane = if chroma_format_idc == 3 {
        r.bit() != 0
    } else {
        false
    };
    let w = r.ue();
    let h = r.ue();
    let (mut conf_l, mut conf_r, mut conf_t, mut conf_b) = (0u32, 0u32, 0u32, 0u32);
    if r.bit() != 0 {
        // conformance_window_flag
        conf_l = r.ue();
        conf_r = r.ue();
        conf_t = r.ue();
        conf_b = r.ue();
    }
    let bit_depth_luma_minus8 = r.ue();
    if !r.ok() || chroma_format_idc > 3 || w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Some(info);
    }

    let chroma_array_type = if separate_colour_plane {
        0
    } else {
        chroma_format_idc
    };
    let sub_w: u64 = if chroma_array_type == 1 || chroma_array_type == 2 {
        2
    } else {
        1
    };
    let sub_h: u64 = if chroma_array_type == 1 { 2 } else { 1 };
    let cw = (u64::from(conf_l) + u64::from(conf_r)) * sub_w;
    let ch = (u64::from(conf_t) + u64::from(conf_b)) * sub_h;
    if cw < u64::from(w) && ch < u64::from(h) {
        info.width = w - cw as u32;
        info.height = h - ch as u32;
    }
    if bit_depth_luma_minus8 <= 8 {
        info.bit_depth_luma = (8 + bit_depth_luma_minus8) as u8;
    }
    Some(info)
}

/// Parses an H.265 VPS NAL (`nal` starts at the 2-byte NAL header of type 32, without start code).
pub fn parse_h265_vps(nal: &[u8]) -> Option<H265StreamInfo> {
    if nal.len() < 4 || ((nal[0] >> 1) & 0x3F) != 32 {
        return None;
    }
    let mut rbsp = [0u8; 128];
    let n = to_rbsp(nal, 2, &mut rbsp);
    let mut r = BitReader::new(&rbsp[..n]);
    let mut info = H265StreamInfo::default();
    r.skip(4); // vps_video_parameter_set_id
    r.skip(2); // vps_base_layer_internal_flag, vps_base_layer_available_flag
    r.skip(6); // vps_max_layers_minus1
    let max_sub_layers_minus1 = r.bits(3);
    r.skip(1); // vps_temporal_id_nesting_flag
    r.skip(16); // vps_reserved_0xffff_16bits
    if max_sub_layers_minus1 > 6 || !read_h265_ptl(&mut r, max_sub_layers_minus1, &mut info) {
        return None;
    }
    Some(info)
}

/// Scans one Annex-B access unit up to its first slice.
pub fn scan_access_unit<'a>(b: &'a [u8], codec: VideoCodec) -> VideoAuScan<'a> {
    let mut out = VideoAuScan::default();
    let hevc = codec == VideoCodec::H265;
    let mut pos = 0usize;
    let mut ps_start = 0usize;
    let mut ps_kind = 0u8; // 1 = SPS, 2 = VPS (H.265)

    let close_param_set = |out: &mut VideoAuScan<'a>, kind: &mut u8, start: usize, end: usize| {
        if *kind == 1 {
            out.sps = &b[start..end];
        } else if *kind == 2 {
            out.vps = &b[start..end];
        }
        *kind = 0;
    };

    while pos < b.len() {
        let prefix = match_start_code(b, pos);
        if prefix == 0 {
            pos += 1;
            continue;
        }
        close_param_set(&mut out, &mut ps_kind, ps_start, pos);
        let hdr = pos + prefix;
        if hdr >= b.len() || (hevc && hdr + 1 >= b.len()) {
            break;
        }
        let nal_type = nal_type_at(b, hdr, codec);
        let is_slice = if hevc {
            is_h265_vcl(nal_type)
        } else {
            (1..=5).contains(&nal_type)
        };
        if is_slice {
            out.has_slice = true;
            out.idr = if hevc {
                is_h265_idr(nal_type)
            } else {
                nal_type == 5
            };
            return out; // Everything we need precedes the first slice.
        }
        let is_sps = if hevc { nal_type == 33 } else { nal_type == 7 };
        let is_vps = hevc && nal_type == 32;
        if is_sps && out.sps.is_empty() {
            ps_start = hdr;
            ps_kind = 1;
        } else if is_vps && out.vps.is_empty() {
            ps_start = hdr;
            ps_kind = 2;
        }
        pos = hdr + 1;
    }

    close_param_set(&mut out, &mut ps_kind, ps_start, b.len());
    out
}

pub fn scan_h264_access_unit(annex_b: &[u8]) -> H264AuScan<'_> {
    scan_access_unit(annex_b, VideoCodec::H264)
}

/// Caches the latest Annex-B parameter sets (H.264 SPS/PPS, H.265 VPS/SPS/PPS) and prepends
/// them before keyframe access units that do not carry them.
#[derive(Debug, Clone)]
pub struct VideoRelayCache {
    codec: VideoCodec,
    cached_config: Vec<u8>,
    waiting_for_idr: bool,
    lossy_forwarded: u64,
}

pub type H264RelayCache = VideoRelayCache;

impl Default for VideoRelayCache {
    fn default() -> Self {
        Self::new(VideoCodec::H264)
    }
}

impl VideoRelayCache {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            cached_config: Vec::new(),
            waiting_for_idr: true,
            lossy_forwarded: 0,
        }
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Switches the codec (drops cached parameter sets and waits for a keyframe again).
    pub fn set_codec(&mut self, codec: VideoCodec) {
        if codec == self.codec {
            return;
        }
        self.codec = codec;
        self.reset();
    }

    pub fn set_config(&mut self, config_bytes: &[u8]) {
        if config_bytes.is_empty() {
            return;
        }
        let info = inspect_annex_b(config_bytes, to_remoteplay_codec(self.codec));
        if !info.valid || !info.has_config {
            return;
        }
        self.cached_config.clear();
        self.cached_config.extend_from_slice(config_bytes);
    }

    pub fn reset(&mut self) {
        self.cached_config.clear();
        self.waiting_for_idr = true;
    }

    pub fn require_keyframe(&mut self) {
        self.waiting_for_idr = true;
    }

    pub fn has_config(&self) -> bool {
        !self.cached_config.is_empty()
    }

    pub fn waiting_for_idr(&self) -> bool {
        self.waiting_for_idr
    }

    pub fn cached_config(&self) -> &[u8] {
        &self.cached_config
    }

    pub fn lossy_frames_forwarded(&self) -> u64 {
        self.lossy_forwarded
    }

    /// Returns Annex-B bytes ready to send over RTP, or `None` if waiting for the first
    /// keyframe / parameter sets or if the input is malformed. `lost_or_recovered` does not
    /// gate (desktop player behaviour); it is only counted.
    pub fn process_access_unit(
        &mut self,
        access_unit: &[u8],
        is_idr: bool,
        lost_or_recovered: bool,
    ) -> Option<Vec<u8>> {
        if access_unit.is_empty() {
            return None;
        }
        let info = inspect_annex_b(access_unit, to_remoteplay_codec(self.codec));
        if !info.valid || !info.has_picture {
            return None;
        }

        let effective_idr = is_idr || info.idr;
        if self.waiting_for_idr && !effective_idr {
            return None;
        }

        if effective_idr && !info.has_config {
            if self.cached_config.is_empty() {
                self.waiting_for_idr = true;
                return None;
            }
            let mut combined = Vec::with_capacity(self.cached_config.len() + access_unit.len());
            combined.extend_from_slice(&self.cached_config);
            combined.extend_from_slice(access_unit);
            self.waiting_for_idr = false;
            return Some(combined);
        }

        if lost_or_recovered && !effective_idr {
            self.lossy_forwarded += 1;
        }
        self.waiting_for_idr = false;
        Some(access_unit.to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnnexBTestFrame {
    /// Non-empty when parameter sets were seen for this frame.
    pub config_bytes: Vec<u8>,
    pub frame_bytes: Vec<u8>,
    pub is_idr: bool,
}

/// Splits a raw Annex-B bytestream into per-frame access units (used by `--deneme-kaynak`).
pub fn split_annex_b_frames(stream: &[u8], codec: VideoCodec) -> Vec<AnnexBTestFrame> {
    let mut frames = Vec::new();
    let hevc = codec == VideoCodec::H265;
    let nals = find_nals(stream, codec);
    if nals.is_empty() {
        return frames;
    }

    let mut pending_config = Vec::new();
    let mut current_au = Vec::new();
    let mut current_has_slice = false;
    let mut current_is_idr = false;

    let flush_au = |frames: &mut Vec<AnnexBTestFrame>,
                    pending_config: &mut Vec<u8>,
                    current_au: &mut Vec<u8>,
                    current_has_slice: &mut bool,
                    current_is_idr: &mut bool| {
        if !*current_has_slice || current_au.is_empty() {
            return;
        }
        frames.push(AnnexBTestFrame {
            config_bytes: std::mem::take(pending_config),
            frame_bytes: std::mem::take(current_au),
            is_idr: *current_is_idr,
        });
        *current_has_slice = false;
        *current_is_idr = false;
    };

    for nal in nals {
        let slice = &stream[nal.start_offset..nal.end_offset];
        let aud = if hevc {
            nal.nal_type == 35
        } else {
            nal.nal_type == 9
        };
        let config = if hevc {
            (32..=34).contains(&nal.nal_type)
        } else {
            nal.nal_type == 7 || nal.nal_type == 8
        };
        let is_slice = if hevc {
            is_h265_vcl(nal.nal_type)
        } else {
            (1..=5).contains(&nal.nal_type)
        };
        let idr = if hevc {
            is_h265_idr(nal.nal_type)
        } else {
            nal.nal_type == 5
        };

        if aud {
            flush_au(
                &mut frames,
                &mut pending_config,
                &mut current_au,
                &mut current_has_slice,
                &mut current_is_idr,
            );
            continue;
        }
        if config {
            if current_has_slice {
                flush_au(
                    &mut frames,
                    &mut pending_config,
                    &mut current_au,
                    &mut current_has_slice,
                    &mut current_is_idr,
                );
            }
            pending_config.extend_from_slice(slice);
            continue;
        }
        // HEVC prefix SEI (39): starts the next access unit.
        if hevc && nal.nal_type == 39 && current_has_slice {
            flush_au(
                &mut frames,
                &mut pending_config,
                &mut current_au,
                &mut current_has_slice,
                &mut current_is_idr,
            );
        }
        if is_slice && current_has_slice {
            // H.264: first_mb_in_slice == 0; H.265: first_slice_segment_in_pic_flag (MSB after 2-byte header).
            let at = nal.payload_offset + if hevc { 2 } else { 1 };
            let first_slice_of_pic = at < nal.end_offset && (stream[at] & 0x80) != 0;
            // An IDR is not a new picture by itself (sliced threads produce multiple type-5 slices).
            if first_slice_of_pic {
                flush_au(
                    &mut frames,
                    &mut pending_config,
                    &mut current_au,
                    &mut current_has_slice,
                    &mut current_is_idr,
                );
            }
        }
        current_au.extend_from_slice(slice);
        if is_slice {
            current_has_slice = true;
            if idr {
                current_is_idr = true;
            }
        }
    }

    flush_au(
        &mut frames,
        &mut pending_config,
        &mut current_au,
        &mut current_has_slice,
        &mut current_is_idr,
    );
    frames
}
