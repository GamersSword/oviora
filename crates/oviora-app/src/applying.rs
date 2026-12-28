//! "Kare üretimi etkinleştiriliyor…" over the picture (ui/cards.slint WorkPill): a change of the picture's settings
//! is built beside the running stream, the first time for up to half a minute, and only the menu's card said so. Follows
//! the engine's `applying` and the wanted frame generation, and says what became of it.

use std::time::{Duration, Instant};

/// Another setting is worth a word only once it takes this long
const OTHER_AFTER: Duration = Duration::from_millis(600);
/// Applied, but no generated frame yet (a picture standing still): say nothing after this
const FRAMES_WITHIN: Duration = Duration::from_secs(4);
/// The engine's report follows the wanted settings by a quarter of a second: a new want without `applying` is taken
/// as applied only after this
const REPORT_LAG: Duration = Duration::from_millis(600);
const READY_FOR: Duration = Duration::from_millis(2400);
const FAILED_FOR: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Say {
    Nothing,
    /// Frame generation is being turned on
    FgOn,
    /// A setting is being applied: frame generation's own while it is on, or another one
    Changing,
    /// Frame generation came up, with this multiplier
    FgReady(i64),
    /// The change is in place
    Applied,
    /// The engine went back to the settings before: frame generation did not come up, or a change was refused
    FgFailed,
    Refused,
}

#[derive(Default)]
pub struct Watch {
    /// Multiplier and method while nothing was being applied
    settled: Option<(i64, i64)>,
    /// What is wanted now, and since when
    wanted: Option<((i64, i64), Instant)>,
    since: Option<Instant>,
    fg: bool,
    /// It was off before this change
    fresh: bool,
    /// `Changing` was said about another setting: its end is said too
    told: bool,
    frames_since: Option<Instant>,
    done: Option<(Say, Instant)>,
}

impl Watch {
    fn off_before(&self) -> bool {
        self.settled.is_none_or(|(n, _)| n <= 1)
    }
    fn building(&self) -> Say {
        if self.fresh { Say::FgOn } else { Say::Changing }
    }

