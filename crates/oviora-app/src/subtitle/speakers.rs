//! Several people talking at once. A game then shows their lines under each other: the first line moves to another
//! row and the new one takes its place. Read as one text, that is a "new" sentence made of two people's words, and
//! the translation already on screen is lost. Here a line that was already read is recognised in its new rows and
//! kept with its translation; only the rest of the rows is a new line.

use oviora_subtitle::{partial_read, text_similarity};

use super::overlay::NormRect;

/// One read row of the region
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub text: String,
    pub area: NormRect,
}

/// A line that stays on screen beside the newest one
#[derive(Clone, Debug)]
pub struct Unit {
    pub source: String,
    /// Empty until its translation arrives: the game's own line stays visible
    pub translation: String,
    pub rows: Vec<Row>,
    pub since_ms: i64,
    pub seen_ms: i64,
    misses: i32,
}

/// The newest line, as the recogniser accepted it
pub struct Current<'a> {
    pub text: &'a str,
    pub translation: &'a str,
    pub rows: &'a [Row],
    pub since_ms: i64,
}

#[derive(Debug, Default)]
pub struct Taken {
    /// The rows that belong to no line known here
    pub rest: Vec<Row>,
    /// The newest line is among the held ones now
    pub moved: bool,
    /// What is drawn changed
    pub changed: bool,
    /// Held without a translation: ask for this text
    pub ask: Option<String>,
}

#[derive(Default)]
pub struct Speakers {
    pub held: Vec<Unit>,
}

const SAME: f64 = 0.88;
const HELD_MAX: usize = 3;
/// A line alone for this long was complete: what appears below it is someone else's
const COMPLETE_MS: i64 = 1500;

pub fn join(rows: &[Row]) -> String {
    rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join(" ")
}

pub fn union(rows: &[Row]) -> NormRect {
    let mut it = rows.iter().map(|r| r.area).filter(NormRect::is_valid);
    let Some(first) = it.next() else { return NormRect::default() };
    it.fold(first, |a, b| {
        NormRect::normalized_from_points(
            a.left().min(b.left()),
            a.top().min(b.top()),
            a.right().max(b.right()),
            a.bottom().max(b.bottom()),
        )
    })
}

/// Moved up or down by at least half a row (the width changes while a line is being typed out)
pub fn moved(a: NormRect, a_rows: usize, b: NormRect, b_rows: usize) -> bool {
    if !a.is_valid() || !b.is_valid() {
        return false;
    }
    let row = (a.h / a_rows.max(1) as f64).min(b.h / b_rows.max(1) as f64);
    ((a.y + a.h * 0.5) - (b.y + b.h * 0.5)).abs() > row * 0.5
}

/// The neighbouring rows that read like `known`: (first, end). The best match wins, so a short new row beside a long
/// known line is not swallowed by it.
fn find(rows: &[Row], known: &str) -> Option<(usize, usize)> {
    let mut best: Option<(f64, usize, usize)> = None;
    for a in 0..rows.len() {
        for b in a + 1..=rows.len() {
            let like = text_similarity(&join(&rows[a..b]), known);
            if like >= SAME && best.is_none_or(|(s, ..)| like > s) {
                best = Some((like, a, b));
            }
        }
    }
    best.map(|(_, a, b)| (a, b))
}

/// Some of the known line's rows were read, not all of them
fn find_part(rows: &[Row], known: &str) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for a in 0..rows.len() {
        for b in a + 1..=rows.len() {
            if best.is_none_or(|(x, y)| b - a > y - x) && partial_read(&join(&rows[a..b]), known) {
                best = Some((a, b));
            }
        }
    }
    best
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(|c: char| c.is_whitespace() || "\"'”’)]»♪".contains(c))
        .ends_with(['.', '!', '?', '…'])
}

/// "- Hello", "MARCUS: Hello", "[Marcus] Hello"
fn names_speaker(text: &str) -> bool {
    let t = text.trim_start();
    if t.starts_with(['-', '–', '—', '>', '[', '(']) {
        return true;
    }
    t.split_once(':').is_some_and(|(name, said)| {
        !said.trim().is_empty()
            && name.chars().count() <= 24
            && name.chars().next().is_some_and(char::is_uppercase)
            && name.chars().all(|c| c.is_alphanumeric() || " .'-".contains(c))
            && name.split_whitespace().count() <= 3
    })
}

fn starts_lowercase(text: &str) -> bool {
    text.trim_start().chars().next().is_some_and(char::is_lowercase)
}

