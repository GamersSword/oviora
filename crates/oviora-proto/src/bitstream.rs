//! H.264 / H.265 SPS and slice header inspection (`bitstream.c` + Mesa's `vl_rbsp.h`).
//!
//! The video receiver needs three things from the bitstream: `log2_max_frame_num_minus4` /
//! `log2_max_pic_order_cnt_lsb_minus4` from the stream header, the slice type and reference frame
//! of each frame, and (H.265 only) rewriting the first `used_by_curr_pic_s0_flag` so a P frame
//! points at a reference frame the decoder still has.
//!
//! The reader is a literal port of `vl_vlc` / `vl_rbsp` including their quirks (the doubled
//! `bytes_left` count in `vl_vlc_bits_left`, emulation prevention bytes removed from the bit
//! buffer only, the reference frame rewrite addressing the raw bytes behind the read pointer), so
//! results match the C code bit for bit. Buffers are assumed to start 4-byte aligned, as the C
//! callers' heap buffers do. Unlike the C code, an Exp-Golomb code longer than 31 zero bits fails
//! the parse instead of looping forever on a zero tail.

use crate::types::Codec;

/// Mesa `struct vl_vlc` over a byte slice (`data` / `end` are offsets into `input`).
#[derive(Clone)]
struct Vlc<'a> {
    buffer: u64,
    invalid_bits: i32,
    data: usize,
    end: usize,
    input: &'a [u8],
    bytes_left: u32,
}

impl<'a> Vlc<'a> {
    fn new(input: &'a [u8], size: usize) -> Self {
        let size = size.min(input.len());
        let mut vlc = Self {
            buffer: 0,
            invalid_bits: 32,
            data: 0,
            end: size,
            input,
            bytes_left: size as u32,
        };
        vlc.align_data_ptr();
        vlc.fillbits();
        vlc
    }

    fn align_data_ptr(&mut self) {
        // Offsets stand in for pointers into a 4-byte aligned allocation.
        while self.data != self.end && (self.data & 3) != 0 {
            self.buffer |=
                u64::from(self.input[self.data]).wrapping_shl((24 + self.invalid_bits) as u32);
            self.data += 1;
            self.invalid_bits -= 8;
        }
    }

    fn fillbits(&mut self) {
        while self.invalid_bits > 0 {
            let bytes_left = self.end - self.data;
            if bytes_left == 0 {
                return;
            }
            if bytes_left >= 4 {
                let d = &self.input[self.data..self.data + 4];
                let value = u64::from(u32::from_be_bytes([d[0], d[1], d[2], d[3]]));
                self.buffer |= value.wrapping_shl(self.invalid_bits as u32);
                self.data += 4;
                self.invalid_bits -= 32;
                break;
            }
            while self.data < self.end {
                self.buffer |=
                    u64::from(self.input[self.data]).wrapping_shl((24 + self.invalid_bits) as u32);
                self.data += 1;
                self.invalid_bits -= 8;
            }
        }
    }

    #[inline]
    fn valid_bits(&self) -> u32 {
        (32 - self.invalid_bits) as u32
    }

    fn bits_left(&self) -> u32 {
        let bytes_left = ((self.end - self.data) as u32).wrapping_add(self.bytes_left);
        bytes_left.wrapping_mul(8).wrapping_add(self.valid_bits())
    }

    #[inline]
    fn peekbits(&self, num_bits: u32) -> u32 {
        self.buffer.wrapping_shr(64u32.wrapping_sub(num_bits)) as u32
    }

    #[inline]
    fn eatbits(&mut self, num_bits: u32) {
        self.buffer = self.buffer.wrapping_shl(num_bits);
        self.invalid_bits += num_bits as i32;
    }

    #[inline]
    fn get_uimsbf(&mut self, num_bits: u32) -> u32 {
        let value = self.peekbits(num_bits);
        self.eatbits(num_bits);
        value
    }