    /// `want`: the wanted multiplier (above 1: on) and method; `fg_runs`: generated frames are shown
    pub fn step(&mut self, now: Instant, applying: bool, want: (i64, i64), fg_runs: bool) -> Say {
        if self.wanted.is_none_or(|(w, _)| w != want) {
            self.wanted = Some((want, now));
        }
        if applying {
            let since = *self.since.get_or_insert(now);
            self.done = None;
            self.frames_since = None;
            if want.0 > 1 && self.settled != Some(want) {
                self.fresh = self.off_before();
            }
            self.fg = want.0 > 1 && (self.fg || self.settled != Some(want));
            return if self.fg {
                self.building()
            } else if now - since >= OTHER_AFTER {
                self.told = true;
                Say::Changing
            } else {
                Say::Nothing
            };
        }
        if self.since.take().is_some() {
            let told = std::mem::take(&mut self.told);
            if std::mem::take(&mut self.fg) {
                if want.0 > 1 && self.settled != Some(want) {
                    self.frames_since = Some(now);
                } else {
                    self.done = Some((if self.fresh { Say::FgFailed } else { Say::Refused }, now));
                }
            } else if told {
                self.done = Some((Say::Applied, now));
            }
            self.settled = Some(want);
        } else if self.settled.is_none() {
            self.settled = Some(want);
        } else if self.settled != Some(want) && self.wanted.is_some_and(|(_, t)| now - t >= REPORT_LAG) {
            // Built before the engine said a word about it
            if want.0 > 1 {
                self.fresh = self.off_before();
                self.frames_since = Some(now);
            }
            self.settled = Some(want);
        }
        if let Some(t) = self.frames_since {
            if fg_runs {
                self.frames_since = None;
                self.done = Some((if self.fresh { Say::FgReady(want.0) } else { Say::Applied }, now));
            } else if now - t < FRAMES_WITHIN {
                self.done = None;
                return self.building();
            } else {
                self.frames_since = None;
            }
        }
        match self.done {
            Some((say, t)) if now - t < if matches!(say, Say::FgFailed | Say::Refused) { FAILED_FOR } else { READY_FOR } => say,
            _ => {
                self.done = None;
                Say::Nothing
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFF: (i64, i64) = (1, 0);
    const ON: (i64, i64) = (2, 0);

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn turning_it_on_is_told_to_the_end() {
        let (mut w, t) = (Watch::default(), Instant::now());
        assert_eq!(w.step(t, false, OFF, false), Say::Nothing);
        assert_eq!(w.step(at(t, 100), true, ON, false), Say::FgOn);
        assert_eq!(w.step(at(t, 9000), true, ON, false), Say::FgOn);
        // Applied; the first generated frame comes a moment later
        assert_eq!(w.step(at(t, 9100), false, ON, false), Say::FgOn);
        assert_eq!(w.step(at(t, 9300), false, ON, true), Say::FgReady(2));
        assert_eq!(w.step(at(t, 11000), false, ON, true), Say::FgReady(2));
        assert_eq!(w.step(at(t, 12000), false, ON, true), Say::Nothing);
    }

    #[test]
    fn a_refused_method_is_told() {
        let (mut w, t) = (Watch::default(), Instant::now());
        w.step(t, false, OFF, false);
        w.step(at(t, 100), true, ON, false);
        assert_eq!(w.step(at(t, 900), false, OFF, false), Say::FgFailed);
        assert_eq!(w.step(at(t, 5000), false, OFF, false), Say::Nothing);
        // From one method to another that is refused: the old one stays
        let mut w = Watch::default();
        w.step(at(t, 6000), false, ON, true);
        assert_eq!(w.step(at(t, 6100), true, (2, 3), true), Say::Changing);
        assert_eq!(w.step(at(t, 6900), false, ON, true), Say::Refused);
    }

    #[test]
    fn the_report_comes_after_the_want() {
        let (mut w, t) = (Watch::default(), Instant::now());
        w.step(t, false, OFF, false);
        assert_eq!(w.step(at(t, 100), false, ON, false), Say::Nothing);
        assert_eq!(w.step(at(t, 200), false, ON, false), Say::Nothing);
        assert_eq!(w.step(at(t, 300), true, ON, false), Say::FgOn);
        assert_eq!(w.step(at(t, 5000), false, ON, true), Say::FgReady(2));
        // Off and on again, built too fast to be reported
        w.step(at(t, 9000), false, OFF, false);
        assert_eq!(w.step(at(t, 9700), false, OFF, false), Say::Nothing);
        assert_eq!(w.step(at(t, 9800), false, ON, true), Say::Nothing);
        assert_eq!(w.step(at(t, 10500), false, ON, true), Say::FgReady(2));
    }

    #[test]
    fn other_settings_only_when_slow() {
        let (mut w, t) = (Watch::default(), Instant::now());
        w.step(t, false, ON, true);
        assert_eq!(w.step(at(t, 100), true, ON, true), Say::Nothing);
        assert_eq!(w.step(at(t, 800), true, ON, true), Say::Changing);
        assert_eq!(w.step(at(t, 900), false, ON, true), Say::Applied);
        // Turning it off is no "turning on"
        assert_eq!(w.step(at(t, 1000), true, OFF, true), Say::Nothing);
        assert_eq!(w.step(at(t, 1100), false, OFF, false), Say::Nothing);
    }

    #[test]
    fn a_change_while_it_runs_is_no_turning_on() {
        let (mut w, t) = (Watch::default(), Instant::now());
        w.step(t, false, ON, true);
        assert_eq!(w.step(at(t, 100), true, (3, 4), true), Say::Changing);
        assert_eq!(w.step(at(t, 900), false, (3, 4), false), Say::Changing);
        assert_eq!(w.step(at(t, 1000), false, (3, 4), true), Say::Applied);
        // Off, then on: that is turning it on
        w.step(at(t, 4000), true, OFF, true);
        w.step(at(t, 4100), false, OFF, false);
        assert_eq!(w.step(at(t, 8000), true, ON, false), Say::FgOn);
        assert_eq!(w.step(at(t, 8900), false, ON, true), Say::FgReady(2));
    }

    #[test]
    fn a_picture_standing_still_ends_the_wait() {
        let (mut w, t) = (Watch::default(), Instant::now());
        w.step(t, false, OFF, false);
        w.step(at(t, 100), true, ON, false);
        assert_eq!(w.step(at(t, 200), false, ON, false), Say::FgOn);
        assert_eq!(w.step(at(t, 4300), false, ON, false), Say::Nothing);
    }
}
