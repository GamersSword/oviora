//! SubtitleText.cpp: the text rules of the in-game subtitle translation. OCR also reads licence plates, signs and
//! HUD numbers in the region; a read must look like a line of dialogue before it is translated.

use crate::uni::{self, U16};
use std::collections::HashSet;
use std::sync::{OnceLock, RwLock};

/// normalizeForCompare: letters and digits only, lower case (per UTF-16 unit, as the C++ does)
pub fn normalize_for_compare16(s: &[u16]) -> U16 {
    s.iter()
        .filter(|&&u| uni::is_letter_or_number(u32::from(u)))
        .map(|&u| uni::unit_lower(u))
        .collect()
}

pub fn normalize_for_compare(s: &str) -> String {
    uni::string(&normalize_for_compare16(&uni::utf16(s)))
}

/// levenshtein over UTF-16 units
pub fn levenshtein16(a: &[u16], b: &[u16]) -> usize {
    let m = b.len();
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0usize; m + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[m]
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    levenshtein16(&uni::utf16(a), &uni::utf16(b))
}

/// textSimilarity: how alike two OCR reads are, 0..1 (letters and digits only)
pub fn text_similarity16(a: &[u16], b: &[u16]) -> f64 {
    let na = normalize_for_compare16(a);
    let nb = normalize_for_compare16(b);
    if na == nb {
        return 1.0;
    }
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    let longest = na.len().max(nb.len());
    if longest > 400 {
        return 0.0;
    }
    1.0 - levenshtein16(&na, &nb) as f64 / longest as f64
}

pub fn text_similarity(a: &str, b: &str) -> f64 {
    text_similarity16(&uni::utf16(a), &uni::utf16(b))
}

/// textsSimilar: OCR jitter between frames of the same subtitle should not trigger a new translation
pub fn texts_similar(a: &str, b: &str) -> bool {
    text_similarity(a, b) >= 0.88
}

const SPOKEN: [&str; 12] = [
    "OK", "NO", "NOW", "GO", "HEY", "YES", "STOP", "RUN", "WHAT", "HELP", "DOWN", "MOVE",
];

fn is_tail_word(w: &[u16]) -> bool {
    // [A-Z][A-Z0-9'\-]+
    w.len() >= 2
        && w[0].is_ascii_uppercase_u16()
        && w[1..].iter().all(|&u| {
            u.is_ascii_uppercase_u16()
                || (b'0' as u16..=b'9' as u16).contains(&u)
                || u == 0x27
                || u == 0x2D
        })
}

trait AsciiU16 {
    fn is_ascii_uppercase_u16(&self) -> bool;
    fn is_ascii_lowercase_u16(&self) -> bool;
}
impl AsciiU16 for u16 {
    fn is_ascii_uppercase_u16(&self) -> bool {
        (0x41..=0x5A).contains(self)
    }
    fn is_ascii_lowercase_u16(&self) -> bool {
        (0x61..=0x7A).contains(self)
    }
}

/// `((?:\s+[A-Z][A-Z0-9'\-]+)+)$` over the whole of `rest`
fn tail_matches(rest: &[u16]) -> bool {
    if rest.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < rest.len() {
        let start = i;
        while i < rest.len() && uni::pcre_space(rest[i]) {
            i += 1;
        }
        if i == start {
            return false;
        }
        let w = i;
        while i < rest.len() && !uni::pcre_space(rest[i]) {
            i += 1;
        }
        if !is_tail_word(&rest[w..i]) {
            return false;
        }
    }
    true
}

/// `^(.*?[.!?,…]['"’]?)((?:\s+[A-Z][A-Z0-9'\-]+)+)$`: (group 1 length, group 2 start)
fn tail_match(s: &[u16]) -> Option<(usize, usize)> {
    for i in 0..s.len() {
        // `.` does not match a line feed
        if i > 0 && s[i - 1] == 0x0A {
            return None;
        }
        if !matches!(s[i], 0x2E | 0x21 | 0x3F | 0x2C | 0x2026) {
            continue;
        }
        if i + 1 < s.len() && matches!(s[i + 1], 0x27 | 0x22 | 0x2019) && tail_matches(&s[i + 2..])
        {
            return Some((i + 2, i + 2));
        }
        if tail_matches(&s[i + 1..]) {
            return Some((i + 1, i + 1));
        }
    }
    None
}

