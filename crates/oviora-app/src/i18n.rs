//! The engine's own status texts (Chinese source strings) translated with i18n/catalog.json, the way
//! `src/ui/UiLanguage.cpp` does for the Qt interface: exact entries, `{}` slot patterns (also for a
//! message ending in a colon, followed by a path or a reason), nested Chinese in a slot, a technical
//! `[tag]` kept as it is, and texts split at "\n", "；" and " · ".

use std::collections::HashMap;
use std::sync::Mutex;

static CATALOG_JSON: &str = include_str!("../../../i18n/catalog.json");

struct Pattern {
    /// Literal pieces of the source around its slots (slots + 1 of them).
    source: Vec<String>,
    /// The translation's pieces around the same slots.
    target: Vec<String>,
    /// Length of the source pattern, for "longer first".
    len: usize,
}

struct Catalog {
    code: &'static str,
    exact: HashMap<String, String>,
    patterns: Vec<Pattern>,
}

fn has_han(s: &str) -> bool {
    s.chars().any(|c| ('\u{3400}'..='\u{9fff}').contains(&c))
}

/// Splits at `{...}` slots (std::format specs like `{:.1f}` are slots too).
fn pieces_of(s: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut chars = s.char_indices().peekable();
    let mut last = 0;
    while let Some((i, c)) = chars.next() {
        if c != '{' {
            continue;
        }
        // A slot is `{` + anything but braces + `}`
        let rest = &s[i + 1..];
        if let Some(end) = rest.find(['{', '}'])
            && rest.as_bytes()[end] == b'}'
        {
            out.last_mut().unwrap().push_str(&s[last..i]);
            out.push(String::new());
            last = i + 1 + end + 1;
            while chars.peek().is_some_and(|&(j, _)| j < last) {
                chars.next();
            }
        }
    }
    out.last_mut().unwrap().push_str(&s[last..]);
    out
}

/// `^p0(.+?)p1(.+?)…pn$` (dot matches newlines), lazy like Qt's regex: the first assignment with
/// the shortest captures from the left.
fn match_pattern<'a>(s: &'a str, pieces: &[String]) -> Option<Vec<&'a str>> {
    let rest = s.strip_prefix(pieces[0].as_str())?;
    let mut caps = Vec::with_capacity(pieces.len() - 1);
    if match_from(rest, &pieces[1..], &mut caps) { Some(caps) } else { None }
}

fn match_from<'a>(s: &'a str, pieces: &[String], caps: &mut Vec<&'a str>) -> bool {
    let Some((lit, more)) = pieces.split_first() else {
        return s.is_empty();
    };
    // The slot takes at least one character
    let mut starts = s.char_indices().skip(1).map(|(i, _)| i).chain(std::iter::once(s.len()));
    while let Some(cut) = starts.next() {
        let (cap, after) = s.split_at(cut);
        if more.is_empty() {
            // Last slot: the literal must end the text
            if after == lit.as_str() {
                caps.push(cap);
                return true;
            }
            continue;
        }
        if let Some(next) = after.strip_prefix(lit.as_str()) {
            caps.push(cap);
            if match_from(next, more, caps) {
                return true;
            }
            caps.pop();
        }
        let _ = &mut starts;
    }
    false
}

impl Catalog {
    fn load(code: &'static str) -> Option<Self> {
        let doc: serde_json::Value = serde_json::from_str(CATALOG_JSON).ok()?;
        let mut c = Catalog {
            code,
            exact: HashMap::new(),
            patterns: Vec::new(),
        };
        for e in doc.get("entries")?.as_array()? {
            let get = |k: &str| e.get(k).and_then(|v| v.as_str()).unwrap_or_default();
            // "zh" is the source text: Chinese for the engine's own strings, Turkish for Oviora's.
            // A language without its own text falls back to English, never to the source.
            let source = get("zh");
            let mut translated = get(code);
            if translated.is_empty() && code != "en" {
                translated = get("en");
            }
            if source.is_empty() || translated.is_empty() {
                continue;
            }
            let ctx = get("ctx");
            if !ctx.is_empty() {
                c.exact.insert(format!("{source}\u{4}{ctx}"), translated.to_owned());
                continue;
            }
            c.exact.insert(source.to_owned(), translated.to_owned());
            let formatted = source.contains('{') && source.contains('}');
            let prefix = source.ends_with('：') || source.ends_with(": ");
            if formatted || prefix {
                let (shape, target) = if prefix && !formatted {
                    (format!("{source}{{}}"), format!("{translated}{{}}"))
                } else {
                    (source.to_owned(), translated.to_owned())
                };
                let src = pieces_of(&shape);
                let tgt = pieces_of(&target);
                if src.len() > 1 && tgt.len() == src.len() {
                    // Qt sorts by the regex pattern's length; escaped literals + "(.+?)" per slot
                    let len = src.iter().map(|p| p.chars().count()).sum::<usize>() + 5 * (src.len() - 1) + 2;
                    c.patterns.push(Pattern { source: src, target: tgt, len });
                }
            }
        }
        // Longer patterns first: a short "…：{}" must not swallow a longer specific message
        c.patterns.sort_by(|a, b| b.len.cmp(&a.len));
        (!c.exact.is_empty()).then_some(c)
    }

