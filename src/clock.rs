//! The Clock agent: where each market is in its trading day, for US and ASX.
//!
//! [`phase_at`] is pure (time in, phase out) and knows weekends, holidays and early closes from
//! src/market.rs. The [`Clock`] agent publishes the current phase of both markets on the bus's
//! `watch` channels, emits `PhaseChanged` on every transition, and refreshes the bus's risk
//! state (kill switch and daily halts). [`entries_allowed`] holds the time-of-day entry rules
//! of the plan's US trading day.
//!
//! US phases (ET, regular close 16:00; on a 13:00 early close the last hour moves with it):
//!
//! | Phase         | Time |
//! |---------------|------|
//! | Premarket     | 04:00-09:30 |
//! | OpeningRange  | 09:30-09:35 |
//! | OpenDrive     | 09:35-10:30 |
//! | Morning       | 10:30-11:30 |
//! | Midday        | 11:30-13:30 (lunch) |
//! | Afternoon     | 13:30-15:00 |
//! | PowerHour     | 15:00-15:50 (the hour before the close, less the last 10 minutes) |
//! | Closing       | 15:50-16:00 |
//! | Post          | 16:00-20:00 |
//! | Overnight     | the rest of a trading day |
//! | Closed        | weekends and exchange holidays |
//!
//! ASX (Sydney): pre-open 07:00-10:00, opening range 10:00-10:10 (the staggered opening
//! auction), open drive to 11:00, morning to 12:00, midday 12:00-14:00, afternoon to 15:00,
//! power hour to 15:50, closing 15:50-16:00, post-close (closing auction and order
//! maintenance) 16:00-17:00. Early closes (14:10) move the last hour with them.

use crate::bus::{Agent, Bus, Event, RiskState};
use crate::market::Market;
use anyhow::Result;
use chrono::Timelike;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Where a market is in its trading day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    Premarket,
    OpeningRange,
    OpenDrive,
    Morning,
    Midday,
    Afternoon,
    PowerHour,
    Closing,
    Post,
    Overnight,
    Closed,
}

impl SessionPhase {
    pub fn label(self) -> &'static str {
        match self {
            SessionPhase::Premarket => "pre-market",
            SessionPhase::OpeningRange => "opening range",
            SessionPhase::OpenDrive => "open drive",
            SessionPhase::Morning => "morning",
            SessionPhase::Midday => "midday (lunch)",
            SessionPhase::Afternoon => "afternoon",
            SessionPhase::PowerHour => "power hour",
            SessionPhase::Closing => "closing",
            SessionPhase::Post => "after hours",
            SessionPhase::Overnight => "overnight",
            SessionPhase::Closed => "closed",
        }
    }

    /// Inside the regular session.
    pub fn regular(self) -> bool {
        !matches!(self, SessionPhase::Premarket | SessionPhase::Post | SessionPhase::Overnight | SessionPhase::Closed)
    }

    /// Pre-market or after hours.
    pub fn extended(self) -> bool {
        matches!(self, SessionPhase::Premarket | SessionPhase::Post)
    }

    /// A trading day, from the pre-market to the end of after hours (when the pool and scanners
    /// have something to look at).
    pub fn active(self) -> bool {
        !matches!(self, SessionPhase::Overnight | SessionPhase::Closed)
    }
}

/// Local-minute boundaries of a market's day (see the module table).
struct Times {
    pre: u32,
    open: u32,
    or_len: u32,
    drive_end: u32,
    lunch_start: u32,
    lunch_end: u32,
    post_len: u32,
}

fn times(mk: Market) -> Times {
    match mk {
        Market::Us => Times { pre: 240, open: mk.open_min(), or_len: 5, drive_end: 630, lunch_start: 690, lunch_end: 810, post_len: 240 },
        Market::Asx => Times { pre: 420, open: mk.open_min(), or_len: 10, drive_end: 660, lunch_start: 720, lunch_end: 840, post_len: 60 },
    }
}

/// The phase of `mk` at `t` (unix seconds).
pub fn phase_at(mk: Market, t: i64) -> SessionPhase {
    let d = mk.at(t);
    let day = d.date_naive();
    if !mk.trading_day(day) {
        return SessionPhase::Closed;
    }
    let tm = times(mk);
    let close = mk.close_on(day);
    let closing = close.saturating_sub(10);
    let power = close.saturating_sub(60);
    let m = d.hour() * 60 + d.minute();
    if m < tm.pre {
        SessionPhase::Overnight
    } else if m < tm.open {
        SessionPhase::Premarket
    } else if m < tm.open + tm.or_len {
        SessionPhase::OpeningRange
    } else if m >= close {
        if m < close + tm.post_len { SessionPhase::Post } else { SessionPhase::Overnight }
    } else if m >= closing {
        SessionPhase::Closing
    } else if m >= power {
        SessionPhase::PowerHour
    } else if m < tm.drive_end {
        SessionPhase::OpenDrive
    } else if m < tm.lunch_start {
        SessionPhase::Morning
    } else if m < tm.lunch_end {
        SessionPhase::Midday
    } else {
        SessionPhase::Afternoon
    }
}

