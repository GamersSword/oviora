//! GameGlossary.cpp: per-game term lists for the subtitle translation (runtime/altyazi/terim/*.json).
//! A file names the PS5/PS4 title ids it belongs to; "genel.json" (no ids) applies to every game.
//!   { "game": "...", "titleIds": ["CUSA03041", ...], "keep": ["Arthur Morgan", ...],
//!     "terms": { "Dead Eye": "Ölümcül Nişan", ... } }
//! keep: names the translator must not touch; terms: fixed Turkish translations. Before a line goes to a
//! translator the matches are swapped for tokens (ZQX1, ZQX2 ...) the translator copies as they are; afterwards
//! the tokens get the real words back, with the Turkish case suffix the translator attached rebuilt for the real
//! word (vowel harmony, buffer letters, d/t).

use crate::uni::{self, U16};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug)]
struct Entry {
    from: U16,
    to: U16,
    term: bool,           // from terms (else a kept name)
    protect: bool,        // swapped for a token
    proper_name: bool,    // takes its suffix after an apostrophe
    exact_caseless: bool, // the "exact" pattern ignores case (a lower case term)
}

/// The term lists that apply to one game
#[derive(Clone, Debug, Default)]
pub struct Glossary {
    /// The loaded files' game names, for the log
    pub games: Vec<String>,
    terms: BTreeMap<U16, U16>,
    keep: Vec<U16>,
    entries: Vec<Entry>,
}

/// A line with the glossary's words swapped for tokens
#[derive(Clone, Debug, Default)]
pub struct ProtectedText {
    /// What is sent to the translator
    pub text: U16,
    /// Token n (1-based) -> the word that comes back
    pub words: Vec<U16>,
    /// The word takes its suffix after an apostrophe
    pub proper_name: Vec<bool>,
    /// A non-Turkish name (a final y reads as a vowel)
    pub foreign: Vec<bool>,
}

impl ProtectedText {
    pub fn changed(&self) -> bool {
        !self.words.is_empty()
    }
}

// ---- Turkish letters ----

const fn c(ch: char) -> u16 {
    ch as u16
}

/// Turkish lower case: a capital I is a dotless ı in Turkish words, an i in foreign names
fn tr_lower(u: u16, foreign: bool) -> u16 {
    if u == 0x0130 {
        return c('i');
    }
    if u == c('I') {
        return if foreign { c('i') } else { 0x0131 };
    }
    uni::unit_lower(u)
}

fn plain_vowel(u: u16) -> u16 {
    match u {
        0x00E2 => c('a'),
        0x00EE => c('i'),
        0x00FB => c('u'),
        _ => u,
    }
}

fn is_a(u: u16) -> bool {
    u == c('a') || u == c('e')
}
fn is_i(u: u16) -> bool {
    u == 0x0131 || u == c('i') || u == c('u') || u == 0x00FC
}
fn is_vowel(u: u16) -> bool {
    let u = plain_vowel(u);
    is_a(u) || is_i(u) || u == c('o') || u == 0x00F6
}
fn back_vowel(u: u16) -> bool {
    u == c('a') || u == 0x0131 || u == c('o') || u == c('u')
}
fn round_vowel(u: u16) -> bool {
    u == c('o') || u == 0x00F6 || u == c('u') || u == 0x00FC
}

/// The vowel the suffix follows; a final y of a foreign name reads as i ("Molly")
fn last_vowel(word: &[u16], foreign: bool) -> Option<u16> {
    // An English -er is said "ır": Lester'ı, Trevor'ı is already back
    if foreign && word.len() > 3 && uni::equals_ci(&word[word.len() - 2..], &uni::utf16("er")) {
        return Some(0x0131);
    }
    for i in (0..word.len()).rev() {
        let ch = tr_lower(word[i], foreign);
        if is_vowel(ch) {
            return Some(plain_vowel(ch));
        }
        if foreign && ch == c('y') && i == word.len() - 1 && i > 0 {
            return Some(c('i'));
        }
    }
    None
}

fn ends_with_vowel(word: &[u16], foreign: bool) -> bool {
    let n = word.len();
    let ch = tr_lower(word[n - 1], foreign);
    if is_vowel(ch) {
        return true;
    }
    foreign && ch == c('y') && n > 1 && !is_vowel(tr_lower(word[n - 2], foreign))
}

