//! Pure helpers of SubtitleTranslator.cpp: the HTML unescaping of Chrome's page translation, the local model's
//! `<think>` block, and the dictionaries (runtime/altyazi/sozluk/*.json) with their near-match lookup.

use crate::text::{levenshtein16, normalize_for_compare16, sentence_words16};
use crate::uni::{self, U16};
use std::collections::{BTreeSet, HashMap};

fn replace_all(s: &[u16], from: &str, to: &str) -> U16 {
    let from = uni::utf16(from);
    let to = uni::utf16(to);
    let mut out = U16::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(&from) {
            out.extend_from_slice(&to);
            i += from.len();
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// QString::toUInt(&ok, base) of a run of [0-9a-fA-F]
fn to_uint(digits: &[u16], base: u32) -> Option<u32> {
    let mut v: u64 = 0;
    for &u in digits {
        let d = char::from_u32(u32::from(u))?.to_digit(base)?;
        v = v * u64::from(base) + u64::from(d);
        if v > u64::from(u32::MAX) {
            return None;
        }
    }
    u32::try_from(v).ok()
}

/// htmlUnescaped: numeric character references (`&#39;`, `&#x27;`, decoded as QString::fromUcs4 does, without
/// any check), then &lt; &gt; &quot; &apos; &nbsp; &amp; in that order
pub fn html_unescaped16(t: &[u16]) -> U16 {
    let hex = |u: u16| matches!(u, 0x30..=0x39 | 0x41..=0x46 | 0x61..=0x66);
    let mut out = U16::with_capacity(t.len());
    let mut pos = 0;
    let mut i = 0;
    while i + 1 < t.len() {
        if t[i] != 0x26 || t[i + 1] != 0x23 {
            i += 1;
            continue;
        }
        // &#(x?)([0-9a-fA-F]+);
        let x = i + 2 < t.len() && t[i + 2] == 0x78;
        let ds = i + 2 + usize::from(x);
        let mut de = ds;
        while de < t.len() && hex(t[de]) {
            de += 1;
        }
        if de == ds || de >= t.len() || t[de] != 0x3B {
            i += 1;
            continue;
        }
        out.extend_from_slice(&t[pos..i]);
        match to_uint(&t[ds..de], if x { 16 } else { 10 }) {
            // QString::fromUcs4 runs Qt's UTF-32 decoder over the one value: a byte order mark (either order) at
            // its start is dropped, anything else is split into UTF-16 without a validity check
            Some(0xFEFF | 0xFFFE_0000) => {}
            Some(code) if code != 0 => uni::push_cp(&mut out, code),
            _ => out.extend_from_slice(&t[i..=de]),
        }
        pos = de + 1;
        i = pos;
    }
    out.extend_from_slice(&t[pos..]);
    let mut s = out;
    for (from, to) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ] {
        s = replace_all(&s, from, to);
    }
    s
}

/// html_unescaped16 as UTF-8 (a lone surrogate a reference produced becomes U+FFFD)
pub fn html_unescaped(t: &str) -> String {
    uni::string(&html_unescaped16(&uni::utf16(t)))
}

/// The local model's answer without its reasoning: `<think>.*</think>` (greedy, across lines) removed
pub fn strip_think16(s: &[u16]) -> U16 {
    let open = uni::utf16("<think>");
    let close = uni::utf16("</think>");
    let Some(start) = uni::find(s, &open) else {
        return s.to_vec();
    };
    let after = start + open.len();
    let last = s.windows(close.len()).rposition(|w| w == close.as_slice());
    match last {
        Some(c) if c >= after => {
            let mut out = s[..start].to_vec();
            out.extend_from_slice(&s[c + close.len()..]);
            out
        }
        _ => s.to_vec(),
    }
}

pub fn strip_think(s: &str) -> String {
    uni::string(&strip_think16(&uni::utf16(s)))
}

/// The dictionaries: {"English game text": "Turkish"} pairs, matched like the OCR text (letters and digits only),
/// with the near-match index of SubtitleTranslator::findInDictionary. Entries are indexed in the order they are
/// added (the app walks a QHash there, so its order for equally good near matches changes from run to run).
#[derive(Default)]
pub struct Dictionary {
    map: HashMap<U16, U16>,
    keys: Vec<U16>,
    by_prefix: HashMap<U16, Vec<usize>>,
    by_suffix: HashMap<U16, Vec<usize>>,
    word_counts: HashMap<U16, (u32, u32)>,
}

fn left(s: &[u16], n: usize) -> U16 {
    s[..s.len().min(n)].to_vec()
}
fn right(s: &[u16], n: usize) -> U16 {
    s[s.len() - s.len().min(n)..].to_vec()
}

impl Dictionary {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// One pair of a dictionary file (loadDictionaries): the first entry of a key wins; short keys and empty
    /// translations are skipped. Its English words count for `words()` either way.
    pub fn add16(&mut self, raw_key: &[u16], raw_value: &[u16]) {
        for w in sentence_words16(raw_key) {
            let lower = uni::to_lower(&w);
            let n = self.word_counts.entry(lower.clone()).or_insert((0, 0));
            if w == lower {
                n.0 += 1;
            }
            n.1 += 1;
        }
        let key = normalize_for_compare16(raw_key);
        let value = uni::trimmed(raw_value).to_vec();
        if key.len() < 2 || value.is_empty() || self.map.contains_key(&key) {
            return;
        }
        let idx = self.keys.len();
        self.by_prefix.entry(left(&key, 8)).or_default().push(idx);
        self.by_suffix.entry(right(&key, 8)).or_default().push(idx);
        self.keys.push(key.clone());
        self.map.insert(key, value);
    }

    pub fn add(&mut self, key: &str, value: &str) {
        self.add16(&uni::utf16(key), &uni::utf16(value));
    }

    /// The dictionaries' English words for the subtitle-likeness check (setExtraWords): words used in lower case
    /// at least a third of the time; names (nearly always written with a capital) do not count
    pub fn words16(&self) -> BTreeSet<U16> {
        self.word_counts
            .iter()
            .filter(|&(_, &(lower, all))| lower > 0 && lower * 3 >= all)
            .map(|(w, _)| w.clone())
            .collect()
    }

    pub fn words(&self) -> Vec<String> {
        self.words16().iter().map(|w| uni::string(w)).collect()
    }

    /// findInDictionary: the exact line, else (lines of 12+ letters) the closest key at least 90 % alike that
    /// shares its first or last 8 letters; empty when none
    pub fn find16(&self, text: &[u16]) -> U16 {
        if self.map.is_empty() {
            return U16::new();
        }
        let key = normalize_for_compare16(text);
        if let Some(v) = self.map.get(&key) {
            return v.clone();
        }
        if key.len() < 12 {
            return U16::new(); // short lines: a near match is likely a different line
        }
        let mut best: Option<&U16> = None;
        let mut best_score = 0.9;
        let mut consider = |idx: usize| {
            let candidate = &self.keys[idx];
            if candidate.len().abs_diff(key.len()) > key.len() / 8 || candidate.len() > 600 {
                return;
            }
            let score =
                1.0 - levenshtein16(&key, candidate) as f64 / candidate.len().max(key.len()) as f64;
            if score >= best_score {
                best_score = score;
                best = self.map.get(candidate);
            }
        };
        // A QMultiHash gives the most recently inserted value of a key first
        for idx in self
            .by_prefix
            .get(&left(&key, 8))
            .into_iter()
            .flatten()
            .rev()
        {
            consider(*idx);
        }
        for idx in self
            .by_suffix
            .get(&right(&key, 8))
            .into_iter()
            .flatten()
            .rev()
        {
            consider(*idx);
        }
        best.cloned().unwrap_or_default()
    }

    /// find16 as UTF-8; None when the dictionaries have nothing for the line
    pub fn find(&self, text: &str) -> Option<String> {
        let v = self.find16(&uni::utf16(text));
        (!v.is_empty()).then(|| uni::string(&v))
    }
}