    fn whole(&self, s: &str) -> Option<String> {
        if let Some(t) = self.exact.get(s) {
            return Some(t.clone());
        }
        for p in &self.patterns {
            let Some(caps) = match_pattern(s, &p.source) else { continue };
            let mut out = p.target[0].clone();
            for (i, cap) in caps.iter().enumerate() {
                // A slot holding Chinese text of its own (a nested message) is translated too
                if has_han(cap) {
                    out.push_str(&self.whole(cap).unwrap_or_default());
                } else {
                    out.push_str(cap);
                }
                out.push_str(&p.target[i + 1]);
            }
            return Some(out);
        }
        None
    }

    fn pieces(&self, s: &str, depth: u32) -> String {
        if let Some(w) = self.whole(s).filter(|w| !w.is_empty()) {
            return w;
        }
        if depth > 2 {
            return s.to_owned();
        }
        // A technical tag after the words ("低延迟 [format 16]") stays as it is
        if s.ends_with(']')
            && let Some(open) = s.rfind('[')
            && !s[open + 1..s.len() - 1].contains(['[', ']'])
        {
            let head = s[..open].trim_end();
            if has_han(head) {
                let tag = &s[head.len()..];
                return self.pieces(head, depth + 1) + tag;
            }
        }
        for sep in ["\n", "；", " · "] {
            if !s.contains(sep) {
                continue;
            }
            let parts: Vec<String> = s
                .split(sep)
                .map(|part| {
                    let trimmed = part.trim();
                    if !has_han(trimmed) {
                        return part.to_owned();
                    }
                    let done = self.pieces(trimmed, depth + 1);
                    part.replacen(trimmed, &done, 1)
                })
                .collect();
            // Full-width separators read oddly between Latin sentences
            let glue = if sep == "；" && self.code == "en" { "; " } else { sep };
            return parts.join(glue);
        }
        s.to_owned()
    }
}

struct State {
    code: &'static str,
    catalog: Option<Catalog>,
    cache: HashMap<String, String>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

#[cfg(windows)]
fn system_language() -> &'static str {
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // PRIMARYLANGID(lang): Turkish 0x1F, German 0x07, else English (UiLanguage.cpp::resolve)
    match unsafe { GetUserDefaultUILanguage() } & 0x03FF {
        0x1F => "tr",
        0x07 => "de",
        _ => "en",
    }
}

#[cfg(not(windows))]
fn system_language() -> &'static str {
    "tr"
}

/// Resolves a language preference ("auto", "tr", "en", "de") into an active catalog code.
pub fn resolve_language(pref: &str) -> &'static str {
    match pref {
        "tr" => "tr",
        "en" => "en",
        "de" => "de",
        _ => system_language(),
    }
}

/// Switches the active catalog language ("auto", "tr", "en", "de") and clears the translation cache.
pub fn set_language(pref: &str) -> &'static str {
    let code = resolve_language(pref);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = guard.as_ref()
        && s.code == code
    {
        return code;
    }
    *guard = Some(State {
        code,
        catalog: Catalog::load(code),
        cache: HashMap::new(),
    });
    code
}

/// Currently active catalog language code ("tr", "en", or "de").
#[allow(dead_code)]
pub fn current_language() -> &'static str {
    let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map(|s| s.code).unwrap_or("tr")
}

/// The text in the interface language (unchanged when it has no Chinese or no entry matches).
pub fn text(source: &str) -> String {
    if source.is_empty() || !has_han(source) {
        return source.to_owned();
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(|| State {
        code: "tr",
        catalog: Catalog::load("tr"),
        cache: HashMap::new(),
    });
    if let Some(t) = state.cache.get(source) {
        return t.clone();
    }
    let Some(c) = state.catalog.as_ref() else { return source.to_owned() };
    let out = c.pieces(source, 0);
    if state.cache.len() > 4096 {
        state.cache.clear();
    }
    state.cache.insert(source.to_owned(), out.clone());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_and_lazy_match() {
        let p = pieces_of("主机搜索发生错误（{}），详情见日志");
        assert_eq!(p, vec!["主机搜索发生错误（", "），详情见日志"]);
        assert_eq!(pieces_of("a {:.1f} b {} c"), vec!["a ", " b ", " c"]);
        let pat = pieces_of("x{}y{}z");
        assert_eq!(match_pattern("x1y2y3z", &pat), Some(vec!["1", "2y3"]));
        assert_eq!(match_pattern("xyz", &pat), None);
        let tail = pieces_of("前缀：{}");
        assert_eq!(match_pattern("前缀：C:\\a", &tail), Some(vec!["C:\\a"]));
    }

    #[test]
    fn engine_status_from_the_catalog() {
        set_language("tr");
        let s = "PS5 串流 | 输入 1920×1080 / 底图 1920×1080 / NR 1920×1080 / 光流 1920×1080 / FG与输出 1920×1080 | 原生NR（性能成本较高）";
        let t = text(s);
        assert!(!text("正在连接 PS5…").chars().any(|c| ('\u{3400}'..='\u{9fff}').contains(&c)));
        let _ = t;

        // Switching language reloads the catalog
        assert_eq!(set_language("en"), "en");
        let en = text(" · 当前默认");
        assert_eq!(en, " · current default");
        assert_eq!(set_language("de"), "de");
        let de = text(" · 当前默认");
        assert_eq!(de, " · aktueller Standard");
        assert_eq!(set_language("tr"), "tr");
        let tr = text(" · 当前默认");
        assert_eq!(tr, " · mevcut varsayılan");
    }
}