fn vowel_count(word: &[u16]) -> usize {
    word.iter()
        .filter(|&&u| is_vowel(tr_lower(u, false)))
        .count()
}

fn capitalized(s: &[u16]) -> U16 {
    let Some(&first) = s.first() else {
        return U16::new();
    };
    let up = if first == c('i') {
        0x0130
    } else if first == 0x0131 {
        c('I')
    } else {
        uni::unit_upper(first)
    };
    let mut out = vec![up];
    out.extend_from_slice(&s[1..]);
    out
}

fn mostly_upper(s: &[u16]) -> bool {
    let (mut upper, mut lower) = (0, 0);
    for &u in s {
        if uni::is_upper(u32::from(u)) {
            upper += 1;
        } else if uni::is_lower(u32::from(u)) {
            lower += 1;
        }
    }
    upper > 3 && upper > lower * 2
}

fn starts_sentence(text: &[u16], pos: usize) -> bool {
    for i in (0..pos).rev() {
        let ch = text[i];
        if uni::is_space(u32::from(ch)) || matches!(ch, 0x22 | 0x27 | 0x201C | 0x2D | 0x2014) {
            continue;
        }
        return matches!(ch, 0x2E | 0x21 | 0x3F | 0x2026);
    }
    true
}

/// harmonizeSuffix: the Turkish suffix the translator wrote after a token, rebuilt for `word`
pub fn harmonize_suffix16(word: &[u16], suffix: &[u16], foreign: bool) -> U16 {
    if suffix.is_empty() || word.is_empty() || !uni::is_letter(u32::from(word[word.len() - 1])) {
        return suffix.to_vec();
    }
    let Some(lv) = last_vowel(word, foreign) else {
        return suffix.to_vec(); // "FBI": read letter by letter, the translator's suffix is as good as any
    };
    let mut s = uni::to_lower(suffix);
    let keep_ki = s.len() >= 4 && uni::ends_with(&s, &[c('k'), c('i')]);
    let end_v = ends_with_vowel(word, foreign);
    let hard = uni::utf16("fstkçşhp").contains(&tr_lower(word[word.len() - 1], foreign));

    // The buffer letter the translator chose for the token: y (-yi, -ye), n (-nin), s (-si)
    let mut buffer: Option<u16> = None;
    if s.len() > 1 && s[0] == c('y') && is_vowel(s[1]) {
        buffer = Some(c('y'));
        s.remove(0);
    } else if s.len() > 2 && s[0] == c('n') && is_i(s[1]) && s[2] == c('n') {
        buffer = Some(c('n'));
        s.remove(0);
    } else if s.len() > 1 && s[0] == c('s') && is_i(s[1]) && (s.len() == 2 || s[2] == c('n')) {
        buffer = Some(c('s'));
        s.remove(0);
    }
    if is_vowel(s[0]) {
        if end_v {
            let b = buffer.unwrap_or(
                if is_i(s[0]) && s.len() > 1 && s[1] == c('n') && (s.len() == 2 || !is_vowel(s[2]))
                {
                    c('n')
                } else {
                    c('y')
                },
            );
            s.insert(0, b);
        }
    } else if s[0] == c('l') && s.len() > 1 && is_a(s[1]) && !(s.len() > 2 && s[2] == c('r')) {
        if end_v {
            s.insert(0, c('y')); // -yla / -yle, not the plural -lar
        }
    } else if s[0] == c('d') || s[0] == c('t') {
        s[0] = if hard { c('t') } else { c('d') };
    }
    let mut prev = lv;
    for ch in &mut s {
        if is_a(*ch) {
            *ch = if back_vowel(prev) { c('a') } else { c('e') };
        } else if is_i(*ch) {
            *ch = if back_vowel(prev) {
                if round_vowel(prev) { c('u') } else { 0x0131 }
            } else if round_vowel(prev) {
                0x00FC
            } else {
                c('i')
            };
        } else if !is_vowel(*ch) {
            continue;
        }
        prev = *ch;
    }
    if keep_ki {
        let n = s.len();
        s[n - 2] = c('k'); // -daki / -deki: "ki" does not harmonize
        s[n - 1] = c('i');
    }
    s
}

