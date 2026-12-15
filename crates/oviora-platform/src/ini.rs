//! A minimal reader/writer for the `QSettings::IniFormat` files the C++ app writes (`platform.ini`).
//!
//! Only what Oviora's own keys need: `[section]` groups, `key=value` lines, QSettings' value
//! quoting/escaping (`"..."`, `\\`, `\"`, `\n`, `\xHHHH`) and its `@` prefix rules. Lines this
//! module does not understand are kept as they are, so a rewrite never drops another component's keys.

/// One line of the file, kept in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Section(String),
    Entry { key: String, raw: String },
    Other(String),
}

/// An INI document that preserves everything it does not change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IniDoc {
    lines: Vec<Line>,
}

impl IniDoc {
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut lines = Vec::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
                lines.push(Line::Section(line[1..line.len() - 1].trim().to_string()));
            } else if !line.starts_with(';') && !line.starts_with('#') && line.contains('=') {
                let (k, v) = line.split_once('=').unwrap_or((line, ""));
                lines.push(Line::Entry {
                    key: k.trim().to_string(),
                    raw: v.trim().to_string(),
                });
            } else {
                lines.push(Line::Other(raw_line.to_string()));
            }
        }
        Self { lines }
    }

    /// The unescaped value of `section/key` (QSettings' `[General]` for keys without a group).
    pub fn get(&self, section: &str, key: &str) -> Option<String> {
        let mut current = String::new();
        for line in &self.lines {
            match line {
                Line::Section(s) => current = s.clone(),
                Line::Entry { key: k, raw } if current.eq_ignore_ascii_case(section) && k == key => {
                    return Some(unescape_value(raw));
                }
                _ => {}
            }
        }
        None
    }

    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        let escaped = escape_value(value);
        let mut current = String::new();
        let mut section_end: Option<usize> = None;
        for (i, line) in self.lines.iter_mut().enumerate() {
            match line {
                Line::Section(s) => current = s.clone(),
                Line::Entry { key: k, raw } if current.eq_ignore_ascii_case(section) => {
                    if k == key {
                        *raw = escaped;
                        return;
                    }
                    section_end = Some(i + 1);
                }
                _ => {}
            }
            if current.eq_ignore_ascii_case(section) && section_end.is_none() {
                section_end = Some(i + 1);
            }
        }
        let entry = Line::Entry {
            key: key.to_string(),
            raw: escaped,
        };
        match section_end {
            Some(at) => self.lines.insert(at, entry),
            None => {
                if self.lines.last().is_some_and(|l| !matches!(l, Line::Other(s) if s.trim().is_empty())) {
                    self.lines.push(Line::Other(String::new()));
                }
                self.lines.push(Line::Section(section.to_string()));
                self.lines.push(entry);
            }
        }
    }

    pub fn remove(&mut self, section: &str, key: &str) {
        let mut current = String::new();
        self.lines.retain(|line| match line {
            Line::Section(s) => {
                current = s.clone();
                true
            }
            Line::Entry { key: k, .. } => !(current.eq_ignore_ascii_case(section) && k == key),
            Line::Other(_) => true,
        });
    }

    /// Serialized with `\r\n` like QSettings on Windows.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            match line {
                Line::Section(s) => {
                    out.push('[');
                    out.push_str(s);
                    out.push(']');
                }
                Line::Entry { key, raw } => {
                    out.push_str(key);
                    out.push('=');
                    out.push_str(raw);
                }
                Line::Other(s) => out.push_str(s),
            }
            out.push_str("\r\n");
        }
        out
    }
}