    fn search_byte(&mut self, mut num_bits: u32, value: u8) -> bool {
        while self.valid_bits() > 0 {
            if self.peekbits(8) == u32::from(value) {
                self.fillbits();
                return true;
            }
            self.eatbits(8);
            if num_bits != u32::MAX {
                num_bits = num_bits.wrapping_sub(8);
                if num_bits == 0 {
                    return false;
                }
            }
        }
        loop {
            if self.data == self.end {
                return false;
            }
            if self.input[self.data] == value {
                self.align_data_ptr();
                self.fillbits();
                return true;
            }
            self.data += 1;
            if num_bits != u32::MAX {
                num_bits = num_bits.wrapping_sub(8);
                if num_bits == 0 {
                    self.align_data_ptr();
                    return false;
                }
            }
        }
    }

    fn removebits(&mut self, pos: u32, num_bits: u32) {
        let lo = (self.buffer & u64::MAX.wrapping_shr(pos + num_bits)).wrapping_shl(num_bits);
        let hi = self.buffer & u64::MAX.wrapping_shl(64u32.wrapping_sub(pos));
        self.buffer = lo | hi;
        self.invalid_bits += num_bits as i32;
    }

    fn limit(&mut self, bits_left: u32) {
        self.fillbits();
        if bits_left < self.valid_bits() {
            self.invalid_bits = 32 - bits_left as i32;
            self.buffer &= u64::MAX.wrapping_shl((self.invalid_bits + 32) as u32);
            self.end = self.data;
            self.bytes_left = 0;
        } else {
            self.bytes_left = (bits_left - self.valid_bits()) / 8;
            let avail = (self.end - self.data) as u32;
            if self.bytes_left < avail {
                self.end = self.data + self.bytes_left as usize;
                self.bytes_left = 0;
            } else {
                self.bytes_left -= avail;
            }
        }
    }
}

/// Mesa `struct vl_rbsp`: a NAL unit reader that strips emulation prevention bytes.
struct Rbsp<'a> {
    nal: Vlc<'a>,
    escaped: u32,
}

impl<'a> Rbsp<'a> {
    fn new(nal: &mut Vlc<'a>, num_bits: u32) -> Self {
        let bits_left = nal.bits_left();
        let mut rbsp = Self {
            nal: nal.clone(),
            escaped: 0,
        };

        // Find the end of the NAL unit.
        while nal.search_byte(num_bits, 0x00) {
            if nal.peekbits(24) == 0x000001 || nal.peekbits(32) == 0x0000_0001 {
                rbsp.nal.limit(bits_left.wrapping_sub(nal.bits_left()));
                break;
            }
            nal.eatbits(8);
        }

        let valid = rbsp.nal.valid_bits();
        let mut i: u32 = 24;
        while i <= valid {
            if (rbsp.nal.peekbits(i) & 0x00ff_ffff) == 0x3 {
                rbsp.nal.removebits(i - 8, 8);
                i += 8;
            }
            i += 8;
        }

        let valid = rbsp.nal.valid_bits();
        rbsp.escaped = if valid >= 16 {
            16
        } else if valid >= 8 {
            8
        } else {
            0
        };
        rbsp
    }

    fn fillbits(&mut self) {
        let mut valid = self.nal.valid_bits();
        if valid >= 32 {
            return;
        }
        self.nal.fillbits();
        if self.nal.bits_left() < 24 {
            return;
        }
        valid = valid.wrapping_sub(self.escaped);
        self.escaped = 16;
        let mut bits = self.nal.valid_bits();
        let mut i = valid.wrapping_add(24);
        while i <= bits {
            if (self.nal.peekbits(i) & 0x00ff_ffff) == 0x3 {
                self.nal.removebits(i - 8, 8);
                self.escaped = bits.wrapping_sub(i);
                bits = bits.wrapping_sub(8);
                i = i.wrapping_add(8);
            }
            i = i.wrapping_add(8);
        }
    }

    fn u(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        self.fillbits();
        if n > 16 {
            self.fillbits();
        }
        self.nal.get_uimsbf(n)
    }

    /// Unsigned Exp-Golomb; `None` where the C code would spin on a zero tail.
    fn ue(&mut self) -> Option<u32> {
        let mut bits = 0u32;
        self.fillbits();
        while self.nal.get_uimsbf(1) == 0 {
            bits += 1;
            if bits > 31 {
                return None;
            }
        }
        Some(
            1u32.wrapping_shl(bits)
                .wrapping_sub(1)
                .wrapping_add(self.u(bits)),
        )
    }
}