pub fn harmonize_suffix(word: &str, suffix: &str, foreign: bool) -> String {
    uni::string(&harmonize_suffix16(
        &uni::utf16(word),
        &uni::utf16(suffix),
        foreign,
    ))
}

/// `^[y]?[ıiuü]?(m|m[ıiuü]z|n[ıiuü]z)(.*)$` on a lower case suffix: (group 1, group 2)
fn person_match(raw: &[u16]) -> Option<(U16, U16)> {
    let vowel = |u: u16| matches!(u, 0x0131 | 0x69 | 0x75 | 0xFC);
    let ys: &[bool] = if raw.first() == Some(&c('y')) {
        &[true, false]
    } else {
        &[false]
    };
    for &y in ys {
        let at = usize::from(y);
        let vs: &[bool] = if raw.get(at).is_some_and(|&u| vowel(u)) {
            &[true, false]
        } else {
            &[false]
        };
        for &v in vs {
            let p = at + usize::from(v);
            let r = &raw[p..];
            // Tried in order: "m" (which also takes "mIz": its group 2 is then "Iz"), "mIz", "nIz"
            let alt = if r.first() == Some(&c('m')) {
                Some(1)
            } else if r.len() >= 3
                && (r[0] == c('m') || r[0] == c('n'))
                && vowel(r[1])
                && r[2] == c('z')
            {
                Some(3)
            } else {
                None
            };
            if let Some(len) = alt {
                let rest = &r[len..];
                // (.*)$: no line feed inside, one may end the text
                let nl = rest.iter().position(|&u| u == 0x0A);
                if nl.is_none_or(|i| i == rest.len() - 1) {
                    return Some((r[..len].to_vec(), rest[..nl.unwrap_or(rest.len())].to_vec()));
                }
            }
        }
    }
    None
}

/// compoundSuffix: a compound term already ends in the possessive -(s)I ("Aranma Seviyesi"): a case suffix takes
/// an n ("Seviyesini", "Seviyesinde"), a person suffix replaces it ("Seviyeniz")
fn compound_suffix(word: &mut U16, suffix: &mut U16, raw: &[u16]) {
    if !word.contains(&c(' ')) || word.len() < 3 || !is_i(tr_lower(word[word.len() - 1], false)) {
        return;
    }
    if let Some((g1, g2)) = person_match(raw) {
        let s = word.len() > 2 && word[word.len() - 2] == c('s');
        let stem: U16 = word[..word.len() - if s { 2 } else { 1 }].to_vec(); // Seviyesi -> Seviye, Görevi -> Görev
        // After a vowel the person suffix starts with its consonant; after a consonant with I
        let mut sfx = if is_vowel(tr_lower(stem[stem.len() - 1], false)) {
            U16::new()
        } else {
            vec![0x0131]
        };
        sfx.extend_from_slice(&g1);
        sfx.extend_from_slice(&g2);
        *suffix = harmonize_suffix16(&stem, &sfx, false);
        *word = stem;
        return;
    }
    let first = suffix[0];
    if first == c('y') && suffix.len() > 1 && is_vowel(suffix[1]) {
        suffix[0] = c('n'); // Seviyesiyi -> Seviyesini, Seviyesiye -> Seviyesine (-yle stays)
    } else if first == c('d') || first == c('t') {
        suffix[0] = c('d');
        suffix.insert(0, c('n')); // Seviyesinde, Seviyesinden
    }
}

/// The matches of `(?<![\p{L}\p{N}])from(?![\p{L}\p{N}])` in text, as QRegularExpression::globalMatch finds them
fn word_matches(text: &[u16], from: &[u16], caseless: bool) -> Vec<(usize, usize)> {
    let pattern: Vec<u32> = uni::code_points(from)
        .into_iter()
        .map(|(_, cp)| cp)
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let (_, here) = uni::cp_at(text, i);
        if i == 0 || !uni::pcre_letter_or_number(uni::cp_before(text, i)) {
            let mut j = i;
            let mut ok = true;
            for &p in &pattern {
                if j >= text.len() {
                    ok = false;
                    break;
                }
                let (ch, n) = uni::cp_at(text, j);
                if !(if caseless {
                    uni::pcre_caseless_eq(p, ch)
                } else {
                    p == ch
                }) {
                    ok = false;
                    break;
                }
                j += n;
            }
            if ok
                && (j >= text.len() || !uni::pcre_letter_or_number(uni::cp_at(text, j).0))
                && j > i
            {
                out.push((i, j));
                i = j;
                continue;
            }
        }
        i += here;
    }
    out
}