/// What kind of entry a strategy makes, for the time-of-day rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyKind {
    /// Breakouts, ORB, gap-and-go, VWAP trend.
    Momentum,
    /// Fades and reversion to VWAP (allowed at lunch).
    MeanReversion,
    /// Last-half-hour momentum: the only kind allowed after 15:30, until 15:50.
    LastHalfHour,
    /// Pre-market and after-hours setups.
    ExtendedHours,
}

/// The plan's time-of-day rules by phase: nothing in the opening range or the last 10 minutes,
/// no momentum at lunch, last-half-hour entries only in the power hour, extended-hours setups
/// only outside the regular session. [`entries_allowed_at`] adds the 15:30 cut inside the
/// power hour.
pub fn entries_allowed(phase: SessionPhase, kind: StrategyKind) -> bool {
    use SessionPhase as P;
    use StrategyKind as K;
    match phase {
        P::OpeningRange | P::Closing | P::Overnight | P::Closed => false,
        P::Premarket | P::Post => kind == K::ExtendedHours,
        P::Midday => kind == K::MeanReversion,
        P::PowerHour => kind != K::ExtendedHours,
        P::OpenDrive | P::Morning | P::Afternoon => matches!(kind, K::Momentum | K::MeanReversion),
    }
}

/// [`entries_allowed`] at a time: in the last 30 minutes before the close (15:30-15:50 on a
/// normal day, 12:30-12:50 on a 13:00 early close) only last-half-hour entries go out, and no
/// entry goes out within ±15 minutes of an FOMC decision or a CPI release
/// ([`crate::calendar`]).
pub fn entries_allowed_at(mk: Market, t: i64, kind: StrategyKind) -> bool {
    if crate::calendar::blackout(t, crate::calendar::BLACKOUT_S).is_some() {
        return false;
    }
    let ph = phase_at(mk, t);
    if !entries_allowed(ph, kind) {
        return false;
    }
    if ph == SessionPhase::PowerHour && kind != StrategyKind::LastHalfHour {
        let d = mk.at(t);
        let m = d.hour() * 60 + d.minute();
        return m + 30 < mk.close_on(d.date_naive());
    }
    true
}

// ───────────────────────────── the agent ─────────────────────────────

/// Publishes both markets' phases and the risk state, checking every few seconds.
pub struct Clock {
    pub every: Duration,
}

impl Default for Clock {
    fn default() -> Self {
        Self { every: Duration::from_secs(5) }
    }
}

impl Clock {
    /// One check at `now`: phase transitions published, risk state refreshed.
    pub fn step(bus: &Bus, now: i64, risk: Option<RiskState>) {
        for mk in Market::ALL {
            let ph = phase_at(mk, now);
            if let Some(from) = bus.set_phase(mk, ph) {
                bus.emit("clock", None, Event::PhaseChanged { market: mk, from, to: ph });
            }
        }
        if let Some(r) = risk {
            bus.set_risk(r);
        }
    }
}

