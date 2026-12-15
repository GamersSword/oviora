//! The pure parts of TranslationMemory.cpp (the shared translation memory on the Oviora server): the line key
//! every client computes the same way, and the game key.

use crate::uni::{self, U16};
use sha2::{Digest, Sha256};

/// TranslationMemory::lineSha: 1) Unicode lower case, 2) every run of characters that are not letters or digits
/// becomes one space, 3) trimmed, 4) SHA-256 of the UTF-8 bytes as lower case hex. Must match the server and the
/// Android app. "" when the line is too short to share.
pub fn line_sha16(english: &[u16]) -> String {
    let lower = uni::to_lower(english);
    let mut norm = U16::with_capacity(lower.len());
    let mut space = false;
    let mut i = 0;
    while i < lower.len() {
        let c = lower[i];
        if uni::is_high(c) && i + 1 < lower.len() {
            // QChar::surrogateToUcs4, as computed by Qt (no check of the second unit)
            let cp = (u32::from(c) << 10)
                .wrapping_add(u32::from(lower[i + 1]))
                .wrapping_sub(0x35F_DC00);
            if uni::is_letter_or_number(cp) {
                norm.push(c);
                norm.push(lower[i + 1]);
                i += 2;
                space = false;
                continue;
            }
            i += 1;
        } else if uni::is_letter_or_number(u32::from(c)) {
            norm.push(c);
            space = false;
            i += 1;
            continue;
        }
        if !space && !norm.is_empty() {
            norm.push(0x20);
        }
        space = true;
        i += 1;
    }
    let norm = uni::trimmed(&norm);
    if norm.len() < 2 {
        return String::new();
    }
    let digest = Sha256::digest(uni::string(norm).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn line_sha(english: &str) -> String {
    line_sha16(&uni::utf16(english))
}

/// `^[A-Za-z]{4}\d{5}$` (`$` also matches before a final line feed)
fn title_id(s: &[u16]) -> bool {
    let body = match s.len() {
        9 => s,
        10 if s[9] == 0x0A => &s[..9],
        _ => return false,
    };
    body[..4]
        .iter()
        .all(|&u| (0x41..=0x5A).contains(&u) || (0x61..=0x7A).contains(&u))
        && body[4..].iter().all(|&u| (0x30..=0x39).contains(&u))
}

/// The game key of TranslationMemory::setGame (the server's normalization): a title id in capitals; a game known
/// only by its name as the name in lower case (at most 64 UTF-16 units, which may split a surrogate pair exactly
/// as QString::left does); "genel" when nothing is known
pub fn game_key16(title: &[u16]) -> U16 {
    if title_id(title) {
        return uni::to_upper(title);
    }
    let name = uni::to_lower(&uni::simplified(title));
    let name = &name[..name.len().min(64)];
    if name.is_empty() {
        uni::utf16("genel")
    } else {
        name.to_vec()
    }
}

/// game_key16 as UTF-8 (a split surrogate pair at the 64-unit cut becomes U+FFFD)
pub fn game_key(title: &str) -> String {
    uni::string(&game_key16(&uni::utf16(title)))
}