/// Are the other rows someone else's words, and not the rest of the same sentence?
fn someone_else(rows: &[Row], a: usize, b: usize, before: &[Row], alone_ms: i64) -> bool {
    let line = &rows[a..b];
    let shifted = moved(union(before), before.len(), union(line), line.len());
    let above = a == 0
        || shifted
        || ends_sentence(&rows[a - 1].text)
        || names_speaker(&line[0].text);
    let below = b == rows.len()
        || names_speaker(&rows[b].text)
        || (!starts_lowercase(&rows[b].text) && (ends_sentence(&line[line.len() - 1].text) || alone_ms >= COMPLETE_MS));
    above && below
}

impl Speakers {
    pub fn clear(&mut self) {
        self.held.clear();
    }

    /// Takes the known lines out of a read
    pub fn take(&mut self, rows: Vec<Row>, current: Option<Current<'_>>, now: i64) -> Taken {
        let mut out = Taken { rest: rows, ..Taken::default() };
        let anything = !out.rest.is_empty();
        for u in &mut self.held {
            if let Some((a, b)) = find(&out.rest, &u.source) {
                let found: Vec<Row> = out.rest.drain(a..b).collect();
                if found.len() != u.rows.len() || moved(union(&u.rows), u.rows.len(), union(&found), found.len()) {
                    u.rows = found;
                    out.changed = true;
                }
            } else if let Some((a, b)) = find_part(&out.rest, &u.source) {
                out.rest.drain(a..b);
            } else {
                u.misses += 1;
                continue;
            }
            u.misses = 0;
            u.seen_ms = now;
        }
        let before = self.held.len();
        // Two reads without it: gone. At a cut to an empty picture it stays readable for the shortest time.
        self.held
            .retain(|u| u.misses < 2 || (!anything && now - u.since_ms < super::MIN_DISPLAY_MS));
        out.changed |= self.held.len() != before;

        let Some(cur) = current.filter(|c| !c.text.is_empty()) else { return out };
        if out.rest.len() < 2 {
            return out;
        }
        if let Some((a, b)) = find(&out.rest, cur.text) {
            if b - a < out.rest.len() && someone_else(&out.rest, a, b, cur.rows, now - cur.since_ms) {
                let rows: Vec<Row> = out.rest.drain(a..b).collect();
                self.hold(cur.text, cur.translation, rows, cur.since_ms, now);
                out.moved = true;
                out.changed = true;
            }
            return out;
        }
        // Read as one text before (both appeared at once); now one of them is gone and a new line has come
        let n = cur.rows.len();
        for a in 0..n {
            for b in (a + 1..=n).rev() {
                if b - a == n
                    || (a > 0 && !ends_sentence(&cur.rows[a - 1].text) && !names_speaker(&cur.rows[a].text))
                    || (b < n && !ends_sentence(&cur.rows[b - 1].text) && !names_speaker(&cur.rows[b].text))
                {
                    continue;
                }
                let part = join(&cur.rows[a..b]);
                let Some((x, y)) = find(&out.rest, &part) else { continue };
                if y - x == out.rest.len()
                    || !someone_else(&out.rest, x, y, &cur.rows[a..b], now - cur.since_ms)
                {
                    continue;
                }
                let rows: Vec<Row> = out.rest.drain(x..y).collect();
                let text = oviora_subtitle::clean_ocr_text(&part);
                self.hold(&text, "", rows, cur.since_ms, now);
                out.moved = true;
                out.changed = true;
                out.ask = Some(text);
                return out;
            }
        }
        out
    }

    fn hold(&mut self, source: &str, translation: &str, rows: Vec<Row>, since_ms: i64, now: i64) {
        self.held.push(Unit {
            source: source.to_string(),
            translation: translation.to_string(),
            rows,
            since_ms,
            seen_ms: now,
            misses: 0,
        });
        if self.held.len() > HELD_MAX {
            self.held.remove(0);
        }
    }

    /// No read for this long (the picture stopped): nothing stays behind
    pub fn drop_stale(&mut self, now: i64, after_ms: i64) -> bool {
        let before = self.held.len();
        self.held.retain(|u| now - u.seen_ms <= after_ms);
        self.held.len() != before
    }
}

