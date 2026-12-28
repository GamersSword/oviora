//! The access key, the 6-digit pairing code and this PC's id.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

#[derive(Clone, Default)]
pub(crate) struct Keys {
    pub key: String,
    pub code: String,
    pub id: String,
}

impl Keys {
    pub fn new() -> Self {
        Self { key: random::<12>(), code: random_code(), id: random::<9>() }
    }
}

fn fill(buf: &mut [u8]) {
    // Without the system's random source no safe key can be made
    getrandom::fill(buf).expect("system random source");
}

fn random<const N: usize>() -> String {
    let mut raw = [0u8; N];
    fill(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// 100000..=999999, every number as likely
fn random_code() -> String {
    const RANGE: u32 = 900_000;
    loop {
        let mut raw = [0u8; 4];
        fill(&mut raw);
        let v = u32::from_le_bytes(raw);
        if v < u32::MAX - u32::MAX % RANGE {
            return (100_000 + v % RANGE).to_string();
        }
    }
}

/// Compared in constant time; an empty value never matches
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && !a.is_empty() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}
