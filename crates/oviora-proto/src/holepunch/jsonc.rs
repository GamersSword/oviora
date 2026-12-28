//! Bit-exact port of the json-c 0.19 tokener (`json_tokener_parse_ex`, non-strict default flags) and the
//! few json-c accessors holepunch.c uses (`json_object_object_get_ex`, `json_pointer_get`,
//! `json_object_get_int`, `json_object_get_int64`).
//!
//! json-c is lenient (comments, single quotes, trailing commas, case-insensitive literals, NaN/Infinity,
//! trailing data ignored) and the PSN payloads go through it, so the parser is a line-by-line port of the
//! C state machine rather than a strict JSON parser.

/// A json-c object. `Null` stands for the C `NULL` pointer json-c uses for the `null` literal.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    /// `null` (a NULL `json_object *` in C).
    Null,
    /// `json_type_boolean`.
    Bool(bool),
    /// `json_type_int` stored as int64.
    Int(i64),
    /// `json_type_int` stored as uint64 (only values above `i64::MAX`).
    UInt(u64),
    /// `json_type_double`.
    Double(f64),
    /// `json_type_string` (raw bytes, may contain NUL).
    Str(Vec<u8>),
    /// `json_type_array`.
    Array(Vec<Json>),
    /// `json_type_object`, insertion order; a repeated key replaces the value in place.
    Object(Vec<(Vec<u8>, Json)>),
}

/// The part of a C string before its first NUL.
pub fn cstr(b: &[u8]) -> &[u8] {
    match b.iter().position(|&x| x == 0) {
        Some(p) => &b[..p],
        None => b,
    }
}

impl Json {
    /// `json_object_object_get_ex`: `None` when `self` is not an object or has no such key.
    /// A present `null` value is `Some(&Json::Null)`.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(v) => v.iter().find(|(k, _)| k.as_slice() == key.as_bytes()).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `json_object_get_string` for strings, cut at the first NUL like the C callers' `strcmp`/`strlen`.
    pub fn as_cstr(&self) -> Option<&[u8]> {
        match self {
            Json::Str(s) => Some(cstr(s)),
            _ => None,
        }
    }

    /// `json_object_is_type(.., json_type_int)`.
    pub fn is_int(&self) -> bool {
        matches!(self, Json::Int(_) | Json::UInt(_))
    }

    /// `json_object_get_int64` (strings parsed with `strtoll`, out of range clamped).
    pub fn get_int64(&self) -> i64 {
        match self {
            Json::Int(v) => *v,
            Json::UInt(u) => (*u).min(i64::MAX as u64) as i64,
            Json::Double(d) => {
                if d.is_nan() {
                    i64::MIN
                } else if *d > i64::MAX as f64 {
                    i64::MAX
                } else if *d < i64::MIN as f64 {
                    i64::MIN
                } else {
                    *d as i64
                }
            }
            Json::Bool(b) => *b as i64,
            Json::Str(s) => strtoll(cstr(s)).unwrap_or(0),
            _ => 0,
        }
    }