/// QSettings' value unescaping (`iniUnescapedStringList`, single value) plus its `@` variant prefixes.
pub fn unescape_value(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    let mut in_quotes = false;
    let mut pending_high: Option<u16> = None;
    while let Some(c) = chars.next() {
        match c {
            '"' => in_quotes = !in_quotes,
            '\\' => match chars.next() {
                Some('a') => out.push('\u{7}'),
                Some('b') => out.push('\u{8}'),
                Some('f') => out.push('\u{c}'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('v') => out.push('\u{b}'),
                Some('x') => {
                    let mut code: u32 = 0;
                    let mut digits = 0;
                    while let Some(&h) = chars.peek() {
                        let Some(d) = h.to_digit(16) else { break };
                        code = code.wrapping_mul(16).wrapping_add(d);
                        digits += 1;
                        chars.next();
                    }
                    if digits > 0 {
                        push_utf16_unit(&mut out, code as u16, &mut pending_high);
                    }
                }
                Some(other) => out.push(other),
                None => {}
            },
            ' ' | '\t' if !in_quotes && out.is_empty() => {}
            _ => out.push(c),
        }
    }
    if !raw.contains('"') {
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
    }
    if let Some(rest) = out.strip_prefix("@@") {
        return format!("@{rest}");
    }
    if let Some(inner) = out.strip_prefix("@String(").and_then(|s| s.strip_suffix(')')) {
        return inner.to_string();
    }
    if out == "@Invalid()" {
        return String::new();
    }
    out
}

fn push_utf16_unit(out: &mut String, unit: u16, pending_high: &mut Option<u16>) {
    if (0xD800..0xDC00).contains(&unit) {
        *pending_high = Some(unit);
        return;
    }
    if let Some(high) = pending_high.take()
        && (0xDC00..0xE000).contains(&unit)
    {
        if let Some(c) = char::decode_utf16([high, unit]).next().and_then(Result::ok) {
            out.push(c);
        }
        return;
    }
    if let Some(c) = char::from_u32(u32::from(unit)) {
        out.push(c);
    }
}

/// QSettings' value escaping (`iniEscapedString`): quoted when it holds `;`, `,`, `=` or edge spaces.
pub fn escape_value(value: &str) -> String {
    let mut body = String::new();
    let mut needs_quotes = value.starts_with(' ') || value.ends_with(' ');
    if value.starts_with('@') {
        body.push('@');
    }
    for c in value.chars() {
        match c {
            ';' | ',' | '=' => {
                needs_quotes = true;
                body.push(c);
            }
            '\\' => body.push_str("\\\\"),
            '"' => body.push_str("\\\""),
            '\n' => body.push_str("\\n"),
            '\r' => body.push_str("\\r"),
            '\t' => body.push_str("\\t"),
            c if (c as u32) < 0x20 => body.push_str(&format!("\\x{:04x}", c as u32)),
            c => body.push(c),
        }
    }
    if needs_quotes {
        format!("\"{body}\"")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_qsettings_values() {
        let doc = IniDoc::parse(
            "[General]\r\nfoo=1\r\n\r\n[yakamoz_server]\r\nsrv=https://1.2.3.4/yakamoz/api.php\r\ntoken=\"dpapi1:AQAA+/==\"\r\nuser=ali\r\nevents_last=17\r\nnotify_message=false\r\nodd=@@x\r\nnick=\\x15f\\x131k\r\n",
        );
        assert_eq!(doc.get("yakamoz_server", "srv").as_deref(), Some("https://1.2.3.4/yakamoz/api.php"));
        assert_eq!(doc.get("yakamoz_server", "token").as_deref(), Some("dpapi1:AQAA+/=="));
        assert_eq!(doc.get("yakamoz_server", "user").as_deref(), Some("ali"));
        assert_eq!(doc.get("yakamoz_server", "odd").as_deref(), Some("@x"));
        assert_eq!(doc.get("yakamoz_server", "nick").as_deref(), Some("şık"));
        assert_eq!(doc.get("General", "foo").as_deref(), Some("1"));
        assert_eq!(doc.get("mesaj", "key"), None);
    }

    #[test]
    fn rewrites_without_losing_other_keys() {
        let mut doc = IniDoc::parse("[a]\nx=1\n\n[yakamoz_server]\nuser=old\n");
        doc.set("yakamoz_server", "user", "new");
        doc.set("yakamoz_server", "token", "dpapi1:ab==");
        doc.set("mesaj", "device", "00ff");
        doc.remove("a", "missing");
        let back = IniDoc::parse(&doc.to_text());
        assert_eq!(back.get("a", "x").as_deref(), Some("1"));
        assert_eq!(back.get("yakamoz_server", "user").as_deref(), Some("new"));
        assert_eq!(back.get("yakamoz_server", "token").as_deref(), Some("dpapi1:ab=="));
        assert_eq!(back.get("mesaj", "device").as_deref(), Some("00ff"));
        assert!(doc.to_text().contains("token=\"dpapi1:ab==\""));
    }

    #[test]
    fn escape_roundtrip() {
        for v in ["", "plain", "a=b;c,d", " edge ", "q\"uo\\te", "@at", "line\nbreak", "çğü"] {
            assert_eq!(unescape_value(&escape_value(v)), v, "{v:?}");
        }
    }
}