fn get_str(v: Option<&serde_json::Value>) -> Option<&str> {
    v.and_then(|v| v.as_str())
}

impl Glossary {
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.keep.is_empty()
    }

    /// Number of fixed translations and of kept names
    pub fn counts(&self) -> (usize, usize) {
        (self.terms.len(), self.keep.len())
    }

    /// loadGlossary: genel.json plus every file listing `title_id`; None when there is nothing to use
    pub fn load_dir(dir: &Path, title_id: &str) -> Option<Glossary> {
        let mut files = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                // QDir: name filter "*.json" (case-insensitive), files only, not hidden
                if !name.to_ascii_lowercase().ends_with(".json") || hidden(&e, &name) {
                    continue;
                }
                if !e.path().metadata().is_ok_and(|m| m.is_file()) {
                    continue;
                }
                // A file that cannot be read is skipped, as QFile::open failing
                if let Ok(bytes) = std::fs::read(e.path()) {
                    files.push((name, bytes));
                }
            }
        }
        Self::from_files(files, title_id)
    }

    /// loadGlossary over (file name, contents) pairs: sorted by name (QDir::Name, case-sensitive), genel.json first
    pub fn from_files(mut files: Vec<(String, Vec<u8>)>, title_id: &str) -> Option<Glossary> {
        files.sort_by_key(|f| uni::utf16(&f.0));
        let base_name = |n: &str| n.split('.').next().unwrap_or("").to_string();
        files.sort_by_key(|f| base_name(&f.0) != "genel"); // stable
        let title16 = uni::utf16(title_id);
        let mut g = Glossary::default();
        let mut kept: HashSet<U16> = HashSet::new();
        for (name, bytes) in &files {
            let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
            let doc: serde_json::Value =
                serde_json::from_slice(bytes).unwrap_or(serde_json::Value::Null);
            let empty = serde_json::Map::new();
            let obj = doc.as_object().unwrap_or(&empty);
            let ids: &[serde_json::Value] = obj
                .get("titleIds")
                .and_then(|v| v.as_array())
                .map_or(&[], |v| v.as_slice());
            let matched = ids.is_empty()
                || ids.iter().any(|id| {
                    !title16.is_empty()
                        && uni::equals_ci(&uni::utf16(id.as_str().unwrap_or("")), &title16)
                });
            if !matched {
                continue;
            }
            g.games
                .push(get_str(obj.get("game")).map_or_else(|| base_name(name), str::to_string));
            if let Some(terms) = obj.get("terms").and_then(|v| v.as_object()) {
                // QJsonObject walks its keys sorted
                let mut pairs: Vec<(U16, &serde_json::Value)> =
                    terms.iter().map(|(k, v)| (uni::utf16(k), v)).collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                for (k, v) in pairs {
                    let from = uni::trimmed(&k).to_vec();
                    let to = uni::trimmed(&uni::utf16(v.as_str().unwrap_or(""))).to_vec();
                    if from.len() >= 2 && !to.is_empty() {
                        g.terms.insert(from, to);
                    }
                }
            }
            if let Some(keep) = obj.get("keep").and_then(|v| v.as_array()) {
                for v in keep {
                    let name = uni::trimmed(&uni::utf16(v.as_str().unwrap_or(""))).to_vec();
                    if name.len() >= 2 && kept.insert(name.clone()) {
                        g.keep.push(name);
                    }
                }
            }
        }
        if g.is_empty() {
            return None;
        }
        // Game terms are common nouns in Turkish ("Ekip" -> "Ekibi"), even when the game capitalizes them. Every
        // kept name is protected: the translator also localizes ones that are no English word ("Rhodes" -> "Rodos")
        let mut entries: Vec<Entry> = g
            .terms
            .iter()
            .map(|(from, to)| Entry {
                from: from.clone(),
                to: to.clone(),
                term: true,
                protect: true,
                proper_name: false,
                exact_caseless: false,
            })
            .collect();
        for name in &g.keep {
            if !g.terms.contains_key(name) {
                entries.push(Entry {
                    from: name.clone(),
                    to: name.clone(),
                    term: false,
                    protect: true,
                    proper_name: true,
                    exact_caseless: false,
                });
            }
        }
        // Longest first so "Dutch van der Linde" wins over "Dutch"; ties: terms (by key), then names in list order
        entries.sort_by_key(|e| std::cmp::Reverse(e.from.len())); // stable
        for e in &mut entries {
            // A lower case term also matches at the start of a sentence; names only as written
            e.exact_caseless = e.term && !uni::is_upper(u32::from(e.from[0]));
        }
        g.entries = entries;
        Some(g)
    }

    /// The fixed translations as (English, Turkish), sorted
    pub fn terms(&self) -> Vec<(String, String)> {
        self.terms
            .iter()
            .map(|(k, v)| (uni::string(k), uni::string(v)))
            .collect()
    }

    /// The kept names in file order
    pub fn keep(&self) -> Vec<String> {
        self.keep.iter().map(|k| uni::string(k)).collect()
    }

    /// The match rules' words in the order they are tried
    pub fn entry_order(&self) -> Vec<String> {
        self.entries.iter().map(|e| uni::string(&e.from)).collect()
    }

    /// protectTerms. turkish_target: terms are only used when translating into Turkish; kept names always
    pub fn protect16(&self, source: &[u16], turkish_target: bool) -> ProtectedText {
        let mut out = ProtectedText {
            text: source.to_vec(),
            ..Default::default()
        };
        let upper = mostly_upper(source); // some games write subtitles in capitals
        for e in &self.entries {
            if !e.protect || (e.term && !turkish_target) || !uni::contains_ci(&out.text, &e.from) {
                continue;
            }
            let matches = word_matches(&out.text, &e.from, upper || e.exact_caseless);
            if matches.is_empty() {
                continue;
            }
            out.words.push(e.to.clone());
            out.proper_name.push(e.proper_name);
            out.foreign.push(!e.term);
            let token = out.words.len();
            let mut result = U16::new();
            let mut pos = 0;
            for (s, end) in matches {
                result.extend_from_slice(&out.text[pos..s]);
                result.extend_from_slice(&uni::utf16("ZQX"));
                result.extend_from_slice(&uni::number(token as i64));
                pos = end;
            }
            result.extend_from_slice(&out.text[pos..]);
            out.text = result;
        }
        out
    }

    pub fn protect(&self, source: &str, turkish_target: bool) -> ProtectedText {
        self.protect16(&uni::utf16(source), turkish_target)
    }

    /// glossaryHint: for the local model's prompt, the fixed translations and kept names found in the line
    pub fn hint16(&self, source: &[u16], turkish_target: bool) -> U16 {
        let mut fixed: Vec<U16> = Vec::new();
        let mut names: Vec<U16> = Vec::new();
        let upper = mostly_upper(source);
        for e in &self.entries {
            if fixed.len() + names.len() >= 15 {
                break;
            }
            if (e.term && !turkish_target)
                || !uni::contains_ci(source, &e.from)
                || word_matches(source, &e.from, upper || e.exact_caseless).is_empty()
            {
                continue;
            }
            if e.term {
                let mut f = vec![c('"')];
                f.extend_from_slice(&e.from);
                f.extend_from_slice(&uni::utf16("\" = \""));
                f.extend_from_slice(&e.to);
                f.push(c('"'));
                fixed.push(f);
            } else {
                names.push(e.from.clone());
            }
        }
        let mut hint = U16::new();
        if !fixed.is_empty() {
            hint.extend_from_slice(&uni::utf16(" Use these fixed translations: "));
            hint.extend_from_slice(&fixed.join(&uni::utf16("; ")[..]));
            hint.push(c('.'));
        }
        if !names.is_empty() {
            hint.extend_from_slice(&uni::utf16(" Keep these names unchanged: "));
            hint.extend_from_slice(&names.join(&uni::utf16(", ")[..]));
            hint.push(c('.'));
        }
        hint
    }

    pub fn hint(&self, source: &str, turkish_target: bool) -> String {
        uni::string(&self.hint16(&uni::utf16(source), turkish_target))
    }
}