/// Two whole lines were read as one text and only one of them is left: not a badly read frame, the other is over
pub fn line_left(before: &[Row], now_text: &str) -> bool {
    let n = before.len();
    (1..n).any(|k| {
        (ends_sentence(&before[k - 1].text) || names_speaker(&before[k].text))
            && (text_similarity(&join(&before[..k]), now_text) >= SAME
                || text_similarity(&join(&before[k..]), now_text) >= SAME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW1: f64 = 0.80;
    const ROW2: f64 = 0.85;

    fn row(text: &str, y: f64) -> Row {
        Row { text: text.into(), area: NormRect::new(0.3, y, 0.4, 0.04) }
    }

    fn cur<'a>(text: &'a str, translation: &'a str, rows: &'a [Row]) -> Option<Current<'a>> {
        Some(Current { text, translation, rows, since_ms: 1000 })
    }

    #[test]
    fn moved_line_keeps_its_translation() {
        let mut s = Speakers::default();
        let was = [row("We should leave now", ROW1)];
        let t = s.take(
            vec![row("Wait for me", ROW1), row("We should leave now", ROW2)],
            cur("We should leave now", "Artik gitmeliyiz", &was),
            1300,
        );
        assert!(t.moved && t.changed && t.ask.is_none());
        assert_eq!(t.rest, vec![row("Wait for me", ROW1)]);
        assert_eq!(s.held[0].translation, "Artik gitmeliyiz");
        assert_eq!(s.held[0].rows, vec![row("We should leave now", ROW2)]);

        // The newest line ends first: the held one stays and follows back to the first row
        let t = s.take(vec![row("We should leave now", ROW1)], None, 1600);
        assert!(t.rest.is_empty() && t.changed);
        assert_eq!(s.held[0].rows[0].area.y, ROW1);

        // Then it is gone too
        s.take(vec![row("Something new", ROW1)], None, 1900);
        assert_eq!(s.held.len(), 1);
        let t = s.take(vec![row("Something new", ROW1)], None, 2100);
        assert!(s.held.is_empty() && t.changed);
        assert_eq!(t.rest.len(), 1);
    }

    #[test]
    fn short_answer_beside_a_long_line_is_not_swallowed() {
        let long = "I have been waiting here for you since the early morning hours.";
        let was = [row(long, ROW1)];
        let mut s = Speakers::default();
        let t = s.take(vec![row(long, ROW1), row("Sorry.", ROW2)], cur(long, "x", &was), 1300);
        assert!(t.moved);
        assert_eq!(t.rest, vec![row("Sorry.", ROW2)]);
    }

    #[test]
    fn rest_of_the_same_sentence_stays_joined() {
        let was = [row("If you see anyone out there", ROW1)];
        let rows = vec![row("If you see anyone out there", ROW1), row("tell them to come back", ROW2)];
        let mut s = Speakers::default();
        let t = s.take(rows.clone(), cur("If you see anyone out there", "x", &was), 1200);
        assert!(!t.moved && s.held.is_empty());
        assert_eq!(t.rest, rows);
        // Even after a while: it goes on in lower case
        assert!(!s.take(rows, cur("If you see anyone out there", "x", &was), 9000).moved);
    }

    #[test]
    fn missed_first_row_is_not_another_speaker() {
        let was = [row("tell them to come back", ROW2)];
        let mut s = Speakers::default();
        let t = s.take(
            vec![row("If you see anyone out there", ROW1), row("tell them to come back", ROW2)],
            cur("tell them to come back", "x", &was),
            1200,
        );
        assert!(!t.moved);
    }

    #[test]
    fn both_at_once_then_one_is_replaced() {
        let was = [row("Where are you?", ROW1), row("Behind the old church.", ROW2)];
        let mut s = Speakers::default();
        let t = s.take(
            vec![row("Behind the old church.", ROW1), row("Stay there, we are coming.", ROW2)],
            cur("Where are you? Behind the old church.", "x", &was),
            2000,
        );
        assert!(t.moved);
        assert_eq!(t.ask.as_deref(), Some("Behind the old church."));
        assert_eq!(t.rest, vec![row("Stay there, we are coming.", ROW2)]);
        assert!(line_left(&was, "Behind the old church."));
        assert!(!line_left(&[row("If you see anyone", ROW1), row("tell them", ROW2)], "tell them"));
    }

    #[test]
    fn two_row_line_moves_as_a_whole() {
        let was = [row("I told you not to go down there", 0.75), row("without any light.", ROW1)];
        let whole = "I told you not to go down there without any light.";
        let mut s = Speakers::default();
        let t = s.take(
            vec![row("Too late.", 0.75), row("I told you not to go down there", ROW1), row("without any light.", ROW2)],
            cur(whole, "x", &was),
            1300,
        );
        assert!(t.moved);
        assert_eq!(t.rest, vec![row("Too late.", 0.75)]);
        assert_eq!(s.held[0].rows.len(), 2);
        // One of its rows is not read for a moment: still the same line
        let t = s.take(vec![row("Too late.", 0.75), row("without any light.", ROW2)], None, 1500);
        assert_eq!(t.rest, vec![row("Too late.", 0.75)]);
        assert_eq!(s.held[0].rows.len(), 2);
    }

    #[test]
    fn names_are_recognised() {
        assert!(names_speaker("MARCUS: Get down!"));
        assert!(names_speaker("- Hello"));
        assert!(!names_speaker("There is only one thing to remember here: run"));
        assert!(!names_speaker("it is 10:30"));
    }
}
