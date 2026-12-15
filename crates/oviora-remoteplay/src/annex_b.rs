//! Annex-B NAL unit inspection for H.264 and H.265/H.265-HDR streams.
//! Mirrors `src/remoteplay/AnnexB.cpp` line-for-line.

use crate::types::{Codec, NalInfo};

/// Inspects an Annex-B byte stream for picture, config (SPS/PPS/VPS), and clean IDR NAL units.
///
/// H.265 CRA (NAL type 21) is intentionally NOT considered a clean IDR.
pub fn inspect_annex_b(b: &[u8], codec: Codec) -> NalInfo {
    let mut out = NalInfo::default();
    let mut pos = 0usize;
    let mut any = false;
    while pos + 3 <= b.len() {
        let mut prefix = 0usize;
        if b[pos] == 0 && b[pos + 1] == 0 {
            if b[pos + 2] == 1 {
                prefix = 3;
            } else if pos + 4 <= b.len() && b[pos + 2] == 0 && b[pos + 3] == 1 {
                prefix = 4;
            }
        }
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
        match codec {
            Codec::H264 => {
                let nal_type = b[h] & 31;
                if nal_type == 0 || nal_type > 23 {
                    return NalInfo::default();
                }
                out.has_picture |= (1..=5).contains(&nal_type);
                out.idr |= nal_type == 5;
                out.has_config |= nal_type == 7 || nal_type == 8;
                any = true;
                pos = h + 1;
            }
            Codec::H265 | Codec::H265Hdr => {
                // nuh_temporal_id_plus1 != 0
                if h + 1 >= b.len() || (b[h + 1] & 7) == 0 {
                    return NalInfo::default();
                }
                let nal_type = (b[h] >> 1) & 63;
                out.has_picture |= nal_type <= 31;
                out.idr |= nal_type == 19 || nal_type == 20;
                out.has_config |= matches!(nal_type, 32..=34);
                any = true;
                pos = h + 2;
            }
        }
    }
    out.valid = any;
    out
}
