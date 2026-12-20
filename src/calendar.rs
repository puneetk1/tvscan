//! A static US macro calendar: FOMC rate decisions (14:00 New York) and CPI releases
//! (08:30 New York), for the event blackout in [`crate::clock::entries_allowed_at`]: no new
//! entries within ±15 minutes of a release.
//!
//! Sources (checked 20 Dec 2026):
//! * FOMC: federalreserve.gov/monetarypolicy/fomccalendars.htm, decision on the second day of
//!   each meeting. The Fed calls each 2027 date tentative until the meeting before it confirms
//!   it; there is no December 2027 meeting.
//! * CPI: bls.gov/schedule/2026/home.htm and bls.gov/schedule/news_release/cpi.htm. The January
//!   2026 CPI moved to 13 Feb 2026 after the lapse in government services.
//! Extend both lists when the 2028 schedules are published.
//!
//! An unscheduled event (an emergency cut) is not here; the kill switch covers that.

use crate::market::Market;
use chrono::{NaiveDate, TimeZone};

/// What kind of release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Fomc,
    Cpi,
}

impl EventKind {
    pub fn label(self) -> &'static str {
        match self {
            EventKind::Fomc => "FOMC rate decision",
            EventKind::Cpi => "CPI release",
        }
    }
    /// Release time, New York minutes after midnight.
    fn minute(self) -> u32 {
        match self {
            EventKind::Fomc => 14 * 60,
            EventKind::Cpi => 8 * 60 + 30,
        }
    }
}

/// FOMC decision days (2027 tentative per the Fed, see the module notes).
const FOMC: &[(i32, u32, u32)] = &[
    (2026, 1, 28),
    (2026, 3, 18),
    (2026, 4, 29),
    (2026, 6, 17),
    (2026, 7, 29),
    (2026, 9, 16),
    (2026, 10, 28),
    (2026, 12, 9),
    (2027, 1, 27),
    (2027, 3, 17),
    (2027, 4, 28),
    (2027, 6, 9),
    (2027, 7, 28),
    (2027, 9, 15),
    (2027, 10, 27),
    (2027, 11, 17),
];

/// CPI release days, from the BLS schedules.
const CPI: &[(i32, u32, u32)] = &[
    (2026, 1, 13),
    (2026, 2, 13),
    (2026, 3, 11),
    (2026, 4, 10),
    (2026, 5, 12),
    (2026, 6, 10),
    (2026, 7, 14),
    (2026, 8, 12),
    (2026, 9, 11),
    (2026, 10, 14),
    (2026, 11, 10),
    (2026, 12, 10),
    (2027, 1, 13),
    (2027, 2, 11),
    (2027, 3, 10),
    (2027, 4, 13),
    (2027, 5, 12),
    (2027, 6, 10),
    (2027, 7, 14),
    (2027, 8, 11),
    (2027, 9, 14),
    (2027, 10, 14),
    (2027, 11, 10),
    (2027, 12, 10),
];

/// One scheduled release.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacroEvent {
    pub kind: EventKind,
    pub date: NaiveDate,
    /// Unix seconds of the release.
    pub at: i64,
}

fn event(kind: EventKind, (y, m, d): (i32, u32, u32)) -> Option<MacroEvent> {
    let date = NaiveDate::from_ymd_opt(y, m, d)?;
    let min = kind.minute();
    let local = date.and_hms_opt(min / 60, min % 60, 0)?;
    let at = Market::Us.tz().from_local_datetime(&local).single()?.timestamp();
    Some(MacroEvent { kind, date, at })
}

/// Every release in the calendar, in time order.
pub fn events() -> Vec<MacroEvent> {
    let mut v: Vec<MacroEvent> = FOMC.iter().filter_map(|d| event(EventKind::Fomc, *d)).chain(CPI.iter().filter_map(|d| event(EventKind::Cpi, *d))).collect();
    v.sort_by_key(|e| e.at);
    v
}

/// The release within `window_s` seconds of `t` (either side), if any.
pub fn blackout(t: i64, window_s: i64) -> Option<MacroEvent> {
    events().into_iter().find(|e| (t - e.at).abs() <= window_s)
}

/// The blackout the entry rules use: ±15 minutes.
pub const BLACKOUT_S: i64 = 15 * 60;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;

    fn ny(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Market::Us.tz().with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap().timestamp()
    }

    #[test]
    fn every_date_is_a_weekday_and_valid() {
        assert_eq!(events().len(), FOMC.len() + CPI.len());
        for e in events() {
            assert!(!matches!(e.date.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun), "{e:?}");
        }
    }

    #[test]
    fn blackout_is_fifteen_minutes_either_side() {
        // FOMC 9 Dec 2026, 14:00 ET.
        assert_eq!(blackout(ny(2026, 12, 9, 13, 45), BLACKOUT_S).map(|e| e.kind), Some(EventKind::Fomc));
        assert!(blackout(ny(2026, 12, 9, 14, 15), BLACKOUT_S).is_some());
        assert!(blackout(ny(2026, 12, 9, 13, 44), BLACKOUT_S).is_none());
        assert!(blackout(ny(2026, 12, 9, 14, 16), BLACKOUT_S).is_none());
        // CPI 10 Dec 2026, 08:30 ET.
        assert_eq!(blackout(ny(2026, 12, 10, 8, 40), BLACKOUT_S).map(|e| e.kind), Some(EventKind::Cpi));
        assert!(blackout(ny(2026, 12, 17, 14, 0), BLACKOUT_S).is_none());
    }
}