/// cleanOcrText
pub fn clean_ocr_text16(raw: &[u16]) -> U16 {
    let s: U16 = raw
        .iter()
        .map(|&u| if u == 0x0A { 0x20 } else { u })
        .filter(|u| {
            !matches!(
                *u,
                0x7C | 0x5F | 0x7E | 0x60 | 0x5C | 0x7B | 0x7D | 0x3C | 0x3E
            )
        })
        .collect();
    let mut s = uni::simplified(&s);
    // A sign or HUD word read onto the end of the line: all-capital words after the line's closing punctuation
    // go, then a stray quote left after that punctuation. Not when the whole read is capitals (a shouted line),
    // nor a capital word inside the sentence; shouted words that do end lines ("Go now. NOW") stay
    if let Some((g1, g2)) = tail_match(&s) {
        let words = &s[g2..];
        let said = uni::split_skip_empty(words, 0x20)
            .iter()
            .any(|w| SPOKEN.iter().any(|sp| uni::utf16(sp) == *w));
        let has_lower = |t: &[u16]| t.iter().any(|u| u.is_ascii_lowercase_u16());
        if !said && has_lower(&s[..g1]) && !has_lower(words) {
            s = uni::trimmed(&s[..g1]).to_vec();
        }
    }
    let quotes = s.iter().filter(|&&u| u == 0x27).count();
    if quotes <= 1 {
        // ([.!?,])['’]$
        let n = s.len();
        if n >= 2
            && matches!(s[n - 1], 0x27 | 0x2019)
            && matches!(s[n - 2], 0x2E | 0x21 | 0x3F | 0x2C)
        {
            s.pop();
        }
    }
    let letters = s.iter().filter(|&&u| uni::is_letter(u32::from(u))).count();
    if letters < 2 {
        return U16::new();
    }
    s
}

pub fn clean_ocr_text(raw: &str) -> String {
    uni::string(&clean_ocr_text16(&uni::utf16(raw)))
}