fn skip_startcode(vlc: &mut Vlc<'_>) -> bool {
    vlc.fillbits();
    let mut i = 0;
    while i < 64 && vlc.bits_left() >= 32 {
        if vlc.peekbits(32) == 1 {
            break;
        }
        vlc.eatbits(8);
        vlc.fillbits();
        i += 1;
    }
    if vlc.peekbits(32) != 1 {
        return false;
    }
    vlc.eatbits(32);
    vlc.fillbits();
    true
}

/// Slice type reported by [`Bitstream::slice`] (`ChiakiBitstreamSliceType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SliceType {
    #[default]
    Unknown = 0,
    I = 1,
    P = 2,
}

/// Parsed slice header facts (`ChiakiBitstreamSlice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BitstreamSlice {
    pub slice_type: SliceType,
    /// Index of the referenced frame (`0xff` = none found for H.265).
    pub reference_frame: u32,
}

/// Codec-specific header state (`ChiakiBitstream`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bitstream {
    codec: Codec,
    /// `log2_max_frame_num_minus4` (H.264) or `log2_max_pic_order_cnt_lsb_minus4` (H.265);
    /// both live in the same union slot in C.
    log2_value: u32,
}

impl Bitstream {
    /// `chiaki_bitstream_init`.
    pub const fn new(codec: Codec) -> Self {
        Self {
            codec,
            log2_value: 0,
        }
    }

    #[inline]
    pub const fn codec(&self) -> Codec {
        self.codec
    }

    #[inline]
    fn is_h264(&self) -> bool {
        self.codec == Codec::H264
    }

    /// The value parsed from the last header (`log2_max_frame_num_minus4` or
    /// `log2_max_pic_order_cnt_lsb_minus4`).
    #[inline]
    pub const fn sps_log2_value(&self) -> u32 {
        self.log2_value
    }

    /// Parses the SPS out of a stream header (`chiaki_bitstream_header`).
    pub fn header(&mut self, data: &[u8]) -> bool {
        self.log2_value = 0;
        if self.is_h264() {
            self.header_h264(data).unwrap_or(false)
        } else {
            self.header_h265(data).unwrap_or(false)
        }
    }

    /// Parses a frame's first slice header (`chiaki_bitstream_slice`).
    ///
    /// Returns `None` when the C function returns `false`. On partial parses the C code leaves
    /// fields of the caller's struct as they were; callers here start from a default slice.
    pub fn slice(&self, data: &[u8], slice: &mut BitstreamSlice) -> bool {
        if self.is_h264() {
            self.slice_h264(data, slice).unwrap_or(false)
        } else {
            self.slice_h265(data, slice).unwrap_or(false)
        }
    }

    /// Rewrites an H.265 P slice to use `reference_frame` (`chiaki_bitstream_slice_set_reference_frame`).
    pub fn slice_set_reference_frame(&self, data: &mut [u8], reference_frame: u32) -> bool {
        if self.is_h264() {
            return false;
        }
        self.slice_set_reference_frame_h265(data, reference_frame)
            .unwrap_or(false)
    }

    fn header_h264(&mut self, data: &[u8]) -> Option<bool> {
        let mut vlc = Vlc::new(data, data.len());
        if !skip_startcode(&mut vlc) {
            return Some(false);
        }
        vlc.eatbits(1); // forbidden_zero_bit
        vlc.eatbits(2); // nal_ref_idc
        let nal_unit_type = vlc.get_uimsbf(5);
        if nal_unit_type != 7 {
            return Some(false);
        }

        let mut rbsp = Rbsp::new(&mut vlc, u32::MAX);
        let profile_idc = rbsp.u(8);
        rbsp.u(6); // constraint_set_flags
        rbsp.u(2); // reserved_zero_2bits
        rbsp.u(8); // level_idc
        rbsp.ue()?; // seq_parameter_set_id

        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            if rbsp.ue()? == 3 {
                rbsp.u(1); // separate_colour_plane_flag
            }
            rbsp.ue()?; // bit_depth_luma_minus8
            rbsp.ue()?; // bit_depth_chroma_minus8
            rbsp.u(1); // qpprime_y_zero_transform_bypass_flag
            if rbsp.u(1) != 0 {
                // seq_scaling_matrix_present_flag
                return Some(false);
            }
        }

