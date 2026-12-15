//! Golden vectors: the real C++ code (SubtitleText.cpp, GameGlossary.cpp, the pure parts of TranslationMemory.cpp
//! and SubtitleTranslator.cpp) was run over thousands of inputs by the harness in
//! E:\claude\Project-Oviora\06-test\rust\subtitle-harness (harness.cpp, build.bat); its JSONL output is in tests/vectors/.
//! Every Rust result must equal the C++ one exactly (strings compared as UTF-16, doubles bit for bit).

use oviora_subtitle::{self as sub, Dictionary, Glossary, ProtectedText, Rect, Words};
use std::collections::HashMap;
use std::path::PathBuf;

// ---- a small JSON reader: strings come back as UTF-16 so lone surrogates (\uD83D) survive ----

#[derive(Clone, Debug, PartialEq)]
enum V {
    Null,
    Bool(bool),
    Num(f64),
    Str(Vec<u16>),
    Arr(Vec<V>),
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }
    fn value(&mut self) -> V {
        self.ws();
        match self.b[self.i] {
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                self.ws();
                if self.b[self.i] == b']' {
                    self.i += 1;
                    return V::Arr(v);
                }
                loop {
                    v.push(self.value());
                    self.ws();
                    let c = self.b[self.i];
                    self.i += 1;
                    if c == b']' {
                        return V::Arr(v);
                    }
                    assert_eq!(c, b',');
                }
            }
            b'"' => {
                self.i += 1;
                let mut bytes = Vec::new();
                let mut out: Vec<u16> = Vec::new();
                let flush = |bytes: &mut Vec<u8>, out: &mut Vec<u16>| {
                    out.extend(std::str::from_utf8(bytes).unwrap().encode_utf16());
                    bytes.clear();
                };
                loop {
                    let c = self.b[self.i];
                    self.i += 1;
                    match c {
                        b'"' => break,
                        b'\\' => {
                            flush(&mut bytes, &mut out);
                            let e = self.b[self.i];
                            self.i += 1;
                            match e {
                                b'u' => {
                                    let h =
                                        std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap();
                                    out.push(u16::from_str_radix(h, 16).unwrap());
                                    self.i += 4;
                                }
                                b'n' => out.push(10),
                                b't' => out.push(9),
                                b'r' => out.push(13),
                                b'/' => out.push(b'/' as u16),
                                other => out.push(u16::from(other)),
                            }
                        }
                        _ => bytes.push(c),
                    }
                }
                flush(&mut bytes, &mut out);
                V::Str(out)
            }
            b't' => {
                self.i += 4;
                V::Bool(true)
            }
            b'f' => {
                self.i += 5;
                V::Bool(false)
            }
            b'n' => {
                self.i += 4;
                V::Null
            }
            _ => {
                let s = self.i;
                while self.i < self.b.len()
                    && matches!(
                        self.b[self.i],
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
                    )
                {
                    self.i += 1;
                }
                V::Num(
                    std::str::from_utf8(&self.b[s..self.i])
                        .unwrap()
                        .parse()
                        .unwrap(),
                )
            }
        }
    }
}

impl V {
    fn s16(&self) -> &[u16] {
        match self {
            V::Str(s) => s,
            other => panic!("not a string: {other:?}"),
        }
    }
    fn s(&self) -> String {
        String::from_utf16(self.s16()).expect("valid UTF-16 input")
    }
    fn b(&self) -> bool {
        match self {
            V::Bool(b) => *b,
            other => panic!("not a bool: {other:?}"),
        }
    }
    fn n(&self) -> f64 {
        match self {
            V::Num(n) => *n,
            other => panic!("not a number: {other:?}"),
        }
    }
    fn arr(&self) -> &[V] {
        match self {
            V::Arr(a) => a,
            other => panic!("not an array: {other:?}"),
        }
    }
    fn strs(&self) -> Vec<Vec<u16>> {
        self.arr().iter().map(|v| v.s16().to_vec()).collect()
    }
}

fn vectors(name: &str) -> Vec<Vec<V>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors")
        .join(name);
    let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    data.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| match (P { b: l, i: 0 }).value() {
            V::Arr(a) => a,
            _ => panic!("not an array line"),
        })
        .collect()
}