/// sentenceWords: words of an English sentence as written (letters, inner apostrophes)
pub fn sentence_words16(sentence: &[u16]) -> Vec<U16> {
    let mut out = Vec::new();
    let mut cur = U16::new();
    for i in 0..=sentence.len() {
        let c = if i < sentence.len() {
            sentence[i]
        } else {
            0x20
        };
        if uni::is_letter(u32::from(c))
            || (c == 0x27
                && !cur.is_empty()
                && i + 1 < sentence.len()
                && uni::is_letter(u32::from(sentence[i + 1])))
        {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    out
}

pub fn sentence_words(sentence: &str) -> Vec<String> {
    sentence_words16(&uni::utf16(sentence))
        .iter()
        .map(|w| uni::string(w))
        .collect()
}

/// The English word lists: the built-in list (assets/altyazi/ingilizce.txt, the same file the app embeds as
/// :/altyazi/ingilizce.txt) plus the words of the loaded dictionaries
#[derive(Default, Clone)]
pub struct Words {
    extra: HashSet<U16>,
}

fn base_words() -> &'static HashSet<U16> {
    static WORDS: OnceLock<HashSet<U16>> = OnceLock::new();
    WORDS.get_or_init(|| {
        include_str!("../../../assets/altyazi/ingilizce.txt")
            .split('\n')
            .map(|l| uni::trimmed(&uni::utf16(l)).to_vec())
            .filter(|w| !w.is_empty())
            .collect()
    })
}

impl Words {
    pub fn new() -> Self {
        Self::default()
    }

    /// Extra English words (setExtraWords): replaces the earlier set
    pub fn with_extra<I: IntoIterator<Item = S>, S: AsRef<str>>(words: I) -> Self {
        Self {
            extra: words.into_iter().map(|w| uni::utf16(w.as_ref())).collect(),
        }
    }

    fn in_lists(&self, w: &[u16]) -> bool {
        base_words().contains(w) || self.extra.contains(w)
    }

    /// knownWord; w: lower case letters (maybe with ' and -)
    fn known(&self, w: &[u16]) -> bool {
        if w.is_empty() {
            return false;
        }
        if w.contains(&0x2D) {
            let parts = uni::split_skip_empty(w, 0x2D);
            return !parts.is_empty() && parts.iter().all(|p| self.known(p));
        }
        if self.in_lists(w) {
            return true;
        }
        let n = w.len();
        let chop = |k: usize| &w[..n - k];
        // Simple endings the list may lack
        if uni::ends_with(w, &[0x27, 0x73]) && self.in_lists(chop(2)) {
            return true;
        }
        if n > 3 && w[n - 1] == 0x73 && self.in_lists(chop(1)) {
            return true;
        }
        if n > 4
            && uni::ends_with(w, &[0x65, 0x64])
            && (self.in_lists(chop(2)) || self.in_lists(chop(1)))
        {
            return true;
        }
        if n > 5 && uni::ends_with(w, &[0x69, 0x6E, 0x67]) {
            let mut e = chop(3).to_vec();
            e.push(0x65);
            if self.in_lists(chop(3)) || self.in_lists(&e) {
                return true;
            }
        }
        n > 4 && uni::ends_with(w, &[0x6C, 0x79]) && self.in_lists(chop(2))
    }
}

/// The process-wide extra words (SubtitleText.cpp's setExtraWords / wordInLists)
fn global_words() -> &'static RwLock<Words> {
    static W: OnceLock<RwLock<Words>> = OnceLock::new();
    W.get_or_init(|| RwLock::new(Words::new()))
}

/// setExtraWords: the words of the loaded dictionaries, used by the global text_reason / submit_reason
pub fn set_extra_words<I: IntoIterator<Item = S>, S: AsRef<str>>(words: I) {
    let w = Words::with_extra(words);
    *global_words().write().unwrap_or_else(|e| e.into_inner()) = w;
}

fn with_global<T>(f: impl FnOnce(&Words) -> T) -> T {
    let g = global_words().read().unwrap_or_else(|e| e.into_inner());
    f(&g)
}

const REPLIES: [&str; 72] = [
    "yes",
    "no",
    "ok",
    "okay",
    "hey",
    "hi",
    "hello",
    "bye",
    "goodbye",
    "what",
    "why",
    "how",
    "who",
    "where",
    "when",
    "wait",
    "stop",
    "run",
    "go",
    "help",
    "thanks",
    "sorry",
    "sure",
    "fine",
    "right",
    "really",
    "please",
    "come",
    "look",
    "listen",
    "move",
    "hurry",
    "later",
    "now",
    "here",
    "there",
    "shit",
    "damn",
    "fuck",
    "man",
    "dude",
    "huh",
    "oh",
    "ah",
    "uh",
    "um",
    "hmm",
    "wow",
    "whoa",
    "yeah",
    "yep",
    "nope",
    "sir",
    "maybe",
    "never",
    "nothing",
    "again",
    "great",
    "good",
    "nice",
    "cool",
    "jesus",
    "god",
    "alright",
    "agreed",
    "exactly",
    "indeed",
    "careful",
    "quiet",
    "silence",
    "enough",
    "seriously",
];

/// One-word lines that are real dialogue ("No!", "Okay.", "Thanks.")
fn short_reply(w: &[u16]) -> bool {
    REPLIES
        .iter()
        .any(|r| r.len() == w.len() && r.bytes().zip(w).all(|(a, &b)| u16::from(a) == b))
}