    /// `json_object_get_int` (int64 clamped to the int32 range).
    pub fn get_int(&self) -> i32 {
        let v = match self {
            Json::Int(v) => *v,
            Json::UInt(u) => {
                if *u >= i64::MAX as u64 {
                    i64::MAX
                } else {
                    *u as i64
                }
            }
            Json::Str(s) => match strtoll(cstr(s)) {
                Some(v) => v,
                None => return 0,
            },
            Json::Double(d) => {
                if *d < i32::MIN as f64 {
                    return i32::MIN;
                }
                if *d > i32::MAX as f64 {
                    return i32::MAX;
                }
                if d.is_nan() {
                    return i32::MIN;
                }
                return *d as i32;
            }
            Json::Bool(b) => *b as i64,
            _ => 0,
        };
        v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    /// `json_pointer_get`: `None` when the path does not resolve.
    pub fn pointer(&self, path: &str) -> Option<&Json> {
        if path.is_empty() {
            return Some(self);
        }
        let mut cur = self;
        let mut rest = path.as_bytes();
        loop {
            if rest.first() != Some(&b'/') {
                return None;
            }
            rest = &rest[1..];
            let end = rest.iter().position(|&b| b == b'/');
            let seg = &rest[..end.unwrap_or(rest.len())];
            cur = match cur {
                Json::Array(a) => {
                    let idx = valid_index(seg)?;
                    match a.get(idx)? {
                        Json::Null => return None,
                        v => v,
                    }
                }
                Json::Object(_) => {
                    let key = replace_all(&replace_all(seg, b"~1", b'/'), b"~0", b'~');
                    let key = cstr(&key).to_vec();
                    match cur {
                        Json::Object(v) => v.iter().find(|(k, _)| *k == key).map(|(_, v)| v)?,
                        _ => unreachable!(),
                    }
                }
                _ => return None,
            };
            match end {
                Some(e) => rest = &rest[e..],
                None => return Some(cur),
            }
        }
    }
}

fn valid_index(seg: &[u8]) -> Option<usize> {
    if seg.len() == 1 {
        return if seg[0].is_ascii_digit() { Some((seg[0] - b'0') as usize) } else { None };
    }
    if seg.first() == Some(&b'0') || seg.is_empty() || !seg.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut v: u64 = 0;
    for &b in seg {
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    usize::try_from(v).ok()
}

fn replace_all(s: &[u8], occur: &[u8; 2], repl: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if i + 1 < s.len() && s[i] == occur[0] && s[i + 1] == occur[1] {
            out.push(repl);
            i += 2;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// C `strtoll(s, &end, 10)` as json-c's `json_parse_int64` uses it: `None` when no digits were read.
pub(crate) fn strtoll(s: &[u8]) -> Option<i64> {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    let start = i;
    let mut v: i128 = 0;
    while i < s.len() && s[i].is_ascii_digit() {
        if v < (1i128 << 70) {
            v = v * 10 + (s[i] - b'0') as i128;
        }
        i += 1;
    }
    if i == start {
        return None;
    }
    let v = if neg { -v } else { v };
    Some(v.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    Eatws,
    Start,
    Finish,
    Null,
    CommentStart,
    Comment,
    CommentEol,
    CommentEnd,
    String,
    StringEscape,
    EscapeUnicode,
    Boolean,
    Number,
    Array,
    ArrayAdd,
    ArraySep,
    ObjectFieldStart,
    ObjectField,
    ObjectFieldEnd,
    ObjectValue,
    ObjectValueAdd,
    ObjectSep,
    ArrayAfterSep,
    ObjectFieldStartAfterSep,
    Inf,
    EscapeUnicodeNeedEscape,
    EscapeUnicodeNeedU,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Err {
    Success,
    Continue,
    Fail,
}

struct Level {
    state: St,
    saved: St,
    current: Option<Json>,
    field: Option<Vec<u8>>,
}

const MAX_DEPTH: usize = 32;
const REPL: [u8; 3] = [0xEF, 0xBF, 0xBD];

struct Tok<'a> {
    buf: &'a [u8],
    explicit_len: bool,
    pos: usize,
    stack: Vec<Level>,
    depth: usize,
    pb: Vec<u8>,
    quote: u8,
    st_pos: usize,
    is_double: bool,
    ucs: u32,
    high: u32,
    err: Err,
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn ncase_eq(lit: &[u8], pb: &[u8], n: usize) -> bool {
    for i in 0..n {
        let a = lit.get(i).copied().unwrap_or(0);
        let b = pb.get(i).copied().unwrap_or(0);
        if !a.eq_ignore_ascii_case(&b) {
            return false;
        }
        if a == 0 {
            break;
        }
    }
    true
}

fn strtod_full(s: &[u8]) -> Option<f64> {
    // [-] (digits [. digits*] | . digits) [(e|E) [+|-] digits]   must cover the whole buffer
    let mut i = 0;
    let n = s.len();
    if i < n && (s[i] == b'-' || s[i] == b'+') {
        i += 1;
    }
    let int_start = i;
    while i < n && s[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < n && s[i] == b'.' {
        i += 1;
        let fs = i;
        while i < n && s[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fs;
    }
    if int_digits + frac_digits == 0 {
        return None;
    }
    let mantissa_end = i;
    if i < n && (s[i] == b'e' || s[i] == b'E') {
        let mut j = i + 1;
        if j < n && (s[j] == b'+' || s[j] == b'-') {
            j += 1;
        }
        let es = j;
        while j < n && s[j].is_ascii_digit() {
            j += 1;
        }
        if j > es {
            i = j;
        }
    }
    if i != n {
        return None;
    }
    // normalise for Rust: digits on both sides of '.'
    let mut t = String::new();
    for (k, &b) in s.iter().enumerate() {
        if b == b'.' {
            if k == 0 || !s[k - 1].is_ascii_digit() {
                t.push('0');
            }
            t.push('.');
            if k + 1 >= mantissa_end || !s[k + 1].is_ascii_digit() {
                t.push('0');
            }
        } else {
            t.push(b as char);
        }
    }
    t.parse::<f64>().ok()
}

impl<'a> Tok<'a> {
    fn peek(&mut self) -> Option<u8> {
        if self.explicit_len {
            if self.pos == self.buf.len() {
                let l = &self.stack[self.depth];
                self.err = if self.depth == 0 && l.state == St::Eatws && l.saved == St::Finish {
                    Err::Success
                } else {
                    Err::Continue
                };
                return None;
            }
            Some(self.buf[self.pos])
        } else {
            Some(self.buf.get(self.pos).copied().unwrap_or(0))
        }
    }

    fn reset_level(&mut self, d: usize) {
        let l = &mut self.stack[d];
        l.state = St::Eatws;
        l.saved = St::Start;
        l.current = None;
        l.field = None;
    }

    fn set(&mut self, state: St) {
        self.stack[self.depth].state = state;
    }
    fn set_saved(&mut self, saved: St) {
        self.stack[self.depth].saved = saved;
    }
    fn fin(&mut self) {
        self.set_saved(St::Finish);
        self.set(St::Eatws);
    }

    fn push_ucs(&mut self) {
        let u = self.ucs;
        if u < 0x80 {
            self.pb.push(u as u8);
        } else if u < 0x800 {
            self.pb.push(0xc0 | (u >> 6) as u8);
            self.pb.push(0x80 | (u & 0x3f) as u8);
        } else if u < 0x10000 {
            self.pb.push(0xe0 | (u >> 12) as u8);
            self.pb.push(0x80 | ((u >> 6) & 0x3f) as u8);
            self.pb.push(0x80 | (u & 0x3f) as u8);
        } else if u < 0x110000 {
            self.pb.push(0xf0 | ((u >> 18) & 0x07) as u8);
            self.pb.push(0x80 | ((u >> 12) & 0x3f) as u8);
            self.pb.push(0x80 | ((u >> 6) & 0x3f) as u8);
            self.pb.push(0x80 | (u & 0x3f) as u8);
        } else {
            self.pb.extend_from_slice(&REPL);
        }
    }

    fn make_number(&mut self) -> Option<Json> {
        let pb = &self.pb;
        if !self.is_double && pb.first() == Some(&b'-') {
            return strtoll(pb).map(Json::Int);
        }
        if !self.is_double && pb.first() != Some(&b'-') {
            let mut v: u128 = 0;
            let mut any = false;
            for &b in pb.iter() {
                if !b.is_ascii_digit() {
                    break;
                }
                any = true;
                if v <= u64::MAX as u128 {
                    v = v * 10 + (b - b'0') as u128;
                }
            }
            if !any {
                return None;
            }
            let v = v.min(u64::MAX as u128) as u64;
            return Some(if v <= i64::MAX as u64 { Json::Int(v as i64) } else { Json::UInt(v) });
        }
        strtod_full(pb).map(Json::Double)
    }

    #[allow(clippy::cognitive_complexity)]
    fn run(&mut self) -> Option<Json> {
        let mut c: u8 = 1;
        let mut obj: Option<Json> = None;
        'main: loop {
            c = match self.peek() {
                Some(x) => x,
                None => break 'main,
            };
            'redo: loop {
                let d = self.depth;
                match self.stack[d].state {
                    St::Eatws => {
                        while is_ws(c) {
                            self.pos += 1;
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                        if c == b'/' {
                            self.pb.clear();
                            self.pb.push(c);
                            self.set(St::CommentStart);
                        } else {
                            let s = self.stack[d].saved;
                            self.set(s);
                            continue 'redo;
                        }
                    }
                    St::Start => match c {
                        b'{' => {
                            self.set(St::Eatws);
                            self.set_saved(St::ObjectFieldStart);
                            self.stack[d].current = Some(Json::Object(Vec::new()));
                        }
                        b'[' => {
                            self.set(St::Eatws);
                            self.set_saved(St::Array);
                            self.stack[d].current = Some(Json::Array(Vec::new()));
                        }
                        b'I' | b'i' => {
                            self.set(St::Inf);
                            self.pb.clear();
                            self.st_pos = 0;
                            continue 'redo;
                        }
                        b'N' | b'n' => {
                            self.set(St::Null);
                            self.pb.clear();
                            self.st_pos = 0;
                            continue 'redo;
                        }
                        b'\'' | b'"' => {
                            self.set(St::String);
                            self.pb.clear();
                            self.quote = c;
                        }
                        b'T' | b't' | b'F' | b'f' => {
                            self.set(St::Boolean);
                            self.pb.clear();
                            self.st_pos = 0;
                            continue 'redo;
                        }
                        b'0'..=b'9' | b'-' => {
                            self.set(St::Number);
                            self.pb.clear();
                            self.is_double = false;
                            continue 'redo;
                        }
                        _ => {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    },
                    St::Finish => {
                        if d == 0 {
                            break 'main;
                        }
                        obj = self.stack[d].current.take();
                        self.reset_level(d);
                        self.depth -= 1;
                        continue 'redo;
                    }
                    St::Inf => {
                        const INF: &[u8] = b"Infinity";
                        const INV: &[u8] = b"iNFINITY";
                        while self.st_pos < INF.len() {
                            if c != INF[self.st_pos] && c != INV[self.st_pos] {
                                self.err = Err::Fail;
                                break 'main;
                            }
                            self.st_pos += 1;
                            self.pos += 1;
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                        let neg = self.pb.first() == Some(&b'-');
                        self.stack[d].current =
                            Some(Json::Double(if neg { f64::NEG_INFINITY } else { f64::INFINITY }));
                        self.fin();
                        continue 'redo;
                    }
                    St::Null => {
                        self.pb.push(c);
                        let size = (self.st_pos + 1).min(4);
                        let size_nan = (self.st_pos + 1).min(3);
                        if ncase_eq(b"null", &self.pb, size) {
                            if self.st_pos == 4 {
                                self.stack[d].current = None;
                                self.fin();
                                continue 'redo;
                            }
                        } else if ncase_eq(b"NaN", &self.pb, size_nan) {
                            if self.st_pos == 3 {
                                self.stack[d].current = Some(Json::Double(f64::NAN));
                                self.fin();
                                continue 'redo;
                            }
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                        self.st_pos += 1;
                    }
                    St::CommentStart => {
                        if c == b'*' {
                            self.set(St::Comment);
                        } else if c == b'/' {
                            self.set(St::CommentEol);
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    }
                    St::Comment => {
                        while c != b'*' {
                            self.pos += 1;
                            if c == 0 {
                                break 'main;
                            }
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                        self.set(St::CommentEnd);
                    }
                    St::CommentEol => {
                        while c != b'\n' {
                            self.pos += 1;
                            if c == 0 {
                                break 'main;
                            }
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                        self.set(St::Eatws);
                    }
                    St::CommentEnd => {
                        if c == b'/' {
                            self.set(St::Eatws);
                        } else {
                            self.set(St::Comment);
                        }
                    }
                    St::String | St::ObjectField => {
                        let is_field = self.stack[d].state == St::ObjectField;
                        loop {
                            if c == self.quote {
                                if is_field {
                                    self.stack[d].field = Some(cstr(&self.pb).to_vec());
                                    self.set_saved(St::ObjectFieldEnd);
                                    self.set(St::Eatws);
                                } else {
                                    self.stack[d].current = Some(Json::Str(self.pb.clone()));
                                    self.fin();
                                }
                                break;
                            } else if c == b'\\' {
                                self.set_saved(if is_field { St::ObjectField } else { St::String });
                                self.set(St::StringEscape);
                                break;
                            }
                            self.pb.push(c);
                            self.pos += 1;
                            if c == 0 {
                                break 'main;
                            }
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                    }
                    St::StringEscape => match c {
                        b'"' | b'\\' | b'/' => {
                            self.pb.push(c);
                            let s = self.stack[d].saved;
                            self.set(s);
                        }
                        b'b' | b'n' | b'r' | b't' | b'f' => {
                            self.pb.push(match c {
                                b'b' => 8,
                                b'n' => b'\n',
                                b'r' => b'\r',
                                b't' => b'\t',
                                _ => 12,
                            });
                            let s = self.stack[d].saved;
                            self.set(s);
                        }
                        b'u' => {
                            self.ucs = 0;
                            self.st_pos = 0;
                            self.set(St::EscapeUnicode);
                        }
                        _ => {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    },
                    St::EscapeUnicode => {
                        loop {
                            if c == 0 || !c.is_ascii_hexdigit() {
                                self.err = Err::Fail;
                                break 'main;
                            }
                            let h = if c <= b'9' { c - b'0' } else { (c & 7) + 9 } as u32;
                            self.ucs |= h << ((3 - self.st_pos) * 4);
                            self.st_pos += 1;
                            if self.st_pos >= 4 {
                                break;
                            }
                            self.pos += 1;
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                        self.st_pos = 0;
                        if self.high != 0 {
                            if self.ucs & 0xFFFF_FC00 == 0xDC00 {
                                self.ucs = ((self.high & 0x3FF) << 10) + (self.ucs & 0x3FF) + 0x10000;
                            } else {
                                self.pb.extend_from_slice(&REPL);
                            }
                            self.high = 0;
                        }
                        let u = self.ucs;
                        if u >= 0x800 && u & 0xFFFF_FC00 == 0xD800 {
                            self.high = u;
                            self.ucs = 0;
                            self.set(St::EscapeUnicodeNeedEscape);
                        } else {
                            if u >= 0x800 && u & 0xFFFF_FC00 == 0xDC00 {
                                self.pb.extend_from_slice(&REPL);
                            } else {
                                self.push_ucs();
                            }
                            let s = self.stack[d].saved;
                            self.set(s);
                        }
                    }
                    St::EscapeUnicodeNeedEscape => {
                        if c != b'\\' {
                            self.pb.extend_from_slice(&REPL);
                            self.high = 0;
                            self.ucs = 0;
                            self.st_pos = 0;
                            let s = self.stack[d].saved;
                            self.set(s);
                            continue 'redo;
                        }
                        self.set(St::EscapeUnicodeNeedU);
                    }
                    St::EscapeUnicodeNeedU => {
                        if c != b'u' {
                            self.pb.extend_from_slice(&REPL);
                            self.high = 0;
                            self.ucs = 0;
                            self.st_pos = 0;
                            self.set(St::StringEscape);
                            continue 'redo;
                        }
                        self.set(St::EscapeUnicode);
                    }
                    St::Boolean => {
                        self.pb.push(c);
                        let s1 = (self.st_pos + 1).min(4);
                        let s2 = (self.st_pos + 1).min(5);
                        if ncase_eq(b"true", &self.pb, s1) {
                            if self.st_pos == 4 {
                                self.stack[d].current = Some(Json::Bool(true));
                                self.fin();
                                continue 'redo;
                            }
                        } else if ncase_eq(b"false", &self.pb, s2) {
                            if self.st_pos == 5 {
                                self.stack[d].current = Some(Json::Bool(false));
                                self.fin();
                                continue 'redo;
                            }
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                        self.st_pos += 1;
                    }
                    St::Number => {
                        let mut case_len = 0usize;
                        let mut is_exp = false;
                        let mut neg_ok = true;
                        let mut pos_ok = false;
                        while c != 0
                            && (c.is_ascii_digit()
                                || (!is_exp && (c == b'e' || c == b'E'))
                                || (neg_ok && c == b'-')
                                || (pos_ok && c == b'+')
                                || (!self.is_double && c == b'.'))
                        {
                            pos_ok = false;
                            neg_ok = false;
                            case_len += 1;
                            match c {
                                b'.' => {
                                    self.is_double = true;
                                    pos_ok = true;
                                    neg_ok = true;
                                }
                                b'e' | b'E' => {
                                    is_exp = true;
                                    self.is_double = true;
                                    pos_ok = true;
                                    neg_ok = true;
                                }
                                _ => {}
                            }
                            self.pb.push(c);
                            self.pos += 1;
                            c = match self.peek() {
                                Some(x) => x,
                                None => break 'main,
                            };
                        }
                        if d > 0 && !matches!(c, b',' | b']' | b'}' | b'/' | b'I' | b'i') && !is_ws(c) {
                            self.err = Err::Fail;
                            break 'main;
                        }
                        if self.pb.first() == Some(&b'-') && case_len <= 1 && (c == b'i' || c == b'I') {
                            self.set(St::Inf);
                            self.st_pos = 0;
                            continue 'redo;
                        }
                        if self.is_double {
                            while self.pb.len() > 1 && matches!(self.pb.last(), Some(b'e' | b'E' | b'-' | b'+')) {
                                self.pb.pop();
                            }
                        }
                        match self.make_number() {
                            Some(v) => self.stack[d].current = Some(v),
                            None => {
                                self.err = Err::Fail;
                                break 'main;
                            }
                        }
                        self.fin();
                        continue 'redo;
                    }
                    St::Array | St::ArrayAfterSep => {
                        if c == b']' {
                            self.fin();
                        } else {
                            if d >= MAX_DEPTH - 1 {
                                self.err = Err::Fail;
                                break 'main;
                            }
                            self.set(St::ArrayAdd);
                            self.depth += 1;
                            self.reset_level(d + 1);
                            continue 'redo;
                        }
                    }
                    St::ArrayAdd => {
                        let v = obj.take().unwrap_or(Json::Null);
                        if let Some(Json::Array(a)) = &mut self.stack[d].current {
                            a.push(v);
                        }
                        self.set_saved(St::ArraySep);
                        self.set(St::Eatws);
                        continue 'redo;
                    }
                    St::ArraySep => {
                        if c == b']' {
                            self.fin();
                        } else if c == b',' {
                            self.set_saved(St::ArrayAfterSep);
                            self.set(St::Eatws);
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    }
                    St::ObjectFieldStart | St::ObjectFieldStartAfterSep => {
                        if c == b'}' {
                            self.fin();
                        } else if c == b'"' || c == b'\'' {
                            self.quote = c;
                            self.pb.clear();
                            self.set(St::ObjectField);
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    }
                    St::ObjectFieldEnd => {
                        if c == b':' {
                            self.set_saved(St::ObjectValue);
                            self.set(St::Eatws);
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    }
                    St::ObjectValue => {
                        if d >= MAX_DEPTH - 1 {
                            self.err = Err::Fail;
                            break 'main;
                        }
                        self.set(St::ObjectValueAdd);
                        self.depth += 1;
                        self.reset_level(d + 1);
                        continue 'redo;
                    }
                    St::ObjectValueAdd => {
                        let v = obj.take().unwrap_or(Json::Null);
                        let key = self.stack[d].field.take().unwrap_or_default();
                        if let Some(Json::Object(o)) = &mut self.stack[d].current {
                            if let Some(e) = o.iter_mut().find(|(k, _)| *k == key) {
                                e.1 = v;
                            } else {
                                o.push((key, v));
                            }
                        }
                        self.set_saved(St::ObjectSep);
                        self.set(St::Eatws);
                        continue 'redo;
                    }
                    St::ObjectSep => {
                        if c == b'}' {
                            self.fin();
                        } else if c == b',' {
                            self.set_saved(St::ObjectFieldStartAfterSep);
                            self.set(St::Eatws);
                        } else {
                            self.err = Err::Fail;
                            break 'main;
                        }
                    }
                }
                break 'redo;
            }
            self.pos += 1;
            if c == 0 {
                break 'main;
            }
        }
        if c == 0 {
            let l = &self.stack[self.depth];
            if l.state != St::Finish && l.saved != St::Finish {
                self.err = Err::Fail;
            }
        }
        if self.err == Err::Success {
            let d = self.depth;
            return Some(self.stack[d].current.take().unwrap_or(Json::Null));
        }
        None
    }
}

fn parse_impl(buf: &[u8], explicit_len: bool) -> Option<Json> {
    let mut t = Tok {
        buf,
        explicit_len,
        pos: 0,
        stack: (0..MAX_DEPTH)
            .map(|_| Level { state: St::Eatws, saved: St::Start, current: None, field: None })
            .collect(),
        depth: 0,
        pb: Vec::new(),
        quote: b'"',
        st_pos: 0,
        is_double: false,
        ucs: 0,
        high: 0,
        err: Err::Success,
    };
    t.run()
}

/// `json_tokener_parse_ex(tok, buf, len)` with a fresh tokener: `None` on error (or when more input is
/// needed). The `null` literal gives `Some(Json::Null)` (C: NULL with `json_tokener_success`).
pub fn parse_ex(buf: &[u8]) -> Option<Json> {
    parse_impl(buf, true)
}

/// `json_tokener_parse(str)`: parses the C string `buf` (cut at its first NUL); `None` on error.
pub fn parse_cstr(buf: &[u8]) -> Option<Json> {
    parse_impl(cstr(buf), false)
}