impl Agent for Clock {
    fn name(&self) -> &'static str {
        "clock"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(self.every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let now = chrono::Utc::now().timestamp();
                // The risk files are small; read them off the async threads.
                let risk = tokio::task::spawn_blocking(move || RiskState::read(now)).await.ok();
                Clock::step(&bus, now, risk);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use SessionPhase as P;

    fn at(mk: Market, y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        mk.tz().with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap().timestamp()
    }

    fn us(mo: u32, d: u32, h: u32, mi: u32) -> P {
        phase_at(Market::Us, at(Market::Us, 2026, mo, d, h, mi))
    }

    #[test]
    fn us_regular_day() {
        // Thursday 17 December 2026.
        assert_eq!(us(12, 17, 3, 59), P::Overnight);
        assert_eq!(us(12, 17, 4, 0), P::Premarket);
        assert_eq!(us(12, 17, 9, 29), P::Premarket);
        assert_eq!(us(12, 17, 9, 30), P::OpeningRange);
        assert_eq!(us(12, 17, 9, 34), P::OpeningRange);
        assert_eq!(us(12, 17, 9, 35), P::OpenDrive);
        assert_eq!(us(12, 17, 10, 30), P::Morning);
        assert_eq!(us(12, 17, 11, 29), P::Morning);
        assert_eq!(us(12, 17, 11, 30), P::Midday);
        assert_eq!(us(12, 17, 13, 30), P::Afternoon);
        assert_eq!(us(12, 17, 15, 0), P::PowerHour);
        assert_eq!(us(12, 17, 15, 49), P::PowerHour);
        assert_eq!(us(12, 17, 15, 50), P::Closing);
        assert_eq!(us(12, 17, 16, 0), P::Post);
        assert_eq!(us(12, 17, 20, 0), P::Overnight);
    }

    #[test]
    fn us_early_close_holiday_and_weekend() {
        // Christmas Eve 2026 closes at 13:00 ET.
        assert_eq!(us(12, 24, 11, 30), P::Midday);
        assert_eq!(us(12, 24, 12, 0), P::PowerHour);
        assert_eq!(us(12, 24, 12, 50), P::Closing);
        assert_eq!(us(12, 24, 12, 59), P::Closing);
        assert_eq!(us(12, 24, 13, 0), P::Post);
        // After hours end four hours after the early close.
        assert_eq!(us(12, 24, 16, 59), P::Post);
        assert_eq!(us(12, 24, 17, 0), P::Overnight);
        assert!(us(12, 24, 16, 0).active());
        // Christmas Day and a weekend.
        assert_eq!(us(12, 25, 10, 0), P::Closed);
        assert_eq!(us(12, 19, 10, 0), P::Closed);
        assert_eq!(us(12, 20, 10, 0), P::Closed);
        assert!(!P::Closed.active());
    }

    #[test]
    fn asx_day() {
        let a = |h, mi| phase_at(Market::Asx, at(Market::Asx, 2026, 12, 17, h, mi));
        assert_eq!(a(6, 59), P::Overnight);
        assert_eq!(a(7, 0), P::Premarket);
        assert_eq!(a(10, 0), P::OpeningRange);
        assert_eq!(a(10, 9), P::OpeningRange);
        assert_eq!(a(10, 10), P::OpenDrive);
        assert_eq!(a(11, 0), P::Morning);
        assert_eq!(a(12, 30), P::Midday);
        assert_eq!(a(14, 0), P::Afternoon);
        assert_eq!(a(15, 0), P::PowerHour);
        assert_eq!(a(15, 50), P::Closing);
        assert_eq!(a(16, 0), P::Post);
        assert_eq!(a(17, 0), P::Overnight);
        // ASX early close (14:10) on Christmas Eve, closed for Boxing Day (observed).
        let e = |h, mi| phase_at(Market::Asx, at(Market::Asx, 2026, 12, 24, h, mi));
        assert_eq!(e(14, 0), P::Closing);
        assert_eq!(e(14, 10), P::Post);
        assert_eq!(phase_at(Market::Asx, at(Market::Asx, 2026, 12, 28, 11, 0)), P::Closed);
    }

    #[test]
    fn time_of_day_entry_rules() {
        use StrategyKind as K;
        assert!(!entries_allowed(P::OpeningRange, K::Momentum));
        assert!(entries_allowed(P::OpenDrive, K::Momentum));
        assert!(!entries_allowed(P::Midday, K::Momentum));
        assert!(entries_allowed(P::Midday, K::MeanReversion));
        assert!(!entries_allowed(P::Closing, K::LastHalfHour));
        assert!(!entries_allowed(P::Closing, K::Momentum));
        assert!(!entries_allowed(P::Afternoon, K::LastHalfHour));
        assert!(entries_allowed(P::Post, K::ExtendedHours));
        assert!(!entries_allowed(P::Post, K::Momentum));
        assert!(!entries_allowed(P::Closed, K::ExtendedHours));

        let t = |h, mi| at(Market::Us, 2026, 12, 17, h, mi);
        assert!(entries_allowed_at(Market::Us, t(15, 10), K::Momentum));
        assert!(!entries_allowed_at(Market::Us, t(15, 30), K::Momentum));
        assert!(entries_allowed_at(Market::Us, t(15, 30), K::LastHalfHour));
        assert!(entries_allowed_at(Market::Us, t(15, 49), K::LastHalfHour));
        assert!(!entries_allowed_at(Market::Us, t(15, 50), K::LastHalfHour));
        // Early close: the last half hour is 12:30-12:50.
        let e = |h, mi| at(Market::Us, 2026, 12, 24, h, mi);
        assert!(!entries_allowed_at(Market::Us, e(12, 30), K::Momentum));
        assert!(entries_allowed_at(Market::Us, e(12, 30), K::LastHalfHour));
        // FOMC (9 Dec 2026, 14:00 ET): no entries 13:45-14:15.
        let f = |h, mi| at(Market::Us, 2026, 12, 9, h, mi);
        assert!(entries_allowed_at(Market::Us, f(13, 40), K::Momentum));
        assert!(!entries_allowed_at(Market::Us, f(13, 50), K::Momentum));
        assert!(!entries_allowed_at(Market::Us, f(14, 15), K::MeanReversion));
        assert!(entries_allowed_at(Market::Us, f(14, 20), K::Momentum));
    }

    #[test]
    fn clock_step_publishes_transitions_once() {
        let bus = Bus::unmirrored();
        let mut rx = bus.subscribe();
        let open = at(Market::Us, 2026, 12, 17, 9, 30);
        Clock::step(&bus, open, None);
        Clock::step(&bus, open + 60, None);
        let mut us_changes = vec![];
        while let Ok(e) = rx.try_recv() {
            if let Event::PhaseChanged { market: Market::Us, to, .. } = e.event {
                us_changes.push(to);
            }
        }
        // The bus starts at the phase of the real clock, so 9:30 is one change at most.
        assert!(us_changes.len() <= 1);
        assert_eq!(bus.phase(Market::Us), P::OpeningRange);
        Clock::step(&bus, at(Market::Us, 2026, 12, 17, 9, 35), None);
        let e = rx.try_recv().unwrap();
        assert_eq!(e.event, Event::PhaseChanged { market: Market::Us, from: P::OpeningRange, to: P::OpenDrive });
    }
}
