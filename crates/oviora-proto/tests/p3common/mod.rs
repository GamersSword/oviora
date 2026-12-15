//! Helpers shared by the part 3 golden vector tests (mirrors `h_common.c` of the C harness).
#![allow(dead_code)]

use oviora_proto::types::base64_decode;
use serde_json::Value;

pub const FNV_INIT: u64 = 0xcbf2_9ce4_8422_2325;

pub fn fnv64_update(mut h: u64, buf: &[u8]) -> u64 {
    for &b in buf {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub fn fnv64(buf: &[u8]) -> u64 {
    fnv64_update(FNV_INIT, buf)
}

/// `#` + FNV-1a 64 hex, as the C harness writes hashes.
pub fn hash_str(buf: &[u8]) -> String {
    format!("#{:016x}", fnv64(buf))
}

/// SplitMix64, identical to the harness' `rng_next`.
pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn fill(&mut self, out: &mut [u8]) {
        for b in out {
            *b = self.next_u64() as u8;
        }
    }
}

pub fn b64s(s: &str) -> Vec<u8> {
    base64_decode(s).expect("valid base64 in vector file")
}

pub fn b64(v: &Value) -> Vec<u8> {
    b64s(v.as_str().expect("string"))
}

/// Compares `actual` with a vector field holding either base64 bytes or a `#` hash.
pub fn check_bytes_or_hash(expected: &Value, actual: &[u8], what: &str) {
    let s = expected.as_str().expect("string");
    if let Some(h) = s.strip_prefix('#') {
        assert_eq!(
            format!("{:016x}", fnv64(actual)),
            h,
            "{what}: hash mismatch"
        );
    } else {
        assert_eq!(actual, b64s(s).as_slice(), "{what}: bytes mismatch");
    }
}

/// Same as [`check_bytes_or_hash`] for a plain string.
pub fn bytes_or_hash_matches(expected: &str, actual: &[u8]) -> bool {
    if let Some(h) = expected.strip_prefix('#') {
        format!("{:016x}", fnv64(actual)) == h
    } else {
        actual == b64s(expected).as_slice()
    }
}

pub fn u64_of(v: &Value) -> u64 {
    v.as_u64()
        .unwrap_or_else(|| panic!("number expected, got {v}"))
}
