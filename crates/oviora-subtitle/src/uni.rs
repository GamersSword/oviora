//! Qt's text model, reproduced: a QString is UTF-16 and most of the C++ code looks at single UTF-16 units
//! (`for (QChar c : s)`), so the port works on `[u16]` too. Character classes and case mappings come from
//! `tables.rs`, dumped from Qt 6.8.3 (QChar) and the PCRE2 it bundles (QRegularExpression), so they match the
//! app's Unicode version exactly rather than Rust's.

use crate::tables;
use std::collections::HashSet;
use std::sync::OnceLock;

/// A QString
pub type U16 = Vec<u16>;

// Flag bits of tables::FLAGS
const LETTER: u16 = 1;
const LETTER_OR_NUMBER: u16 = 2;
const DIGIT: u16 = 4;
const LOWER: u16 = 8;
const UPPER: u16 = 16;
const SPACE: u16 = 32;
const PCRE_LN: u16 = 64;
const PCRE_ND: u16 = 128;
const PCRE_LL: u16 = 256;
const ODD: u16 = 512;
// 1024: `[\p{L}\p{N}]` without UseUnicodePropertiesOption (the harness checks it equals PCRE_LN; unused)

fn bmp_flags() -> &'static [u16] {
    static BMP: OnceLock<Vec<u16>> = OnceLock::new();
    BMP.get_or_init(|| {
        let mut v = vec![0u16; 0x10000];
        for &(a, b, f) in tables::FLAGS {
            if a > 0xFFFF {
                break;
            }
            for slot in &mut v[a as usize..=(b.min(0xFFFF) as usize)] {
                *slot = f;
            }
        }
        v
    })
}

fn flags(cp: u32) -> u16 {
    if cp <= 0xFFFF {
        return bmp_flags()[cp as usize];
    }
    let i = tables::FLAGS.partition_point(|&(_, b, _)| b < cp);
    match tables::FLAGS.get(i) {
        Some(&(a, _, f)) if a <= cp => f,
        _ => 0,
    }
}

// QChar predicates (on a UTF-16 unit or a code point, as the C++ calls them)
pub fn is_letter(cp: u32) -> bool {
    flags(cp) & LETTER != 0
}
pub fn is_letter_or_number(cp: u32) -> bool {
    flags(cp) & LETTER_OR_NUMBER != 0
}
pub fn is_digit(cp: u32) -> bool {
    flags(cp) & DIGIT != 0
}
pub fn is_lower(cp: u32) -> bool {
    flags(cp) & LOWER != 0
}
pub fn is_upper(cp: u32) -> bool {
    flags(cp) & UPPER != 0
}
pub fn is_space(cp: u32) -> bool {
    flags(cp) & SPACE != 0
}

// PCRE2 classes as QRegularExpression matches them (on code points)
/// `[\p{L}\p{N}]`
pub fn pcre_letter_or_number(cp: u32) -> bool {
    flags(cp) & PCRE_LN != 0
}
/// `\d` with UseUnicodePropertiesOption
pub fn pcre_ucp_digit(cp: u32) -> bool {
    flags(cp) & PCRE_ND != 0
}
/// `[\p{Ll}]` with CaseInsensitiveOption | UseUnicodePropertiesOption
pub fn pcre_caseless_ll(cp: u32) -> bool {
    flags(cp) & PCRE_LL != 0
}
/// SubtitleText.cpp's `odd` class in submitReason
pub fn pcre_odd(cp: u32) -> bool {
    flags(cp) & ODD != 0
}
/// `\s` without UseUnicodePropertiesOption: ASCII white space only
pub fn pcre_space(u: u16) -> bool {
    matches!(u, 9..=13 | 32)
}

fn map(table: &[(u32, u32)], cp: u32) -> u32 {
    match table.binary_search_by_key(&cp, |&(a, _)| a) {
        Ok(i) => table[i].1,
        Err(_) => cp,
    }
}

/// QChar::toLower (simple mapping)
pub fn char_lower(cp: u32) -> u32 {
    map(tables::LOWER, cp)
}
/// QChar::toUpper (simple mapping)
pub fn char_upper(cp: u32) -> u32 {
    map(tables::UPPER, cp)
}
/// QChar::toCaseFolded
pub fn char_fold(cp: u32) -> u32 {
    map(tables::FOLD, cp)
}
/// QChar::toLower on one UTF-16 unit
pub fn unit_lower(u: u16) -> u16 {
    char_lower(u32::from(u)) as u16
}
/// QChar::toUpper on one UTF-16 unit
pub fn unit_upper(u: u16) -> u16 {
    char_upper(u32::from(u)) as u16
}

pub fn is_high(u: u16) -> bool {
    (0xD800..0xDC00).contains(&u)
}
pub fn is_low(u: u16) -> bool {
    (0xDC00..0xE000).contains(&u)
}

/// Code points of a QString with their unit offsets; a lone surrogate stands for itself (as PCRE2 never sees one
/// from valid input, and Qt's iterators keep it)
pub fn code_points(s: &[u16]) -> Vec<(usize, u32)> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let u = s[i];
        if is_high(u) && i + 1 < s.len() && is_low(s[i + 1]) {
            out.push((
                i,
                0x10000 + ((u32::from(u) - 0xD800) << 10) + (u32::from(s[i + 1]) - 0xDC00),
            ));
            i += 2;
        } else {
            out.push((i, u32::from(u)));
            i += 1;
        }
    }
    out
}