fn u(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Collects mismatches so one run shows them all
struct Check {
    name: &'static str,
    total: usize,
    failed: Vec<String>,
}

impl Check {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            total: 0,
            failed: Vec::new(),
        }
    }
    fn eq<T: PartialEq + std::fmt::Debug>(
        &mut self,
        what: &str,
        input: &dyn std::fmt::Debug,
        got: T,
        want: T,
    ) {
        self.total += 1;
        if got != want && self.failed.len() < 40 {
            self.failed
                .push(format!("{what}({input:?}): got {got:?}, want {want:?}"));
        } else if got != want {
            self.failed.push(String::new());
        }
    }
    fn str16(&mut self, what: &str, input: &dyn std::fmt::Debug, got: &[u16], want: &[u16]) {
        self.eq(
            what,
            input,
            String::from_utf16_lossy(got) + &format!(" {:?}", lone(got)),
            String::from_utf16_lossy(want) + &format!(" {:?}", lone(want)),
        );
    }
    fn done(self) {
        eprintln!(
            "{}: {} checks, {} failed",
            self.name,
            self.total,
            self.failed.len()
        );
        if !self.failed.is_empty() {
            let shown: Vec<_> = self.failed.iter().filter(|s| !s.is_empty()).collect();
            panic!(
                "{}: {} of {} differ from C++:\n{:#?}",
                self.name,
                self.failed.len(),
                self.total,
                shown
            );
        }
    }
}

/// Lone surrogates of a string (which the lossy display hides)
fn lone(s: &[u16]) -> Vec<u16> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if (0xD800..0xDC00).contains(&s[i])
            && i + 1 < s.len()
            && (0xDC00..0xE000).contains(&s[i + 1])
        {
            i += 2;
            continue;
        }
        if (0xD800..0xE000).contains(&s[i]) {
            out.push(s[i]);
        }
        i += 1;
    }
    out
}

#[test]
fn text_vectors() {
    let mut c = Check::new("text.jsonl");
    let mut extra = Words::new();
    let plain = Words::new();
    for v in vectors("text.jsonl") {
        match v[0].s().as_str() {
            "extra" => {
                extra =
                    Words::with_extra(v[1].strs().iter().map(|w| String::from_utf16(w).unwrap()))
            }
            "t" => {
                let input = v[1].s();
                let i16 = v[1].s16();
                c.str16(
                    "normalize",
                    &input,
                    &sub::normalize_for_compare16(i16),
                    v[2].s16(),
                );
                c.str16("clean", &input, &sub::clean_ocr_text16(i16), v[3].s16());
                c.eq(
                    "sentence_words",
                    &input,
                    sub::sentence_words16(i16),
                    v[4].strs(),
                );
                c.str16("row_noise", &input, &sub::row_noise16(i16), v[5].s16());
                c.str16(
                    "text_reason",
                    &input,
                    &sub::text_reason_with16(i16, &plain),
                    v[6].s16(),
                );
                c.str16(
                    "submit_reason",
                    &input,
                    &sub::submit_reason_with16(i16, &plain),
                    v[7].s16(),
                );
                c.str16(
                    "text_reason+extra",
                    &input,
                    &sub::text_reason_with16(i16, &extra),
                    v[8].s16(),
                );
                c.str16(
                    "submit_reason+extra",
                    &input,
                    &sub::submit_reason_with16(i16, &extra),
                    v[9].s16(),
                );
                c.eq("line_sha", &input, sub::line_sha16(i16), v[10].s());
                // The &str wrappers agree with the exact ones on valid text
                c.eq("clean(str)", &input, sub::clean_ocr_text(&input), v[3].s());
                c.eq(
                    "text_reason(str)",
                    &input,
                    sub::text_reason_with(&input, &plain),
                    v[6].s(),
                );
            }
            "p" => {
                let (a, b) = (v[1].s16(), v[2].s16());
                let input = (v[1].s(), v[2].s());
                c.eq(
                    "levenshtein",
                    &input,
                    sub::levenshtein16(a, b) as f64,
                    v[3].n(),
                );
                c.eq(
                    "similarity",
                    &input,
                    sub::text_similarity16(a, b).to_bits(),
                    v[4].n().to_bits(),
                );
                c.eq(
                    "texts_similar",
                    &input,
                    sub::texts_similar(&input.0, &input.1),
                    v[5].b(),
                );
                c.eq("partial_read", &input, sub::partial_read16(a, b), v[6].b());
            }
            "h" => {
                let ints = |x: &V| x.arr().iter().map(|n| n.n() as i32).collect::<Vec<_>>();
                let (h, l) = (ints(&v[1]), ints(&v[2]));
                let want: Vec<bool> = v[3].arr().iter().map(V::b).collect();
                c.eq("height_keep", &(&h, &l), sub::height_keep(&h, &l), want);
            }
            "pl" => {
                let rect = |x: &V| {
                    let a = x.arr();
                    Rect {
                        x: a[0].n(),
                        y: a[1].n(),
                        w: a[2].n(),
                        h: a[3].n(),
                    }
                };
                let (a, b) = (rect(&v[1]), rect(&v[3]));
                let (al, bl) = (v[2].n() as i32, v[4].n() as i32);
                c.eq(
                    "same_place",
                    &(a, al, b, bl),
                    sub::same_place(a, al, b, bl),
                    v[5].b(),
                );
            }
            other => panic!("unknown vector {other}"),
        }
    }
    c.done();
}