#[cfg(windows)]
fn hidden(e: &std::fs::DirEntry, _name: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
    e.metadata()
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
}

#[cfg(not(windows))]
fn hidden(_e: &std::fs::DirEntry, name: &str) -> bool {
    name.starts_with('.')
}

/// QString::toInt of the token number: ASCII digits only, 0 when it does not fit an int
fn token_number(digits: &[u16]) -> i64 {
    let mut v: i64 = 0;
    for &u in digits {
        if !(0x30..=0x39).contains(&u) {
            return 0;
        }
        v = v * 10 + i64::from(u - 0x30);
        if v > i64::from(i32::MAX) {
            return 0;
        }
    }
    v
}

/// `ZQX(\d+)(?:['’`]?([\p{Ll}]+))?` (caseless, Unicode properties) at unit i: (end, digits, letters)
fn token_at(t: &[u16], i: usize) -> Option<(usize, U16, U16)> {
    let mut j = i;
    for p in ['Z', 'Q', 'X'] {
        if j >= t.len() {
            return None;
        }
        let (ch, n) = uni::cp_at(t, j);
        if !uni::pcre_caseless_eq(p as u32, ch) {
            return None;
        }
        j += n;
    }
    let ds = j;
    while j < t.len() {
        let (ch, n) = uni::cp_at(t, j);
        if !uni::pcre_ucp_digit(ch) {
            break;
        }
        j += n;
    }
    if j == ds {
        return None;
    }
    let digits = t[ds..j].to_vec();
    let letters_from = |k: usize| {
        let mut e = k;
        while e < t.len() {
            let (ch, n) = uni::cp_at(t, e);
            if !uni::pcre_caseless_ll(ch) {
                break;
            }
            e += n;
        }
        e
    };
    if j < t.len() && matches!(t[j], 0x27 | 0x2019 | 0x60) {
        let e = letters_from(j + 1);
        if e > j + 1 {
            return Some((e, digits, t[j + 1..e].to_vec()));
        }
    }
    let e = letters_from(j);
    Some((e, digits, t[j..e].to_vec()))
}