/// The code point starting at unit `i` and its length in units
pub fn cp_at(s: &[u16], i: usize) -> (u32, usize) {
    let u = s[i];
    if is_high(u) && i + 1 < s.len() && is_low(s[i + 1]) {
        (
            0x10000 + ((u32::from(u) - 0xD800) << 10) + (u32::from(s[i + 1]) - 0xDC00),
            2,
        )
    } else {
        (u32::from(u), 1)
    }
}

/// The code point ending just before unit `i`
pub fn cp_before(s: &[u16], i: usize) -> u32 {
    let u = s[i - 1];
    if is_low(u) && i >= 2 && is_high(s[i - 2]) {
        0x10000 + ((u32::from(s[i - 2]) - 0xD800) << 10) + (u32::from(u) - 0xDC00)
    } else {
        u32::from(u)
    }
}

/// Appends a code point as QString does (QChar::highSurrogate / lowSurrogate, no validation: QString::fromUcs4)
pub fn push_cp(out: &mut U16, cp: u32) {
    if cp >= 0x10000 {
        out.push(((cp >> 10).wrapping_add(0xD7C0)) as u16);
        out.push((cp % 0x400 + 0xDC00) as u16);
    } else {
        out.push(cp as u16);
    }
}

fn convert_case(s: &[u16], simple: &[(u32, u32)], full: &[(u32, &[u16])]) -> U16 {
    let mut out = U16::with_capacity(s.len());
    for (_, cp) in code_points(s) {
        if let Ok(i) = full.binary_search_by_key(&cp, |&(a, _)| a) {
            out.extend_from_slice(full[i].1);
        } else {
            push_cp(&mut out, map(simple, cp));
        }
    }
    out
}

/// QString::toLower (full mapping: İ becomes i + combining dot)
pub fn to_lower(s: &[u16]) -> U16 {
    convert_case(s, tables::LOWER, tables::LOWER_FULL)
}
/// QString::toUpper (full mapping: ß becomes SS)
pub fn to_upper(s: &[u16]) -> U16 {
    convert_case(s, tables::UPPER, tables::UPPER_FULL)
}

/// Code-point-wise case folding (Qt's Qt::CaseInsensitive comparisons)
fn folded(s: &[u16]) -> U16 {
    let mut out = U16::with_capacity(s.len());
    for (_, cp) in code_points(s) {
        push_cp(&mut out, char_fold(cp));
    }
    out
}

/// QString::trimmed
pub fn trimmed(s: &[u16]) -> &[u16] {
    let mut a = 0;
    let mut b = s.len();
    while a < b && is_space(u32::from(s[a])) {
        a += 1;
    }
    while b > a && is_space(u32::from(s[b - 1])) {
        b -= 1;
    }
    &s[a..b]
}

/// QString::simplified
pub fn simplified(s: &[u16]) -> U16 {
    let mut out = U16::with_capacity(s.len());
    for part in s
        .split(|&u| is_space(u32::from(u)))
        .filter(|p| !p.is_empty())
    {
        if !out.is_empty() {
            out.push(u16::from(b' '));
        }
        out.extend_from_slice(part);
    }
    out
}

pub fn find(hay: &[u16], needle: &[u16]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

pub fn contains(hay: &[u16], needle: &[u16]) -> bool {
    find(hay, needle).is_some()
}

/// QString::contains(..., Qt::CaseInsensitive)
pub fn contains_ci(hay: &[u16], needle: &[u16]) -> bool {
    contains(&folded(hay), &folded(needle))
}

/// QString::compare(..., Qt::CaseInsensitive) == 0
pub fn equals_ci(a: &[u16], b: &[u16]) -> bool {
    folded(a) == folded(b)
}

/// Whether pattern character `p` matches subject character `c` in a caseless PCRE2 pattern
pub fn pcre_caseless_eq(p: u32, c: u32) -> bool {
    static SET: OnceLock<HashSet<(u32, u32)>> = OnceLock::new();
    p == c
        || SET
            .get_or_init(|| tables::CASELESS.iter().copied().collect())
            .contains(&(p, c))
}

/// UTF-8 to QString (QString::fromUtf8 of valid text)
pub fn utf16(s: &str) -> U16 {
    s.encode_utf16().collect()
}

/// QString to UTF-8; a lone surrogate becomes U+FFFD
pub fn string(s: &[u16]) -> String {
    String::from_utf16_lossy(s)
}

/// QString::split(' ', Qt::SkipEmptyParts)
pub fn split_skip_empty(s: &[u16], sep: u16) -> Vec<&[u16]> {
    s.split(|&u| u == sep).filter(|p| !p.is_empty()).collect()
}

pub fn ends_with(s: &[u16], tail: &[u16]) -> bool {
    s.len() >= tail.len() && &s[s.len() - tail.len()..] == tail
}

/// QString::number(int)
pub fn number(n: i64) -> U16 {
    utf16(&n.to_string())
}