#[derive(Default)]
struct Token {
    text: U16,
    letters: usize,
    digits: usize,
    upper: bool,
    name: bool,
    numeric: bool,
    mixed: bool,
}

/// `^\d+([.,:/]\d+)*(st|nd|rd|th|s|am|pm|k|m|x|h)?$`, caseless (so also ſ and the Kelvin sign), \d ASCII
fn numeric_word(t: &[u16]) -> bool {
    let digit = |u: u16| (0x30..=0x39).contains(&u);
    let mut i = 0;
    while i < t.len() && digit(t[i]) {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    while i + 1 < t.len() && matches!(t[i], 0x2E | 0x2C | 0x3A | 0x2F) && digit(t[i + 1]) {
        i += 1;
        while i < t.len() && digit(t[i]) {
            i += 1;
        }
    }
    let rest: U16 = t[i..]
        .iter()
        .map(|&u| match u {
            0x41..=0x5A => u + 0x20,
            0x017F => 0x73,
            0x212A => 0x6B,
            _ => u,
        })
        .collect();
    let rest = uni::string(&rest);
    matches!(
        rest.as_str(),
        "" | "st" | "nd" | "rd" | "th" | "s" | "am" | "pm" | "k" | "m" | "x" | "h"
    )
}

fn tokens(text: &[u16]) -> Vec<Token> {
    let mut out = Vec::new();
    for raw in text
        .split(|&u| uni::pcre_space(u))
        .filter(|p| !p.is_empty())
    {
        let (mut a, mut b) = (0, raw.len());
        while a < b && !uni::is_letter_or_number(u32::from(raw[a])) {
            a += 1;
        }
        while b > a && !uni::is_letter_or_number(u32::from(raw[b - 1])) {
            b -= 1;
        }
        if a >= b {
            continue;
        }
        let mut t = Token {
            text: raw[a..b].to_vec(),
            ..Default::default()
        };
        let (mut lower, mut upper) = (0, 0);
        for &c in &t.text {
            let c = u32::from(c);
            if uni::is_letter(c) {
                t.letters += 1;
                if uni::is_lower(c) {
                    lower += 1;
                } else if uni::is_upper(c) {
                    upper += 1;
                }
            } else if uni::is_digit(c) {
                t.digits += 1;
            }
        }
        t.upper = upper > 0 && lower == 0;
        t.name = t.letters >= 2
            && t.digits == 0
            && uni::is_upper(u32::from(t.text[0]))
            && upper == 1
            && lower == t.letters - 1;
        if t.digits > 0 {
            if numeric_word(&t.text) {
                t.numeric = true;
            } else {
                t.mixed = true;
            }
        }
        out.push(t);
    }
    out
}

fn reason(s: &str) -> U16 {
    uni::utf16(s)
}

/// rowNoise: why a single OCR row is not part of a subtitle (empty: it may be)
pub fn row_noise16(row: &[u16]) -> U16 {
    let list = tokens(row);
    let (mut letters, mut words, mut numbers, mut mixed) = (0, 0, 0, 0);
    let (mut any_lower, mut any_digit) = (false, false);
    for t in &list {
        letters += t.letters;
        any_digit |= t.digits > 0;
        any_lower |= t.letters > 0 && !t.upper;
        if t.mixed {
            mixed += 1;
        } else if t.numeric || t.letters == 0 {
            numbers += 1;
        } else {
            words += 1;
        }
    }
    if letters == 0 {
        return reason("sadece rakam/simge");
    }
    // "34 ABC 123", "LS-4521", "AB12 CDE", "AMMO 30/120"
    if any_digit && !any_lower && (mixed > 0 || words <= 2) {
        return reason("plaka/kod");
    }
    if mixed > 0 && words < 3 {
        return reason("harf-rakam karisik");
    }
    if mixed + numbers > words {
        return reason("rakam agirlikli");
    }
    // "WANTED", "MISSION PASSED", "AMMO", "PRESS X"; a shouted reply ("NO!", "OK.") is dialogue
    if !any_lower && words <= 2 && letters <= 14 {
        let last = uni::trimmed(row).last().copied();
        let sentence_end = matches!(last, Some(0x2E | 0x21 | 0x3F));
        let reply = words == 1
            && sentence_end
            && list
                .last()
                .is_some_and(|t| short_reply(&uni::to_lower(&t.text)));
        if !reply {
            return reason("kisa buyuk harf (HUD)");
        }
    }
    U16::new()
}

pub fn row_noise(row: &str) -> String {
    uni::string(&row_noise16(&uni::utf16(row)))
}

/// textReason: why a whole read is not a subtitle line (empty: it is one)
pub fn text_reason_with16(text: &[u16], words_list: &Words) -> U16 {
    let noise = row_noise16(text);
    if !noise.is_empty() {
        return noise;
    }
    let list = tokens(text);
    let words: Vec<&Token> = list.iter().filter(|t| t.letters > 0 && !t.mixed).collect();
    if words.is_empty() {
        return reason("kelime yok");
    }
    if words.len() == 1 {
        let w = uni::to_lower(&words[0].text);
        if short_reply(&w) {
            return U16::new();
        }
        if words[0].letters >= 6 && words_list.known(&w) {
            return U16::new();
        }
        return reason("tek kisa/bilinmeyen kelime");
    }
    // Signs and titles: every word capitalised and no sentence punctuation ("Los Santos Customs")
    let all_capitalised = words.iter().all(|t| uni::is_upper(u32::from(t.text[0])));
    let punctuation = text.iter().any(|u| {
        matches!(
            *u,
            0x2E | 0x2C | 0x21 | 0x3F | 0x3B | 0x3A | 0x22 | 0x27 | 0x2026 | 0x2D
        )
    });
    if all_capitalised && words.len() <= 4 && !punctuation {
        return reason("baslik/tabela");
    }
    // Mostly English words; capitalised unknown words count as names (neither for nor against);
    // single letters prove nothing ("a", "e" are common OCR crumbs), except "I"
    let (mut known, mut considered) = (0usize, 0usize);
    for t in &words {
        let w = uni::to_lower(&t.text);
        if t.letters < 2 && w != [0x69] {
            continue;
        }
        if words_list.known(&w) {
            known += 1;
            considered += 1;
        } else if !t.name {
            considered += 1;
        }
    }
    if known == 0 {
        return reason(if considered == 0 {
            "sadece ozel ad (tabela?)"
        } else {
            "Ingilizce kelime yok"
        });
    }
    if known * 2 < considered {
        return reason(&format!("Ingilizce kelime az ({known}/{considered})"));
    }
    U16::new()
}

pub fn text_reason_with(text: &str, words: &Words) -> String {
    uni::string(&text_reason_with16(&uni::utf16(text), words))
}

/// textReason with the process-wide word lists
pub fn text_reason(text: &str) -> String {
    with_global(|w| text_reason_with(text, w))
}

/// submitReason: why a read that is shown (textReason passed) is still not clean enough to share with every
/// player through the shared translation memory (empty: it is)
pub fn submit_reason_with16(text: &[u16], words_list: &Words) -> U16 {
    let base = text_reason_with16(text, words_list);
    if !base.is_empty() {
        return base;
    }
    // Characters a subtitle line does not have: OCR crumbs of icons, HUD frames, the minimap
    if let Some(&(i, cp)) = uni::code_points(text)
        .iter()
        .find(|&&(_, cp)| uni::pcre_odd(cp))
    {
        let mut r = reason("garip isaret '");
        r.extend_from_slice(&text[i..i + if cp >= 0x10000 { 2 } else { 1 }]);
        r.push(0x27);
        return r;
    }
    let list = tokens(text);
    let (mut known, mut considered) = (0usize, 0usize);
    let mut unknown: Vec<&[u16]> = Vec::new();
    for t in &list {
        // Letters and digits mixed ("x100", "B2"): a HUD counter or code read with the line
        if t.mixed {
            let mut r = reason("HUD parcasi '");
            r.extend_from_slice(&t.text);
            r.push(0x27);
            return r;
        }
        if t.letters == 0 {
            continue;
        }
        let w = uni::to_lower(&t.text);
        // A lone letter other than "I" / "a" is an OCR crumb ("e Nice job")
        if t.letters == 1 && w != [0x69] && w != [0x61] {
            let mut r = reason("tek harf kirintisi '");
            r.extend_from_slice(&t.text);
            r.push(0x27);
            return r;
        }
        if t.letters < 2 {
            continue;
        }
        if words_list.known(&w) {
            known += 1;
            considered += 1;
        } else if !t.name && !t.upper {
            // A lower case word the list lacks: a garbled read ("nanaie")
            considered += 1;
            unknown.push(&t.text);
        }
    }
    // Long lines may hold one rare word; short ones none
    if unknown.len() > usize::from(considered >= 8) {
        let mut r = reason("sozlukte olmayan kelime '");
        for (k, w) in unknown.iter().enumerate() {
            if k > 0 {
                r.extend_from_slice(&uni::utf16("', '"));
            }
            r.extend_from_slice(w);
        }
        r.push(0x27);
        return r;
    }
    if considered == 0 || known * 4 < considered * 3 {
        return reason(&format!(
            "Ingilizce kelime orani dusuk ({known}/{considered})"
        ));
    }
    U16::new()
}

pub fn submit_reason_with(text: &str, words: &Words) -> String {
    uni::string(&submit_reason_with16(&uni::utf16(text), words))
}

/// submitReason with the process-wide word lists
pub fn submit_reason(text: &str) -> String {
    with_global(|w| submit_reason_with(text, w))
}

/// heightKeep: rows of one subtitle have about the same text height (`letters` may be shorter: missing = 0)
pub fn height_keep(heights: &[i32], letters: &[i32]) -> Vec<bool> {
    if heights.len() < 2 {
        return vec![true; heights.len()];
    }
    let letter = |i: usize| letters.get(i).copied().unwrap_or(0);
    let mut r = 0;
    for i in 1..heights.len() {
        if letter(i) > letter(r) {
            r = i;
        }
    }
    let h = f64::from(heights[r].max(1));
    heights
        .iter()
        .map(|&x| {
            let ratio = f64::from(x) / h;
            (0.67..=1.5).contains(&ratio)
        })
        .collect()
}

/// A QRectF in normalized frame coordinates
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn valid(&self) -> bool {
        self.w > 0.0 && self.h > 0.0
    }
    fn cx(&self) -> f64 {
        self.x + self.w / 2.0
    }
    fn cy(&self) -> f64 {
        self.y + self.h / 2.0
    }
}

/// samePlace: two reads at about the same place
pub fn same_place(a: Rect, a_lines: i32, b: Rect, b_lines: i32) -> bool {
    if !a.valid() || !b.valid() {
        return true; // no position known: judged by the text alone
    }
    let ha = a.h / f64::from(a_lines.max(1));
    let hb = b.h / f64::from(b_lines.max(1));
    let ratio = if ha > 0.0 && hb > 0.0 { ha / hb } else { 1.0 };
    (a.cx() - b.cx()).abs() <= 0.08
        && (a.cy() - b.cy()).abs() <= 0.06
        && (0.67..=1.5).contains(&ratio)
}

/// The partial-read test of SubtitleTranslator::onOcrResult: `text` is a part of the line on screen (one row of a
/// two-row subtitle read alone, or the line without its last words)
pub fn partial_read16(text: &[u16], whole: &[u16]) -> bool {
    let part = normalize_for_compare16(text);
    let whole = normalize_for_compare16(whole);
    part.len() >= 6 && part.len() < whole.len() && uni::contains(&whole, &part)
}

pub fn partial_read(text: &str, whole: &str) -> bool {
    partial_read16(&uni::utf16(text), &uni::utf16(whole))
}