#[test]
fn memory_vectors() {
    let mut c = Check::new("memory.jsonl");
    for v in vectors("memory.jsonl") {
        assert_eq!(v[0].s(), "game");
        c.str16(
            "game_key",
            &v[1].s(),
            &sub::game_key16(v[1].s16()),
            v[2].s16(),
        );
    }
    c.done();
}

#[test]
fn translator_vectors() {
    let mut c = Check::new("translator.jsonl");
    let mut dict = Dictionary::new();
    for v in vectors("translator.jsonl") {
        match v[0].s().as_str() {
            "html" => c.str16(
                "html_unescaped",
                &v[1].s(),
                &sub::html_unescaped16(v[1].s16()),
                v[2].s16(),
            ),
            "think" => c.str16(
                "strip_think",
                &v[1].s(),
                &sub::strip_think16(v[1].s16()),
                v[2].s16(),
            ),
            "dnew" => dict = Dictionary::new(),
            "dadd" => dict.add16(v[1].s16(), v[2].s16()),
            "dwords" => c.eq(
                "dictionary words",
                &"",
                dict.words16().into_iter().collect::<Vec<_>>(),
                v[1].strs(),
            ),
            "dfind" => c.str16(
                "dictionary find",
                &v[1].s(),
                &dict.find16(v[1].s16()),
                v[2].s16(),
            ),
            other => panic!("unknown vector {other}"),
        }
    }
    c.done();
}

#[test]
fn glossary_vectors() {
    let mut c = Check::new("glossary.jsonl");
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors");
    let mut cache: HashMap<(String, String), Option<Glossary>> = HashMap::new();
    let mut last_protected: Option<ProtectedText> = None;
    for v in vectors("glossary.jsonl") {
        let kind = v[0].s();
        if kind == "harm" {
            let input = (v[1].s(), v[2].s(), v[3].b());
            c.str16(
                "harmonize_suffix",
                &input,
                &sub::harmonize_suffix16(v[1].s16(), v[2].s16(), v[3].b()),
                v[4].s16(),
            );
            continue;
        }
        let key = (v[1].s(), v[2].s());
        let g = cache
            .entry(key.clone())
            .or_insert_with(|| Glossary::load_dir(&base.join(&key.0), &key.1));
        match kind.as_str() {
            "load" => {
                if v[3] == V::Null {
                    c.eq("load (none)", &key, g.is_none(), true);
                    continue;
                }
                let Some(g) = g else {
                    c.eq("load (some)", &key, false, true);
                    continue;
                };
                c.eq(
                    "games",
                    &key,
                    g.games.iter().map(|s| u(s)).collect::<Vec<_>>(),
                    v[3].strs(),
                );
                let terms: Vec<Vec<Vec<u16>>> = v[4].arr().iter().map(V::strs).collect();
                let got: Vec<Vec<Vec<u16>>> =
                    g.terms().iter().map(|(a, b)| vec![u(a), u(b)]).collect();
                c.eq("terms", &key, got, terms);
                c.eq(
                    "keep",
                    &key,
                    g.keep().iter().map(|s| u(s)).collect::<Vec<_>>(),
                    v[5].strs(),
                );
                c.eq(
                    "entry order",
                    &key,
                    g.entry_order().iter().map(|s| u(s)).collect::<Vec<_>>(),
                    v[6].strs(),
                );
            }
            "prot" => {
                let g = g.as_ref().expect("glossary");
                let input = (key.1.clone(), v[3].s(), v[4].b());
                let p = g.protect16(v[3].s16(), v[4].b());
                c.str16("protect text", &input, &p.text, v[5].s16());
                c.eq("protect words", &input, p.words.clone(), v[6].strs());
                c.eq(
                    "protect proper",
                    &input,
                    p.proper_name.clone(),
                    v[7].arr().iter().map(V::b).collect::<Vec<_>>(),
                );
                c.eq(
                    "protect foreign",
                    &input,
                    p.foreign.clone(),
                    v[8].arr().iter().map(V::b).collect::<Vec<_>>(),
                );
                last_protected = Some(p);
            }
            "hint" => {
                let g = g.as_ref().expect("glossary");
                let input = (key.1.clone(), v[3].s(), v[4].b());
                c.str16("hint", &input, &g.hint16(v[3].s16(), v[4].b()), v[5].s16());
            }
            "rest" => {
                // Restored from the ProtectedText of the same source just checked (rebuilt to be independent)
                let g = g.as_ref().expect("glossary");
                let p = g.protect16(v[3].s16(), v[4].b());
                if let Some(lp) = &last_protected {
                    assert_eq!(lp.text, p.text);
                }
                let input = (key.1.clone(), v[5].s());
                c.str16(
                    "restore",
                    &input,
                    &sub::restore_terms16(v[5].s16(), &p),
                    v[6].s16(),
                );
            }
            other => panic!("unknown vector {other}"),
        }
    }
    c.done();
}