/// restoreTerms: the tokens in a translation get their words back, with the suffix rebuilt
pub fn restore_terms16(translated: &[u16], p: &ProtectedText) -> U16 {
    if !p.changed() {
        return translated.to_vec();
    }
    let mut out = U16::new();
    let mut pos = 0;
    let mut i = 0;
    while i < translated.len() {
        let Some((end, digits, letters)) = token_at(translated, i) else {
            i += uni::cp_at(translated, i).1;
            continue;
        };
        out.extend_from_slice(&translated[pos..i]);
        pos = end;
        let n = token_number(&digits);
        if n < 1 || n as usize > p.words.len() {
            out.extend_from_slice(&translated[i..end]);
            i = end;
            continue;
        }
        let k = n as usize - 1;
        let mut word = p.words[k].clone();
        let (proper, foreign) = (p.proper_name[k], p.foreign[k]);
        let mut suffix = harmonize_suffix16(&word, &letters, foreign);
        if !proper && !suffix.is_empty() {
            compound_suffix(&mut word, &mut suffix, &uni::to_lower(&letters));
        }
        if !proper
            && !suffix.is_empty()
            && is_vowel(suffix[0])
            && vowel_count(&word) > 1
            && !word.contains(&c(' '))
        {
            // Consonant softening of a common noun: kitap -> kitabı, ağaç -> ağacı
            let n = word.len();
            let last = word[n - 1];
            let nk = last == c('k') && n > 1 && word[n - 2] == c('n');
            if last == c('p') {
                word[n - 1] = c('b');
            } else if last == 0x00E7 {
                word[n - 1] = c('c');
            } else if last == c('t') {
                word[n - 1] = c('d');
            } else if last == c('k') {
                word[n - 1] = if nk { c('g') } else { 0x011F };
            }
        }
        if !proper && starts_sentence(&out, out.len()) {
            word = capitalized(&word);
        }
        out.extend_from_slice(&word);
        if !suffix.is_empty() {
            if proper {
                out.push(c('\''));
            }
            out.extend_from_slice(&suffix);
        }
        i = end;
    }
    out.extend_from_slice(&translated[pos..]);
    out
}

pub fn restore_terms(translated: &str, p: &ProtectedText) -> String {
    uni::string(&restore_terms16(&uni::utf16(translated), p))
}