        self.log2_value = rbsp.ue()?;
        Some(self.log2_value <= 12)
    }

    fn header_h265(&mut self, data: &[u8]) -> Option<bool> {
        let mut vlc = Vlc::new(data, data.len());
        let nal_unit_type = loop {
            if !skip_startcode(&mut vlc) {
                return Some(false);
            }
            vlc.eatbits(1); // forbidden_zero_bit
            let nal_unit_type = vlc.get_uimsbf(6);
            vlc.eatbits(6); // nuh_layer_id
            vlc.eatbits(3); // nuh_temporal_id_plus1
            if nal_unit_type != 32 {
                break nal_unit_type;
            }
        };
        if nal_unit_type != 33 {
            return Some(false);
        }

        let mut rbsp = Rbsp::new(&mut vlc, u32::MAX);
        rbsp.u(4); // sps_video_parameter_set_id
        rbsp.u(3); // sps_max_sub_layers_minus1
        rbsp.u(1); // sps_temporal_id_nesting_flag
        rbsp.u(2); // general_profile_space
        rbsp.u(1); // general_tier_flag
        rbsp.u(5); // general_profile_idc
        rbsp.u(32); // general_profile_compatibility_flag[0-31]
        rbsp.u(1); // general_progressive_source_flag
        rbsp.u(1); // general_interlaced_source_flag
        rbsp.u(1); // general_non_packed_constraint_flag
        rbsp.u(1); // general_frame_only_constraint_flag
        rbsp.u(32);
        rbsp.u(11); // general_reserved_zero_43bits
        rbsp.u(1); // general_inbld_flag
        rbsp.u(8); // general_level_idc
        rbsp.ue()?; // sps_seq_parameter_set_id
        if rbsp.ue()? == 3 {
            rbsp.u(1); // separate_colour_plane_flag
        }
        rbsp.ue()?; // pic_width_in_luma_samples
        rbsp.ue()?; // pic_height_in_luma_samples
        if rbsp.u(1) != 0 {
            // conformance_window_flag
            rbsp.ue()?;
            rbsp.ue()?;
            rbsp.ue()?;
            rbsp.ue()?;
        }
        rbsp.ue()?; // bit_depth_luma_minus8
        rbsp.ue()?; // bit_depth_chroma_minus8

        self.log2_value = rbsp.ue()?;
        Some(self.log2_value <= 12)
    }

    fn slice_h264(&self, data: &[u8], slice: &mut BitstreamSlice) -> Option<bool> {
        let mut vlc = Vlc::new(data, data.len());
        if !skip_startcode(&mut vlc) {
            return Some(false);
        }
        vlc.eatbits(1); // forbidden_zero_bit
        vlc.eatbits(2); // nal_ref_idc
        let nal_unit_type = vlc.get_uimsbf(5);
        if nal_unit_type != 1 && nal_unit_type != 5 {
            return Some(false);
        }

        let mut rbsp = Rbsp::new(&mut vlc, u32::MAX);
        rbsp.ue()?; // first_mb_in_slice
        slice.slice_type = match rbsp.ue()? {
            0 | 5 => SliceType::P,
            2 | 7 => SliceType::I,
            _ => SliceType::Unknown,
        };

        if nal_unit_type == 1 {
            slice.reference_frame = 0;
            rbsp.ue()?; // pic_parameter_set_id
            rbsp.u(self.log2_value.wrapping_add(4)); // frame_num
            if rbsp.u(1) != 0 && rbsp.u(1) != 0 {
                rbsp.ue()?; // num_ref_idx_l0_active_minus1
            }
            if rbsp.u(1) != 0 {
                // ref_pic_list_modification_flag_l0
                let mut i = 0;
                let mut modification_of_pic_nums_idc = rbsp.ue()?;
                while i < 3 {
                    i += 1;
                    if modification_of_pic_nums_idc == 0 {
                        slice.reference_frame = rbsp.ue()?; // abs_diff_pic_num_minus1
                    } else if modification_of_pic_nums_idc < 3 {
                        rbsp.ue()?;
                    } else if modification_of_pic_nums_idc == 3 {
                        return Some(true);
                    } else {
                        break;
                    }
                    modification_of_pic_nums_idc = rbsp.ue()?;
                }
                return Some(false);
            }
        }
        Some(true)
    }

    fn slice_h265(&self, data: &[u8], slice: &mut BitstreamSlice) -> Option<bool> {
        let mut vlc = Vlc::new(data, data.len());
        if !skip_startcode(&mut vlc) {
            return Some(false);
        }
        vlc.eatbits(1); // forbidden_zero_bit
        let nal_unit_type = vlc.get_uimsbf(6);
        vlc.eatbits(6); // nuh_layer_id
        vlc.eatbits(3); // nuh_temporal_id_plus1
        if nal_unit_type != 1 && nal_unit_type != 20 {
            return Some(false);
        }

        let mut rbsp = Rbsp::new(&mut vlc, u32::MAX);
        let first_slice_segment_in_pic_flag = rbsp.u(1);
        if nal_unit_type == 20 {
            rbsp.u(1); // no_output_of_prior_pics_flag
        }
        rbsp.ue()?; // slice_pic_parameter_set_id
        if first_slice_segment_in_pic_flag == 0 {
            rbsp.ue()?; // slice_segment_address
        }
        slice.slice_type = match rbsp.ue()? {
            1 => SliceType::P,
            2 => SliceType::I,
            _ => SliceType::Unknown,
        };

        if nal_unit_type == 1 {
            slice.reference_frame = 0xff;
            rbsp.u(self.log2_value.wrapping_add(4)); // slice_pic_order_cnt_lsb
            if rbsp.u(1) == 0 {
                // short_term_ref_pic_set_sps_flag
                let num_negative_pics = rbsp.ue()?;
                if num_negative_pics > 16 {
                    return Some(false);
                }
                rbsp.ue()?; // num_positive_pics
                for i in 0..num_negative_pics {
                    rbsp.ue()?; // delta_poc_s0_minus1[i]
                    if rbsp.u(1) != 0 {
                        // used_by_curr_pic_s0_flag[i]
                        slice.reference_frame = i;
                        break;
                    }
                }
            }
        }
        Some(true)
    }

    fn slice_set_reference_frame_h265(
        &self,
        data: &mut [u8],
        reference_frame: u32,
    ) -> Option<bool> {
        // Read from a snapshot: the C code patches bytes already loaded into the bit buffer, so
        // later reads never see its own writes.
        let snapshot = data.to_vec();
        let mut vlc = Vlc::new(&snapshot, snapshot.len());
        if !skip_startcode(&mut vlc) {
            return Some(false);
        }
        vlc.eatbits(1); // forbidden_zero_bit
        let nal_unit_type = vlc.get_uimsbf(6);
        vlc.eatbits(6); // nuh_layer_id
        vlc.eatbits(3); // nuh_temporal_id_plus1
        if nal_unit_type != 1 {
            return Some(false);
        }

        let mut rbsp = Rbsp::new(&mut vlc, u32::MAX);
        let first_slice_segment_in_pic_flag = rbsp.u(1);
        rbsp.ue()?; // slice_pic_parameter_set_id
        if first_slice_segment_in_pic_flag == 0 {
            rbsp.ue()?; // slice_segment_address
        }
        if rbsp.ue()? != 1 {
            return Some(false); // not a P slice
        }
        rbsp.u(self.log2_value.wrapping_add(4)); // slice_pic_order_cnt_lsb
        if rbsp.u(1) == 0 {
            // short_term_ref_pic_set_sps_flag
            let num_negative_pics = rbsp.ue()?;
            if num_negative_pics > 16 {
                return Some(false);
            }
            rbsp.ue()?; // num_positive_pics
            for i in 0..num_negative_pics {
                rbsp.ue()?; // delta_poc_s0_minus1[i]
                let pos = rbsp.nal.data;
                // C writes the 8 bytes behind the read pointer; before the buffer start it would
                // corrupt memory, so stop there instead.
                if pos < 8 {
                    return Some(false);
                }
                let raw = &mut data[pos - 8..pos];
                let mut buffer = u64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]);
                let mask = 1u64.wrapping_shl((31 - rbsp.nal.invalid_bits) as u32);
                if i == reference_frame {
                    buffer |= mask;
                } else {
                    buffer &= !mask;
                }
                raw.copy_from_slice(&buffer.to_be_bytes());
                if i == reference_frame {
                    return Some(true);
                }
                rbsp.u(1); // used_by_curr_pic_s0_flag[i]
            }
        }
        Some(false)
    }
}
