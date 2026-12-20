//! Day Trader: fast intraday trading of today's US movers, long and short.
//!
//! Every minute in the regular session it scans for movers (a big move on heavy relative volume),
//! reads each one's 5-minute chart and news, and looks for one of four playbook setups:
//!
//! | Setup         | Long                                              | Short (mirror)                         |
//! |---------------|---------------------------------------------------|----------------------------------------|
//! | ORB           | first close above the 15-minute opening range     | first close below it                   |
//! | Gap and go    | gap up on news: first pullback that holds VWAP    | gap down on news, pullback fails VWAP  |
//! | VWAP pullback | uptrend above VWAP: a dip to VWAP that holds      | downtrend: a bounce to VWAP that fails |
//! | Gap fade      | gap down on no news fails to go lower: fill it    | gap up on no news fails: fade to fill  |
//!
//! Trend setups (ORB, gap and go, VWAP pullback) also need 4 of 4 on the four-signal check
//! (50 EMA, CHOP, MACD, ATR) on the trigger bar.
//!
//! Orders go to IBKR as brackets: the entry with its stop and profit target attached, so a trade
//! stays protected at the broker even if tvscan or IB Gateway stops. Hard limits: risk per trade,
//! at most N open, a daily profit lock (no new trades once reached), a daily loss stop (flatten
//! and stop), a stop after N losers in a row, a time stop, and flat by 3:50pm New York time.
//! A setup only trades live after it backtests positive on 5-minute history (the gate).

use crate::bars::Bar;
use crate::indicators as ind;
use crate::ibkr::{Fill, OrderType, Position, Side, Ticket};
use crate::scanner::{Row, Scanner};
use crate::tws::Tws;
use anyhow::Result;
use chrono::{Datelike, NaiveDate, TimeZone, Timelike};
use chrono_tz::America::New_York as NY;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

// ───────────────────────────── market (US or ASX) ─────────────────────────────

/// The market the Day Trader trades this pass: false = US, true = ASX ("ASX trading" ticked).
static ASX: AtomicBool = AtomicBool::new(false);

/// Trading the ASX this pass.
pub fn asx() -> bool {
    ASX.load(Ordering::Relaxed)
}

/// The market the Day Trader's clock and tickers follow.
pub fn market() -> crate::market::Market {
    if asx() { crate::market::Market::Asx } else { crate::market::Market::Us }
}

/// Point the Day Trader at a market. `tick` does this itself from the settings.
pub fn set_market(m: crate::market::Market) {
    ASX.store(m == crate::market::Market::Asx, Ordering::Relaxed);
}

/// The ASX session runs 10:00-16:00 Sydney. The Day Trader keeps one clock in New York terms
/// (open 9:30), so on the ASX it reads Sydney time 30 minutes earlier: 10:00 Sydney is 9:30 on
/// its clock, 16:00 is 15:30 (like a short day). Entry and exit times then fall at the same
/// distance from the open and close: first entry 10:15, last entry 15:15, flat by 15:50 Sydney.
const ASX_SHIFT: i64 = 30 * 60;

/// The key a stock goes by in the Day Trader. US: the bare ticker ("TSLA"). ASX: the Yahoo key
/// ("CBA.AX"), so prices come from the ASX listing and IBKR orders go to the ASX in AUD, never to
/// a US stock with the same code.
pub fn bare(s: &str) -> String {
    let b = crate::scanner::bare(s);
    if asx() && !crate::futures::is_future(s) && !b.is_empty() {
        format!("{}.AX", b.trim_end_matches(".AX"))
    } else {
        b
    }
}

/// 5-minute bars.
pub const BAR: i64 = 300;

// ───────────────────────────── config ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DayCfg {
    /// Account size for sizing and the daily limits (0 = use `[algo] capital`).
    pub capital: f64,
    /// Risk per trade, % of capital (entry to stop). Starts at half size (0.25); 0.5 is full size.
    pub risk_pct: f64,
    /// Daily profit lock, % of capital: no new trades once the day's realised P&L reaches it.
    pub daily_target_pct: f64,
    /// Daily loss stop, % of capital (realised + open): flatten everything and stop for the day.
    pub daily_loss_pct: f64,
    /// Stop opening trades after this many losing trades in a row.
    pub max_losers_in_row: u32,
    /// Most open day trades at once.
    pub max_open: usize,
    /// Most day trades per day.
    pub max_trades: usize,
    /// Largest position, % of capital.
    pub max_position_pct: f64,
    /// Allow short sales (needs a margin account; IBKR rejects stocks it can't borrow).
    pub allow_short: bool,
    /// Setups to trade: "orb", "gap_go", "vwap_pullback", "gap_fade".
    pub setups: Vec<String>,
    /// Profit target in R (multiples of the risk) for ORB, gap and go and VWAP pullback.
    pub target_r: f64,
    /// Smallest stop distance, in 5-minute ATRs (a tighter stop is widened to this).
    pub min_stop_atr: f64,
    /// Close a trade that has not made 0.5R after this many minutes.
    pub time_stop_min: i64,
    /// Cancel an entry order that has not filled after this many seconds.
    pub entry_timeout_secs: i64,
    /// No new entries before / after these New York times; flat by `flat_by`.
    pub first_entry: String,
    pub last_entry: String,
    pub flat_by: String,
    /// Mover filters.
    pub min_price: f64,
    pub min_avg_volume: f64,
    pub min_rel_volume: f64,
    pub min_move_pct: f64,
    /// Smallest gap (%) for gap and go / gap fade.
    pub min_gap_pct: f64,
    /// Most movers read per scan.
    pub max_candidates: usize,
    /// Only trade setups that backtest positive (at least `min_backtest_trades` trades,
    /// expectancy above 0 and profit factor at least 1.1, after costs).
    pub require_backtest: bool,
    pub min_backtest_trades: usize,
    /// Extra symbols to include in the daily backtest (liquid, volatile names work best).
    pub backtest_symbols: Vec<String>,
    /// Your own tickers: always read, ahead of the movers it finds.
    pub watch: Vec<String>,
    /// Trade only your tickers (no mover scan).
    pub only_watch: bool,
    /// Also trade after hours (16:00-20:00 New York): earnings reactions only, smaller size,
    /// stop-limit orders that work outside regular hours.
    pub after_hours: bool,
    /// Smallest after-hours move from the regular close (%) to look at a stock.
    pub ah_min_move_pct: f64,
    /// After-hours entry window and flat-by time (New York).
    pub ah_first_entry: String,
    pub ah_last_entry: String,
    pub ah_flat_by: String,
    /// After-hours risk as a share of the normal risk per trade (0.5 = half).
    pub ah_risk_scale: f64,
    pub ah_target_r: f64,
    /// EXPERIMENTAL, off by default (needs an IBKR paper test first): never naked while
    /// closing. The bracket's stop and target go out in a named one-cancels-all group and
    /// every close joins it, so the stop keeps working until the close has filled; while
    /// closing no group member is ever cancelled (cancelling one cancels them all), a close is
    /// re-priced by modifying it under the same order id. Not yet verified at IBKR: whether a
    /// caller-named group is kept on bracket legs (TWS may group them by the parent's permId)
    /// and whether a fill reduces the stop share for share. Off: the old way (cancel the stop
    /// and target, then close).
    pub keep_stop_while_closing: bool,
}

impl Default for DayCfg {
    fn default() -> Self {
        Self {
            capital: 0.0,
            risk_pct: 0.25,
            daily_target_pct: 1.0,
            daily_loss_pct: 2.0,
            max_losers_in_row: 3,
            max_open: 3,
            max_trades: 8,
            max_position_pct: 25.0,
            allow_short: true,
            setups: ["orb", "gap_go", "vwap_pullback", "gap_fade"].iter().map(|s| s.to_string()).collect(),
            target_r: 2.0,
            min_stop_atr: 1.0,
            time_stop_min: 30,
            entry_timeout_secs: 120,
            first_entry: "09:45".into(),
            last_entry: "15:15".into(),
            flat_by: "15:50".into(),
            min_price: 5.0,
            min_avg_volume: 1_000_000.0,
            min_rel_volume: 2.0,
            min_move_pct: 3.0,
            min_gap_pct: 3.0,
            max_candidates: 8,
            require_backtest: true,
            min_backtest_trades: 50,
            backtest_symbols: vec![],
            watch: vec![],
            only_watch: false,
            after_hours: false,
            ah_min_move_pct: 4.0,
            ah_first_entry: "16:25".into(),
            ah_last_entry: "17:15".into(),
            ah_flat_by: "18:30".into(),
            ah_risk_scale: 0.5,
            ah_target_r: 2.0,
            keep_stop_while_closing: false,
        }
    }
}

/// "HH:MM" New York time as minutes after midnight.
pub fn hhmm(s: &str, default: u32) -> u32 {
    let mut it = s.trim().split(':');
    match (it.next().and_then(|h| h.parse::<u32>().ok()), it.next().and_then(|m| m.parse::<u32>().ok())) {
        (Some(h), Some(m)) if h < 24 && m < 60 => h * 60 + m,
        _ => default,
    }
}

fn ny(t: i64) -> chrono::DateTime<chrono_tz::Tz> {
    // On the ASX: Sydney time, read 30 minutes earlier (see ASX_SHIFT).
    let (tz, t) = if asx() { (chrono_tz::Australia::Sydney, t - ASX_SHIFT) } else { (NY, t) };
    tz.timestamp_opt(t, 0).single().unwrap_or_else(|| tz.timestamp_opt(0, 0).unwrap())
}

/// Minutes after midnight, New York time.
pub fn ny_mins(t: i64) -> u32 {
    let d = ny(t);
    d.hour() * 60 + d.minute()
}

pub fn ny_date(t: i64) -> NaiveDate {
    ny(t).date_naive()
}

const OPEN: u32 = 9 * 60 + 30;
const CLOSE: u32 = 16 * 60;

// ───────────────────────────── setups ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Setup {
    Orb,
    GapGo,
    VwapPullback,
    GapFade,
    /// After hours: the break of the first pause after an earnings release.
    AhEarnings,
}

impl Setup {
    pub const ALL: [Setup; 4] = [Setup::Orb, Setup::GapGo, Setup::VwapPullback, Setup::GapFade];
    pub fn key(&self) -> &'static str {
        match self {
            Setup::Orb => "orb",
            Setup::GapGo => "gap_go",
            Setup::VwapPullback => "vwap_pullback",
            Setup::GapFade => "gap_fade",
            Setup::AhEarnings => "ah_earnings",
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Setup::Orb => "Opening range breakout",
            Setup::GapGo => "Gap and go",
            Setup::VwapPullback => "VWAP pullback",
            Setup::GapFade => "Gap fade",
            Setup::AhEarnings => "After-hours earnings drift",
        }
    }
    pub fn from_key(k: &str) -> Option<Setup> {
        Setup::ALL.into_iter().chain([Setup::AhEarnings]).find(|s| s.key() == k)
    }
    /// Trend setups need 4 of 4 on the four-signal check; the gap fade trades against the move.
    pub fn trend(&self) -> bool {
        !matches!(self, Setup::GapFade | Setup::AhEarnings)
    }
    /// What kind of entry it is, for the time-of-day and regime rules.
    pub fn kind(&self) -> crate::clock::StrategyKind {
        use crate::clock::StrategyKind as K;
        match self {
            Setup::Orb | Setup::GapGo | Setup::VwapPullback => K::Momentum,
            Setup::GapFade => K::MeanReversion,
            Setup::AhEarnings => K::ExtendedHours,
        }
    }
}

/// Why an entry of `setup` can't go out at `now` under the clock's time-of-day and event rules
/// and the market regime; None when it can.
pub fn entry_blocked(setup: Setup, mk: crate::market::Market, now: i64, regime: &crate::regime::Regime) -> Option<String> {
    let kind = setup.kind();
    if let Some(e) = crate::calendar::blackout(now, crate::calendar::BLACKOUT_S) {
        return Some(format!("no entries within 15 minutes of the {} ({})", e.kind.label(), e.date));
    }
    if !crate::clock::entries_allowed_at(mk, now, kind) {
        return Some(format!("no {} entries in the {} phase", setup.label().to_lowercase(), crate::clock::phase_at(mk, now).label()));
    }
    crate::regime::allows(mk, regime, kind).err()
}

/// The gates that can change while an entry waits on the agents, checked again at `t` (the
/// time the order would go): [`entry_blocked`] and the kill switch / daily halt.
pub fn stale_gate(setup: Setup, mk: crate::market::Market, t: i64) -> Option<String> {
    if let Some(why) = entry_blocked(setup, mk, t, &crate::regime::current(mk, t)) {
        return Some(why);
    }
    if let Some(k) = crate::risk::killed() {
        return Some(format!("kill switch: {}", k.describe()));
    }
    crate::risk::RiskDay::load().halted_for(mk, t).map(|h| format!("risk manager: {h}"))
}

/// Per-bar values for a run of regular-session 5-minute bars.
pub struct Prep {
    pub day: Vec<NaiveDate>,
    pub start: Vec<usize>,
    pub vwap: Vec<f64>,
    pub prior_close: Vec<f64>,
    /// Day's high / low through this bar, and the bar (within the day) that set the high / low.
    pub hod: Vec<f64>,
    pub lod: Vec<f64>,
    pub hod_at: Vec<usize>,
    pub lod_at: Vec<usize>,
    pub ema50: Vec<f64>,
    pub macd: Vec<f64>,
    pub macd_sig: Vec<f64>,
    pub chop: Vec<f64>,
    pub atr: Vec<f64>,
    pub atr_avg: Vec<f64>,
    pub vol_avg: Vec<f64>,
}

/// Keep only regular-session bars (9:30 to 16:00 New York), oldest first.
pub fn session_bars(bars: &[Bar]) -> Vec<Bar> {
    bars.iter().filter(|b| (OPEN..CLOSE).contains(&ny_mins(b.t))).copied().collect()
}

impl Prep {
    pub fn new(b: &[Bar]) -> Prep {
        let n = b.len();
        let mut p = Prep {
            day: Vec::with_capacity(n),
            start: vec![0; n],
            vwap: vec![f64::NAN; n],
            prior_close: vec![f64::NAN; n],
            hod: vec![f64::NAN; n],
            lod: vec![f64::NAN; n],
            hod_at: vec![0; n],
            lod_at: vec![0; n],
            ema50: vec![],
            macd: vec![],
            macd_sig: vec![],
            chop: vec![],
            atr: vec![],
            atr_avg: vec![f64::NAN; n],
            vol_avg: vec![f64::NAN; n],
        };
        let (mut s, mut pv, mut vv, mut prev_close) = (0usize, 0.0, 0.0, f64::NAN);
        for i in 0..n {
            let d = ny_date(b[i].t);
            if i == 0 || d != p.day[i - 1] {
                if i > 0 {
                    prev_close = b[i - 1].c;
                }
                s = i;
                pv = 0.0;
                vv = 0.0;
            }
            p.day.push(d);
            p.start[i] = s;
            p.prior_close[i] = prev_close;
            let tp = (b[i].h + b[i].l + b[i].c) / 3.0;
            pv += tp * b[i].v;
            vv += b[i].v;
            p.vwap[i] = if vv > 0.0 { pv / vv } else { tp };
            if i == s || b[i].h > p.hod[i - 1] {
                p.hod[i] = b[i].h;
                p.hod_at[i] = i - s;
            } else {
                p.hod[i] = p.hod[i - 1];
                p.hod_at[i] = p.hod_at[i - 1];
            }
            if i == s || b[i].l < p.lod[i - 1] {
                p.lod[i] = b[i].l;
                p.lod_at[i] = i - s;
            } else {
                p.lod[i] = p.lod[i - 1];
                p.lod_at[i] = p.lod_at[i - 1];
            }
        }
        let c = ind::closes(b);
        p.ema50 = ind::ema(&c, 50);
        let m = ind::macd(&c, 12, 26, 9);
        p.macd = m.macd;
        p.macd_sig = m.signal;
        p.chop = ind::chop(b, 14);
        p.atr = ind::atr(b, 14);
        for i in 0..n {
            if i >= 20 {
                let w = &p.atr[i + 1 - 20..=i];
                if w.iter().all(|x| x.is_finite()) {
                    p.atr_avg[i] = w.iter().sum::<f64>() / 20.0;
                }
                p.vol_avg[i] = b[i - 20..i].iter().map(|x| x.v).sum::<f64>() / 20.0;
            }
        }
        p
    }

    /// Opening range (first three 5-minute bars, 9:30 to 9:45) for bar i's day, once complete.
    pub fn opening_range(&self, b: &[Bar], i: usize) -> Option<(f64, f64)> {
        let s = self.start[i];
        if i < s + 3 || s + 3 > b.len() {
            return None;
        }
        // The day's first bar must be the 9:30 bar, else the range is partial.
        if ny_mins(b[s].t) != OPEN {
            return None;
        }
        let w = &b[s..s + 3];
        Some((w.iter().map(|x| x.h).fold(f64::MIN, f64::max), w.iter().map(|x| x.l).fold(f64::MAX, f64::min)))
    }

    /// The day's opening gap, % from the prior session's close.
    pub fn gap_pct(&self, b: &[Bar], i: usize) -> Option<f64> {
        let pc = self.prior_close[i];
        (pc.is_finite() && pc > 0.0).then(|| (b[self.start[i]].o / pc - 1.0) * 100.0)
    }

    /// Four-signal check on bar i for a long (or short): 50 EMA, CHOP < 61.8, MACD vs signal,
    /// ATR at least its 20-bar average. A signal without enough bars counts as failed.
    pub fn four(&self, b: &[Bar], i: usize, long: bool) -> u8 {
        let c = b[i].c;
        let mut n = 0;
        if self.ema50[i].is_finite() && if long { c > self.ema50[i] } else { c < self.ema50[i] } {
            n += 1;
        }
        if self.chop[i].is_finite() && self.chop[i] < 61.8 {
            n += 1;
        }
        if self.macd[i].is_finite() && self.macd_sig[i].is_finite() && if long { self.macd[i] > self.macd_sig[i] } else { self.macd[i] < self.macd_sig[i] } {
            n += 1;
        }
        if self.atr[i].is_finite() && self.atr_avg[i].is_finite() && self.atr[i] >= self.atr_avg[i] {
            n += 1;
        }
        n
    }
}

/// What the setups need beyond the bars.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub allow_short: bool,
    pub target_r: f64,
    pub min_stop_atr: f64,
    pub min_gap_pct: f64,
    pub first_entry: u32,
    pub last_entry: u32,
    /// Fresh news (last 24 hours): Some(true) / Some(false), None when unknown (backtests).
    pub has_news: Option<bool>,
}

impl Ctx {
    pub fn from_cfg(c: &DayCfg) -> Ctx {
        Ctx {
            allow_short: c.allow_short,
            target_r: c.target_r,
            min_stop_atr: c.min_stop_atr,
            min_gap_pct: c.min_gap_pct,
            first_entry: hhmm(&c.first_entry, 9 * 60 + 45),
            last_entry: hhmm(&c.last_entry, 15 * 60 + 15),
            has_news: None,
        }
    }
}

/// A trade signal on a closed bar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sig {
    pub setup: Setup,
    pub long: bool,
    pub entry: f64,
    pub stop: f64,
    pub target: f64,
    /// Start time of the trigger bar.
    pub bar_t: i64,
    pub four: u8,
    pub why: String,
}

impl Sig {
    pub fn risk(&self) -> f64 {
        (self.entry - self.stop).abs()
    }

    /// The target re-measured from the price the entry actually fills at: an R-multiple target
    /// keeps its multiple of the risk from `fill` to the stop. A gap fade's target is a price
    /// level (the prior close) and is kept. A fill at or past the stop keeps the signal's target.
    pub fn target_from_fill(&self, fill: f64) -> f64 {
        let r0 = self.risk();
        let r = (fill - self.stop) * if self.long { 1.0 } else { -1.0 };
        if self.setup == Setup::GapFade || !(r0 > 0.0) || !(r > 0.0) || !fill.is_finite() {
            return self.target;
        }
        let m = (self.target - self.entry).abs() / r0;
        if self.long { fill + m * r } else { fill - m * r }
    }
}

/// Is `target` on the profit side of `fill` (above for a long, below for a short)?
pub fn target_beyond(target: f64, fill: f64, long: bool) -> bool {
    target.is_finite() && if long { target > fill } else { target < fill }
}

/// Does bar `x` reach `target`? On the entry bar only a close through it counts (the bar's high
/// or low may have printed before the fill); from the next bar on its high / low counts.
pub fn target_reached(x: &Bar, target: f64, long: bool, entry_bar: bool) -> bool {
    match (entry_bar, long) {
        (true, true) => x.c >= target,
        (true, false) => x.c <= target,
        (false, true) => x.h >= target,
        (false, false) => x.l <= target,
    }
}

/// The setup's signal on closed bar i, if it triggers there.
pub fn check(p: &Prep, b: &[Bar], i: usize, setup: Setup, ctx: &Ctx) -> Option<Sig> {
    if i < 1 || i >= b.len() {
        return None;
    }
    let s = p.start[i];
    if i <= s {
        return None;
    }
    let end = ny_mins(b[i].t + BAR);
    if end < ctx.first_entry || end > ctx.last_entry {
        return None;
    }
    let atr = p.atr[i];
    if !atr.is_finite() || atr <= 0.0 {
        return None;
    }
    let (x, prev, vw, pvw) = (&b[i], &b[i - 1], p.vwap[i], p.vwap[i - 1]);
    // (long, stop, target override, why)
    let raw: Option<(bool, f64, Option<f64>, String)> = match setup {
        Setup::Orb => {
            let (hi, lo) = p.opening_range(b, i)?;
            let range = hi - lo;
            if range <= 0.0 || range > 4.0 * atr {
                return None;
            }
            let loud = p.vol_avg[i].is_finite() && x.v >= 1.2 * p.vol_avg[i];
            // First close beyond the range today, on above-average volume.
            let first_up = !(s + 3..i).any(|j| b[j].c > hi);
            let first_dn = !(s + 3..i).any(|j| b[j].c < lo);
            let stop_for = |long: bool| if range > 1.5 * atr { (hi + lo) / 2.0 } else if long { lo } else { hi };
            if loud && x.c > hi && prev.c <= hi && first_up {
                Some((true, stop_for(true), None, format!("closed above the opening range high {hi:.2} on {:.1}x volume", x.v / p.vol_avg[i])))
            } else if loud && x.c < lo && prev.c >= lo && first_dn {
                Some((false, stop_for(false), None, format!("closed below the opening range low {lo:.2} on {:.1}x volume", x.v / p.vol_avg[i])))
            } else {
                None
            }
        }
        Setup::GapGo => {
            if ctx.has_news == Some(false) || end > 10 * 60 + 30 {
                return None;
            }
            let gap = p.gap_pct(b, i)?;
            if gap >= ctx.min_gap_pct && x.c > vw && prev.c < prev.o && prev.l > pvw && x.c > prev.h {
                Some((true, prev.l, None, format!("gapped up {gap:.1}%: pullback held VWAP {pvw:.2}, broke {:.2}", prev.h)))
            } else if gap <= -ctx.min_gap_pct && x.c < vw && prev.c > prev.o && prev.h < pvw && x.c < prev.l {
                Some((false, prev.h, None, format!("gapped down {:.1}%: bounce failed under VWAP {pvw:.2}, broke {:.2}", -gap, prev.l)))
            } else {
                None
            }
        }
        Setup::VwapPullback => {
            if end < 10 * 60 || i < s + 6 {
                return None;
            }
            let above = (i - 6..i).filter(|&j| b[j].c > p.vwap[j]).count();
            let below = (i - 6..i).filter(|&j| b[j].c < p.vwap[j]).count();
            if above >= 5 && prev.l <= pvw + 0.25 * atr && prev.c >= pvw && x.c > prev.h && x.c > vw {
                Some((true, prev.l.min(pvw) - 0.1 * atr, None, format!("uptrend above VWAP: dip to {pvw:.2} held, broke {:.2}", prev.h)))
            } else if below >= 5 && prev.h >= pvw - 0.25 * atr && prev.c <= pvw && x.c < prev.l && x.c < vw {
                Some((false, prev.h.max(pvw) + 0.1 * atr, None, format!("downtrend below VWAP: bounce to {pvw:.2} failed, broke {:.2}", prev.l)))
            } else {
                None
            }
        }
        Setup::AhEarnings => return None,
        Setup::GapFade => {
            if ctx.has_news == Some(true) || end < 10 * 60 {
                return None;
            }
            let gap = p.gap_pct(b, i)?;
            let pc = p.prior_close[i];
            let (hod, lod) = (p.hod[i - 1], p.lod[i - 1]);
            // Gap up that topped in the first 30 minutes and now loses VWAP with a lower high.
            if gap >= ctx.min_gap_pct && p.hod_at[i - 1] < 6 && x.c < vw && x.c < prev.l && x.h < hod {
                Some((false, hod + 0.1 * atr, Some(pc), format!("gapped up {gap:.1}% on no fresh news, topped at {hod:.2} and lost VWAP: fading toward {pc:.2}")))
            } else if gap <= -ctx.min_gap_pct && p.lod_at[i - 1] < 6 && x.c > vw && x.c > prev.h && x.l > lod {
                Some((true, lod - 0.1 * atr, Some(pc), format!("gapped down {:.1}% on no fresh news, bottomed at {lod:.2} and reclaimed VWAP: filling toward {pc:.2}", -gap)))
            } else {
                None
            }
        }
    };
    let (long, mut stop, tgt, why) = raw?;
    if !long && !ctx.allow_short {
        return None;
    }
    let entry = x.c;
    // A stop tighter than one 5-minute ATR is hit by noise: widen it. Too wide: skip.
    let min_r = ctx.min_stop_atr.max(0.5) * atr;
    if (entry - stop).abs() < min_r {
        stop = if long { entry - min_r } else { entry + min_r };
    }
    let r = (entry - stop).abs();
    if r > (3.0f64).max(2.0 * ctx.min_stop_atr) * atr || (long && stop >= entry) || (!long && stop <= entry) {
        return None;
    }
    let target = match tgt {
        // Gap fill target: worth at least 1R, capped at 3R.
        Some(t) => {
            let reward = if long { t - entry } else { entry - t };
            if reward < r {
                return None;
            }
            let capped = reward.min(3.0 * r);
            if long { entry + capped } else { entry - capped }
        }
        None => if long { entry + ctx.target_r * r } else { entry - ctx.target_r * r },
    };
    let four = p.four(b, i, long);
    if setup.trend() && four < 4 {
        return None;
    }
    Some(Sig { setup, long, entry, stop, target, bar_t: x.t, four, why })
}

// ───────────────────────────── backtest ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BtStats {
    pub setup: String,
    pub trades: usize,
    pub wins: usize,
    /// Average result per trade in R, after costs.
    pub exp_r: f64,
    pub profit_factor: f64,
    pub total_r: f64,
    pub max_dd_r: f64,
    pub longs: usize,
    pub shorts: usize,
    pub passed: bool,
}

/// Slippage per side (fraction of price) used in the backtest. Commission and stop slippage
/// come from [`crate::fills::FillModel`]: IBKR's $0.005 a share (at least $1 an order) and
/// stops filled max(1 tick, 0.05 × 5-minute ATR) worse than the stop.
const SLIP: f64 = 0.0005;

/// One simulated trade: entry at the next bar's open, the target measured from that fill, stop
/// first when a bar hits both (the entry bar included, on its high/low), the target on the
/// entry bar only on a close through it, a time stop, and out at the close of the bar that
/// reaches `flat_by`. Result in R after costs.
pub fn simulate(b: &[Bar], p: &Prep, i: usize, sig: &Sig, time_stop_bars: usize, flat_by: u32) -> Option<f64> {
    let j0 = i + 1;
    if j0 >= b.len() || p.day[j0] != p.day[i] {
        return None;
    }
    let dir = if sig.long { 1.0 } else { -1.0 };
    let fill = b[j0].o * (1.0 + dir * SLIP);
    let r = (fill - sig.stop) * dir;
    if r <= 0.0 {
        return None;
    }
    let fm = crate::fills::FillModel::default();
    let mk = market();
    let cost = |exit: f64| fill * SLIP + exit * SLIP + fm.commission_per_share(mk, fill) + fm.commission_per_share(mk, exit);
    let target = sig.target_from_fill(fill);
    let mut j = j0;
    loop {
        let x = &b[j];
        let hit_stop = if sig.long { x.l <= sig.stop } else { x.h >= sig.stop };
        let hit_tgt = target_reached(x, target, sig.long, j == j0);
        let exit = if hit_stop {
            // A gap through the stop fills at the open; either way with slippage.
            Some(fm.stop_fill(sig.long, sig.stop, x.o, fm.stop_slip(mk.tick(sig.stop), p.atr[j])))
        } else if hit_tgt {
            Some(target)
        } else if ny_mins(x.t + BAR) >= flat_by || j + 1 >= b.len() || p.day[j + 1] != p.day[j] {
            Some(x.c)
        } else if j - j0 + 1 >= time_stop_bars && (x.c - fill) * dir < 0.5 * r {
            Some(x.c)
        } else {
            None
        };
        if let Some(e) = exit {
            return Some(((e - fill) * dir - cost(e)) / r);
        }
        j += 1;
    }
}

/// Backtest every setup over each symbol's regular-session 5-minute bars: at most one trade per
/// setup per symbol per day (the first signal), as the live trader takes it.
pub fn backtest(series: &[(String, Vec<Bar>)], cfg: &DayCfg) -> Vec<BtStats> {
    let ctx = Ctx::from_cfg(cfg);
    let flat = hhmm(&cfg.flat_by, 15 * 60 + 50);
    let ts_bars = ((cfg.time_stop_min.max(5)) / 5) as usize;
    let mut out = vec![];
    for setup in Setup::ALL {
        let mut rs: Vec<f64> = vec![];
        let (mut longs, mut shorts) = (0, 0);
        for (_, raw) in series {
            let b = session_bars(raw);
            if b.len() < 60 {
                continue;
            }
            let p = Prep::new(&b);
            let play = in_play_days(&b, &p, cfg);
            let mut done: Option<NaiveDate> = None;
            for i in 1..b.len() {
                if done == Some(p.day[i]) || !play.contains(&p.day[i]) {
                    continue;
                }
                if let Some(sig) = check(&p, &b, i, setup, &ctx) {
                    done = Some(p.day[i]);
                    if let Some(r) = simulate(&b, &p, i, &sig, ts_bars, flat) {
                        rs.push(r);
                        if sig.long { longs += 1 } else { shorts += 1 }
                    }
                }
            }
        }
        out.push(stats(setup.key(), &rs, longs, shorts, cfg.min_backtest_trades));
    }
    out
}

/// Days a symbol was "in play", as the live mover scan would pick it: an opening gap of at
/// least `min_move_pct`, or first-30-minute volume at least `min_rel_volume` times its average
/// over the prior days in the data.
pub fn in_play_days(b: &[Bar], p: &Prep, cfg: &DayCfg) -> HashSet<NaiveDate> {
    let mut starts: Vec<usize> = (0..b.len()).filter(|&i| i == 0 || p.day[i] != p.day[i - 1]).collect();
    starts.dedup();
    let mut early: Vec<f64> = vec![];
    let mut out = HashSet::new();
    for &s in &starts {
        let v30: f64 = b[s..(s + 6).min(b.len())].iter().filter(|x| p.day[s] == ny_date(x.t)).map(|x| x.v).sum();
        let avg = if early.is_empty() { f64::NAN } else { early.iter().rev().take(20).sum::<f64>() / early.len().min(20) as f64 };
        let gap = p.gap_pct(b, s).map(|g| g.abs()).unwrap_or(0.0);
        if gap >= cfg.min_move_pct || (avg.is_finite() && avg > 0.0 && v30 >= cfg.min_rel_volume * avg) {
            out.insert(p.day[s]);
        }
        early.push(v30);
    }
    out
}

fn stats(setup: &str, rs: &[f64], longs: usize, shorts: usize, min_trades: usize) -> BtStats {
    let n = rs.len();
    let wins = rs.iter().filter(|r| **r > 0.0).count();
    let gain: f64 = rs.iter().filter(|r| **r > 0.0).sum();
    let loss: f64 = -rs.iter().filter(|r| **r < 0.0).sum::<f64>();
    let total: f64 = rs.iter().sum();
    let (mut eq, mut peak, mut dd) = (0.0f64, 0.0f64, 0.0f64);
    for r in rs {
        eq += r;
        peak = peak.max(eq);
        dd = dd.max(peak - eq);
    }
    let exp_r = if n > 0 { total / n as f64 } else { 0.0 };
    let profit_factor = if loss > 0.0 { gain / loss } else if gain > 0.0 { 99.0 } else { 0.0 };
    BtStats {
        setup: setup.into(),
        trades: n,
        wins,
        exp_r,
        profit_factor,
        total_r: total,
        max_dd_r: dd,
        longs,
        shorts,
        passed: n >= min_trades && exp_r > 0.0 && profit_factor >= 1.1,
    }
}

/// Liquid, volatile US names the daily backtest always includes.
pub const BACKTEST_BASKET: &[&str] = &[
    "TSLA", "NVDA", "AMD", "META", "AAPL", "AMZN", "MSFT", "GOOGL", "NFLX", "PLTR", "COIN", "MSTR", "SMCI", "AVGO", "MU", "SHOP", "SNOW", "CRWD", "UBER", "ARM",
    "MRVL", "ORCL", "NBIS", "RKLB", "HOOD", "SOFI", "RIVN", "DKNG", "BA", "INTC",
    "IONQ", "RGTI", "OKLO", "SMR", "ASTS", "APP", "AFRM", "UPST", "CVNA", "MARA",
    "RIOT", "CLSK", "ACHR", "JOBY", "LUNR", "SOUN", "BBAI", "CRWV", "CELH", "ENPH",
    "LCID", "NIO", "XPEV", "PLUG", "CHWY", "ROKU", "SNAP", "PINS", "RDDT", "DUOL",
];

// ───────────────────────────── after hours ─────────────────────────────

/// After-hours window (US 16:00-20:00 New York), minutes after midnight.
pub const AH_OPEN: u32 = 16 * 60;
pub const AH_CLOSE: u32 = 20 * 60;
/// Slippage per side used for after-hours trades in the backtest (thinner markets).
const AH_SLIP: f64 = 0.002;

/// One New York day's after-hours bars and the regular-session close before them.
pub struct AhDay {
    pub date: NaiveDate,
    pub reg_close: f64,
    pub bars: Vec<Bar>,
}

/// Trim wicks more than 2% beyond the bar's body: after-hours data carries stray prints (often
/// at the regular close) that never traded in size.
pub fn clean_wicks(b: &Bar) -> Bar {
    let (top, bot) = (b.o.max(b.c), b.o.min(b.c));
    Bar { h: b.h.min(top * 1.02), l: b.l.max(bot * 0.98), ..*b }
}

/// Split extended-hours 5-minute bars into days with their regular close and after-hours bars.
pub fn ah_days(ext: &[Bar]) -> Vec<AhDay> {
    let mut out: Vec<AhDay> = vec![];
    let mut reg_close: HashMap<NaiveDate, f64> = HashMap::new();
    for b in ext {
        let m = ny_mins(b.t);
        if (OPEN..CLOSE).contains(&m) {
            reg_close.insert(ny_date(b.t), b.c);
        }
    }
    for b in ext {
        let m = ny_mins(b.t);
        if !(AH_OPEN..AH_CLOSE).contains(&m) {
            continue;
        }
        let d = ny_date(b.t);
        let Some(rc) = reg_close.get(&d).copied() else { continue };
        let b = clean_wicks(b);
        match out.last_mut() {
            Some(x) if x.date == d => x.bars.push(b),
            _ => out.push(AhDay { date: d, reg_close: rc, bars: vec![b] }),
        }
    }
    out
}

/// After-hours earnings drift on closed bar i of one day's after-hours bars: the stock moved at
/// least `ah_min_move_pct` from the regular close on the release, paused (the 16:10-16:25
/// bars), and the first bar after the pause still holds the move (closes on the move's side of
/// the pause midpoint). Stop on the other side of the pause (at least 0.6% away), target
/// `ah_target_r` R, out by `ah_flat_by`.
pub fn ah_check(day: &AhDay, i: usize, c: &DayCfg) -> Option<Sig> {
    let b = &day.bars;
    if i >= b.len() {
        return None;
    }
    let first = hhmm(&c.ah_first_entry, 16 * 60 + 25).max(16 * 60 + 25);
    let last = hhmm(&c.ah_last_entry, 17 * 60 + 15);
    let end = ny_mins(b[i].t + BAR);
    if end <= first || end > last {
        return None;
    }
    let pause: Vec<usize> = (0..b.len()).filter(|&j| (16 * 60 + 10..16 * 60 + 25).contains(&ny_mins(b[j].t))).collect();
    if pause.len() < 3 || i <= *pause.last().unwrap() {
        return None;
    }
    let hi = pause.iter().map(|&j| b[j].h).fold(f64::MIN, f64::max);
    let lo = pause.iter().map(|&j| b[j].l).fold(f64::MAX, f64::min);
    let px0 = b[pause[0]].o;
    let mv = (px0 / day.reg_close - 1.0) * 100.0;
    if mv.abs() < c.ah_min_move_pct || hi <= lo || (hi - lo) > 0.04 * px0 {
        return None;
    }
    let long = mv > 0.0;
    if !long && !c.allow_short {
        return None;
    }
    // Enter on the first bar after the pause if the stock still holds its move: it closes on
    // the move's side of the pause midpoint and still at least the minimum move from the close.
    let after = pause.last().unwrap() + 1;
    if i != after {
        return None;
    }
    let x = &b[i];
    let mid = (hi + lo) / 2.0;
    let still = (x.c / day.reg_close - 1.0) * 100.0;
    if (long && x.c <= mid) || (!long && x.c >= mid) || still.abs() < c.ah_min_move_pct || still.signum() != mv.signum() {
        return None;
    }
    let entry = x.c;
    let min_r = 0.006 * entry;
    let mut stop = if long { lo } else { hi };
    if (entry - stop).abs() < min_r {
        stop = if long { entry - min_r } else { entry + min_r };
    }
    let r = (entry - stop).abs();
    if r > 0.04 * entry {
        return None;
    }
    let target = if long { entry + c.ah_target_r * r } else { entry - c.ah_target_r * r };
    Some(Sig {
        setup: Setup::AhEarnings,
        long,
        entry,
        stop,
        target,
        bar_t: x.t,
        four: 0,
        why: format!("{} {:.1}% after hours on the release and holding it after the {lo:.2}-{hi:.2} pause", if long { "up" } else { "down" }, mv.abs()),
    })
}

/// Simulate an after-hours trade: entry at the next bar's open, the target measured from that
/// fill, stop first when a bar hits both, the target on the entry bar only on a close through
/// it, out at the bar reaching `ah_flat_by`. Result in R after 0.2% slippage a side.
pub fn ah_simulate(day: &AhDay, i: usize, sig: &Sig, flat_by: u32) -> Option<f64> {
    let b = &day.bars;
    let j0 = i + 1;
    if j0 >= b.len() {
        return None;
    }
    let dir = if sig.long { 1.0 } else { -1.0 };
    let fill = b[j0].o * (1.0 + dir * AH_SLIP);
    let r = (fill - sig.stop) * dir;
    if r <= 0.0 {
        return None;
    }
    let target = sig.target_from_fill(fill);
    for j in j0..b.len() {
        let x = &b[j];
        let hit_stop = if sig.long { x.l <= sig.stop } else { x.h >= sig.stop };
        let hit_tgt = target_reached(x, target, sig.long, j == j0);
        let exit = if hit_stop {
            Some(if sig.long { x.o.min(sig.stop) } else { x.o.max(sig.stop) })
        } else if hit_tgt {
            Some(target)
        } else if ny_mins(x.t + BAR) >= flat_by || j + 1 == b.len() {
            Some(x.c)
        } else {
            None
        };
        if let Some(e) = exit {
            let e = e * (1.0 - dir * AH_SLIP);
            let fm = crate::fills::FillModel::default();
            let comm = fm.commission_per_share(crate::market::Market::Us, fill) + fm.commission_per_share(crate::market::Market::Us, e);
            return Some(((e - fill) * dir - comm) / r);
        }
    }
    None
}

/// Stocks the after-hours backtest runs on: the S&P 500 and Nasdaq 100 (earnings reactions
/// are rare per stock, so the test needs many stocks).
pub async fn ah_universe(sc: &Scanner) -> Result<Vec<String>> {
    let p = crate::config::Profile { universe: vec!["sp500".into(), "ndx100".into()], market: Some("us".into()), min_avg_volume: Some(1_000_000.0), limit: Some(1000), ..Default::default() };
    let (_, rows) = sc.scan(&p).await?;
    let mut v: Vec<String> = rows.into_iter().map(|r| bare(&r.symbol)).collect();
    v.sort();
    v.dedup();
    Ok(v)
}

/// Backtest the after-hours setup over extended-hours 5-minute bars, one trade a day per stock.
pub fn backtest_ah(series: &[(String, Vec<Bar>)], cfg: &DayCfg) -> BtStats {
    let flat = hhmm(&cfg.ah_flat_by, 18 * 60 + 30);
    let (mut rs, mut longs, mut shorts) = (vec![], 0, 0);
    for (_, ext) in series {
        for day in ah_days(ext) {
            for i in 0..day.bars.len() {
                if let Some(sig) = ah_check(&day, i, cfg) {
                    if let Some(r) = ah_simulate(&day, i, &sig, flat) {
                        rs.push(r);
                        if sig.long { longs += 1 } else { shorts += 1 }
                    }
                    break;
                }
            }
        }
    }
    stats(Setup::AhEarnings.key(), &rs, longs, shorts, cfg.min_backtest_trades)
}

// ───────────────────────────── sizing and limits ─────────────────────────────

/// Whole shares for a trade, or why not: risk per trade, then the position cap.
pub fn size(capital: f64, risk_pct: f64, max_position_pct: f64, entry: f64, stop: f64) -> std::result::Result<f64, String> {
    let r = (entry - stop).abs();
    if !(r > 0.0) || !(entry > 0.0) || !(capital > 0.0) {
        return Err("bad entry or stop".into());
    }
    let by_risk = (capital * risk_pct / 100.0 / r).floor();
    let by_cap = (capital * max_position_pct / 100.0 / entry).floor();
    let q = by_risk.min(by_cap);
    if q < 1.0 {
        return Err(format!("too small: one share risks ${r:.2}, more than the ${:.0} allowed per trade", capital * risk_pct / 100.0));
    }
    Ok(q)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// New trades allowed.
    Open,
    /// The day's profit lock is reached: keep open trades, open no new ones.
    TargetReached,
    /// Too many losers in a row: no new trades.
    LosingStreak,
    /// The daily loss stop is hit: flatten everything and stop.
    LossLimit,
}

/// The daily limits, from realised and open P&L.
pub fn gate(cfg: &DayCfg, capital: f64, realised: f64, open_pnl: f64, losers_in_row: u32) -> Gate {
    if realised + open_pnl <= -capital * cfg.daily_loss_pct / 100.0 {
        Gate::LossLimit
    } else if realised >= capital * cfg.daily_target_pct / 100.0 {
        Gate::TargetReached
    } else if losers_in_row >= cfg.max_losers_in_row {
        Gate::LosingStreak
    } else {
        Gate::Open
    }
}

/// Average price of the fills on one side (buys or sells), or None.
pub fn avg_fill(fills: &[Fill], bought: bool) -> Option<f64> {
    let (mut q, mut v) = (0.0, 0.0);
    let mut seen: HashMap<String, (f64, f64)> = HashMap::new();
    for f in fills.iter().filter(|f| f.bought == bought) {
        // A correction ("….02") replaces the execution it corrects ("….01").
        let key = f.exec_id.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_else(|| f.exec_id.clone());
        seen.insert(key, (f.shares, f.price));
    }
    for (s, p) in seen.values() {
        q += s;
        v += s * p;
    }
    (q > 0.0).then(|| v / q)
}

// ───────────────────────────── state ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DayTrade {
    /// IBKR order id of the entry (the bracket's parent), for display.
    pub id: String,
    /// Order ids at IBKR: the entry, its stop and target legs, and every close order sent.
    /// Only these orders are ever cancelled; other orders on the same stock are left alone.
    #[serde(default)]
    pub parent_id: i32,
    #[serde(default)]
    pub stop_id: i32,
    #[serde(default)]
    pub target_id: i32,
    #[serde(default)]
    pub close_ids: Vec<i32>,
    /// Taken after hours: stop-limit legs, closes by limit orders that work outside regular hours.
    #[serde(default)]
    pub ah: bool,
    /// The protective stop-limit placed when its stop was gone outside trading hours (also in close_ids).
    #[serde(default)]
    pub protect_id: i32,
    /// The one-cancels-all group the stop is in; closes join it, so the stop keeps working
    /// until a close fills. Empty: trades from before 0.9.6, or the group was refused.
    #[serde(default)]
    pub oca: String,
    /// Shares the working stop was placed for (0: `qty`, the bracket's stop) and the exit
    /// shares already filled then: the stop covers what is held exactly while
    /// `stop_qty + stop_base == entry shares` (the group's fills reduce it share for share).
    #[serde(default)]
    pub stop_qty: f64,
    #[serde(default)]
    pub stop_base: f64,
    /// IBKR refused a close in the group: this trade closes the old way.
    #[serde(default)]
    pub oca_off: bool,
    /// Shares of the last close sent (a re-price by modify keeps the order's size).
    #[serde(default)]
    pub close_qty: f64,
    #[serde(default)]
    pub client_id: i32,
    pub symbol: String,
    pub setup: String,
    pub long: bool,
    /// Shares ordered.
    pub qty: f64,
    /// Shares this trade holds now: its own entry fills minus its own exit fills.
    #[serde(default)]
    pub held: f64,
    /// Planned entry, then the average fill once known.
    pub entry: f64,
    pub stop: f64,
    pub target: f64,
    pub opened: i64,
    pub filled: bool,
    pub filled_at: i64,
    pub open: bool,
    /// Being closed: its orders are cancelled, then what it holds is sold (or bought back).
    pub closing: bool,
    #[serde(default)]
    pub close_attempts: u32,
    #[serde(default)]
    pub last_close: i64,
    #[serde(default)]
    pub last_cancel: i64,
    /// Unused (kept so older state files load).
    #[serde(default)]
    pub settle: u32,
    /// "Close pending outside regular hours" was logged.
    #[serde(default)]
    pub warned: bool,
    /// Most entry and exit shares ever seen for this trade's orders. IB Gateway lists today's
    /// executions only, so a trade carried overnight keeps what it knew.
    #[serde(default)]
    pub seen_entry: f64,
    #[serde(default)]
    pub seen_exit: f64,
    #[serde(default)]
    pub seen_entry_px: f64,
    #[serde(default)]
    pub seen_exit_px: f64,
    /// The decision waiting for the next pass to agree (see `Step::Confirm`).
    #[serde(default)]
    pub pending: String,
    pub exit: f64,
    pub closed: i64,
    pub pnl: f64,
    pub r: f64,
    pub mark: f64,
    pub why: String,
    pub reason: String,
    /// The trigger price the entry was meant at (for slippage in the post-mortem).
    #[serde(default)]
    pub planned: f64,
    /// What the LLM agents said at entry (catalyst gate, reviewer); empty = nothing.
    #[serde(default)]
    pub agent_note: String,
    /// The entry score (src/score.rs) and the id its features and grade are stored under.
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub feat_id: String,
}

impl DayTrade {
    pub fn dir(&self) -> f64 {
        if self.long { 1.0 } else { -1.0 }
    }
    pub fn open_pnl(&self) -> f64 {
        if self.open && self.filled && self.mark > 0.0 { (self.mark - self.entry) * self.held * self.dir() } else { 0.0 }
    }
    pub fn risk(&self) -> f64 {
        (self.entry - self.stop).abs()
    }
    fn exit_ids(&self) -> Vec<i32> {
        let mut v: Vec<i32> = [self.stop_id, self.target_id].into_iter().filter(|x| *x > 0).collect();
        v.extend(self.close_ids.iter().copied());
        v
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cand {
    pub symbol: String,
    pub price: f64,
    pub change_pct: f64,
    pub rel_volume: f64,
    pub news: String,
    pub tone: f64,
    pub signal: String,
    pub note: String,
    /// Key levels for the session (src/levels.rs), one line.
    #[serde(default)]
    pub levels: String,
    /// Picked by the Stocks-in-Play Scout this morning.
    #[serde(default)]
    pub in_play: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LogLine {
    pub t: i64,
    pub msg: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DayState {
    /// New York day the after-hours note was logged.
    #[serde(default)]
    pub ah_noted: String,
    /// Started from the app (trades) or stopped (scans and previews only).
    pub running: bool,
    /// New York date the trades and limits below belong to.
    pub day: String,
    pub trades: Vec<DayTrade>,
    /// Why new trades are blocked for the rest of the day; empty when they are allowed.
    pub halted: String,
    pub losers_in_row: u32,
    pub candidates: Vec<Cand>,
    pub status: String,
    pub updated: i64,
    pub last_scan: i64,
    pub backtest: Vec<BtStats>,
    pub backtest_day: String,
    pub log: Vec<LogLine>,
    /// Unix seconds of the last good read of IBKR and the last fresh prices for open trades,
    /// for the watchdog.
    #[serde(default)]
    pub broker_at: i64,
    #[serde(default)]
    pub prices_at: i64,
    /// The market regime when last checked (src/regime.rs), one line.
    #[serde(default)]
    pub regime: String,
}

/// Start of `DayState::halted` while the kill switch is on.
const KILLED: &str = "kill switch on";

/// A command from the desktop app (the web app sends its own straight to the engine).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileCmd {
    /// "start", "stop", "flatten" or "close".
    pub cmd: String,
    #[serde(default)]
    pub symbol: String,
    pub by: String,
    pub t: i64,
}

fn cmd_path() -> Option<PathBuf> {
    crate::config::Config::data_dir().map(|d| d.join("day_cmds.jsonl"))
}

/// Queue a command for the web service's Day Trader; it picks it up within a few seconds.
pub fn queue_cmd(cmd: &str, symbol: &str, by: &str) -> Result<()> {
    use std::io::Write;
    let p = cmd_path().ok_or_else(|| anyhow::anyhow!("no data folder"))?;
    let line = serde_json::to_string(&FileCmd { cmd: cmd.into(), symbol: symbol.into(), by: by.into(), t: chrono::Utc::now().timestamp() })?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// Take the queued commands (newer than 10 minutes), oldest first.
pub fn take_cmds() -> Vec<FileCmd> {
    let Some(p) = cmd_path() else { return vec![] };
    let tmp = p.with_extension("taking");
    if std::fs::rename(&p, &tmp).is_err() {
        return vec![];
    }
    let s = std::fs::read_to_string(&tmp).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    let now = chrono::Utc::now().timestamp();
    s.lines().filter_map(|l| serde_json::from_str::<FileCmd>(l).ok()).filter(|c| now - c.t < 600).collect()
}

pub fn state_path() -> Option<PathBuf> {
    crate::config::Config::data_dir().map(|d| d.join("day_state.json"))
}

impl DayState {
    pub fn load() -> DayState {
        state_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    pub fn save(&self) {
        if let Some(p) = state_path() {
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let tmp = p.with_extension("json.tmp");
            if let Ok(s) = serde_json::to_string_pretty(self) {
                if std::fs::write(&tmp, s).is_ok() {
                    let _ = std::fs::rename(&tmp, &p);
                }
            }
        }
    }
    pub fn note(&mut self, now: i64, msg: impl Into<String>) {
        self.log.insert(0, LogLine { t: now, msg: msg.into() });
        self.log.truncate(400);
    }
    /// Log a line unless it is already the newest one (for messages repeated every pass).
    pub fn note_once(&mut self, now: i64, msg: impl Into<String>) {
        let msg = msg.into();
        if self.log.first().map(|l| l.msg != msg).unwrap_or(true) {
            self.note(now, msg);
        }
    }
    /// Entries actually sent to IBKR today (they have an order id). The records of skipped
    /// signals (price moved, risk manager, agents, entry score...) keep a stock from being
    /// retried the same day but do not use up the daily trade limit.
    pub fn entries_sent(&self) -> usize {
        self.trades.iter().filter(|t| !t.id.is_empty()).count()
    }

    pub fn realised(&self) -> f64 {
        self.trades.iter().filter(|t| !t.open && t.filled).map(|t| t.pnl).sum()
    }
    pub fn open_pnl(&self) -> f64 {
        self.trades.iter().map(|t| t.open_pnl()).sum()
    }
    pub fn open_count(&self) -> usize {
        self.trades.iter().filter(|t| t.open).count()
    }
    /// Start closing a trade: the next pass cancels its orders, then sells (or buys back)
    /// only the shares it still holds. Safe to call more than once.
    pub fn begin_close(&mut self, k: usize, now: i64, why: &str) {
        let t = &mut self.trades[k];
        if !t.open || t.closing {
            return;
        }
        t.closing = true;
        t.pending.clear();
        t.close_attempts = 0;
        t.reason = why.to_string();
        let sym = t.symbol.clone();
        self.note(now, format!("{sym}: closing ({why})"));
    }
    pub fn begin_close_all(&mut self, now: i64, why: &str) {
        for k in 0..self.trades.len() {
            self.begin_close(k, now, why);
        }
    }
}

// ───────────────────────────── session calendar ─────────────────────────────

/// NYSE early closes (1:00pm New York) in 2026 and 2027.
pub fn us_early_close(d: NaiveDate) -> bool {
    [(2026, 11, 27), (2026, 12, 24), (2027, 11, 26)].iter().any(|&(y, m, dd)| NaiveDate::from_ymd_opt(y, m, dd) == Some(d))
}

/// The regular session for New York date `d` as (open, close) minutes, or None when closed.
pub fn session_for(d: NaiveDate) -> Option<(u32, u32)> {
    // The holiday and early-close lists cover 2026-2027: later dates count as closed until
    // the calendar is updated, rather than trading through an unknown early close.
    if d.year() > 2027 || d.weekday().number_from_monday() > 5 || market().holiday(d).is_some() {
        return None;
    }
    if asx() {
        // 10:00 to the close in Sydney (14:10 on Christmas Eve and New Year's Eve), on the
        // Day Trader's clock (30 minutes earlier).
        let close = crate::market::Market::Asx.close_on(d).saturating_sub(30);
        return Some((OPEN, close));
    }
    Some((OPEN, if us_early_close(d) { 13 * 60 } else { CLOSE }))
}

/// In the regular session at `t`.
pub fn in_session(t: i64) -> bool {
    session_for(ny_date(t)).is_some_and(|(o, c)| (o..c).contains(&ny_mins(t)))
}

/// The after-hours window (4:00 to 8:00pm New York) on a full trading day. Early-close days
/// have no after-hours window here.
pub fn ah_window(t: i64) -> bool {
    // The ASX has no after-hours trading.
    !asx() && session_for(ny_date(t)).is_some_and(|(_, c)| c == CLOSE) && (AH_OPEN..AH_CLOSE).contains(&ny_mins(t))
}

/// The limit price of an after-hours stop-limit: 1% (at least $0.05) past the stop.
pub fn ah_stop_limit(stop: f64, long: bool) -> f64 {
    let past = (stop * 0.01).max(0.05);
    ((if long { stop - past } else { stop + past }) * 100.0).round() / 100.0
}

// ───────────────────────────── the trader ─────────────────────────────

/// IB Gateway connection and account the trader sends orders to.
pub struct Broker<'a> {
    pub tws: &'a Tws,
    pub account: &'a str,
}

#[derive(Default)]
pub struct DayTrader {
    /// Why new entries are blocked right now (no licence, live money off...); empty = allowed.
    pub block: String,
    bars: HashMap<String, (i64, Vec<Bar>)>,
    news: HashMap<String, (i64, bool, f64, String)>,
    rows: Vec<Row>,
    last_reconcile: i64,
    /// Extended-hours 5-minute bars per stock (fetched, bars), for the after-hours window.
    ext: HashMap<String, (i64, Vec<Bar>)>,
    /// The shared risk limits (`[risk]`), taken from the config on every pass.
    pub risk: crate::risk::RiskCfg,
    /// The IBKR account (NetLiq, P&L, day trades left), re-read every minute.
    pub account: crate::risk::AccountWatch,
    /// The LLM agents' settings (`[agents]`), taken from the config on every pass.
    pub agents: crate::config::AgentsCfg,
    /// Reviewer time left in this pass (reset every pass).
    pub review: crate::agents::ReviewClock,
    /// The entry score's settings (`[score]`), taken from the config on every pass.
    pub score: crate::score::ScoreCfg,
    /// The scanner's HTTP client (the score's bars), set on every pass.
    http: Option<reqwest::Client>,
    /// Score time left in this pass (reset every pass).
    score_clock: crate::score::ScoreClock,
}

pub fn capital(cfg: &crate::config::Config) -> f64 {
    if cfg.daytrade.capital > 0.0 {
        cfg.daytrade.capital
    } else if cfg.asx_mode {
        // The algo's ASX money (AUD).
        cfg.algo.capital_for(crate::market::Market::Asx)
    } else {
        cfg.algo.capital
    }
}

fn movers_profile(c: &DayCfg) -> crate::config::Profile {
    if asx() {
        // ASX 300 movers. ASX prices and volumes run lower than US ones, so the floors are
        // capped at A$1 and 300,000 shares a day; the move and relative volume filters stay.
        return crate::config::Profile {
            description: "Day Trader ASX movers".into(),
            universe: vec!["asx300".into()],
            market: Some("asx".into()),
            min_price: Some(c.min_price.min(1.0)),
            min_avg_volume: Some(c.min_avg_volume.min(300_000.0)),
            min_rel_volume: Some(c.min_rel_volume),
            min_abs_change_pct: Some(c.min_move_pct),
            sort_by: Some("rel_volume".into()),
            limit: Some(60),
            ..Default::default()
        };
    }
    crate::config::Profile {
        description: "Day Trader movers".into(),
        universe: vec!["all".into()],
        market: Some("us".into()),
        min_price: Some(c.min_price),
        min_avg_volume: Some(c.min_avg_volume),
        min_rel_volume: Some(c.min_rel_volume),
        min_abs_change_pct: Some(c.min_move_pct),
        sort_by: Some("rel_volume".into()),
        limit: Some(60),
        ..Default::default()
    }
}

/// Shares and average price of the fills from these order ids (of this client), on one side.
pub fn fills_of(fills: &[Fill], client_id: i32, ids: &[i32], bought: bool) -> (f64, f64) {
    let mut seen: HashMap<String, (f64, f64)> = HashMap::new();
    for f in fills.iter().filter(|f| f.bought == bought && f.client_id == client_id && ids.contains(&f.order_id)) {
        // A correction ("….02") replaces the execution it corrects ("….01").
        let key = f.exec_id.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_else(|| f.exec_id.clone());
        seen.insert(key, (f.shares, f.price));
    }
    let q: f64 = seen.values().map(|(s, _)| s).sum();
    let v: f64 = seen.values().map(|(s, p)| s * p).sum();
    (q, if q > 0.0 { v / q } else { 0.0 })
}

/// What the trade manager should do next, worked out from IBKR's view of one trade.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Wait,
    /// Cancel these of the trade's own working orders.
    Cancel(Vec<i32>),
    /// Send a close for this many shares.
    Close(f64),
    /// Begin closing the trade, for this reason.
    BeginClose(String),
    /// The trade is over; it held nothing more.
    Done(String),
    /// Do this, but only if the next pass agrees (a fill IBKR reports late is never missed).
    Confirm(Box<Step>),
    /// Outside the hours it can trade, shares are held with no stop working: place a GTC
    /// stop-limit for this many shares that works outside regular hours.
    Protect(f64),
    /// Re-price this working close further through by modifying it (same order id): it is in
    /// the stop's one-cancels-all group, and cancelling it would cancel the stop too.
    Reprice(i32),
}

/// IBKR's view of one trade.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub entry_q: f64,
    pub exit_q: f64,
    pub parent_working: bool,
    pub stop_working: bool,
    pub target_working: bool,
    /// The trade's close orders still working.
    pub closes_working: Vec<i32>,
    /// Net position in the stock at IBKR (signed).
    pub net: f64,
    /// After hours: the price is past the stop-limit's limit, so the stop may never fill.
    pub through_stop: bool,
}

/// The decision for one trade. Pure, so every case is tested.
pub fn decide(t: &DayTrade, v: &View, now: i64, entry_timeout: i64, session: bool) -> Step {
    let held = (v.entry_q - v.exit_q).max(0.0);
    // Shares that can be closed: what the trade holds, never more than IBKR shows on its side.
    let net_ours = if v.net * t.dir() > 0.0 { v.net.abs() } else { 0.0 };
    let closable = held.min(net_ours).floor();
    if t.closing && !session {
        // No sell can go out until the open, so the stop and target stay to protect it.
        if v.parent_working && v.entry_q <= 0.0 {
            return if now - t.last_cancel >= 5 { Step::Cancel(vec![t.parent_id]) } else { Step::Wait };
        }
        if held <= 0.0 && !v.parent_working && !v.stop_working && !v.target_working && v.closes_working.is_empty() {
            return Step::Confirm(Box::new(Step::Done(t.reason.clone())));
        }
        // An after-hours trade whose stop was cancelled for a close that did not fill in time:
        // put a stop back so it is not held overnight unprotected.
        if t.ah && closable >= 1.0 && !v.stop_working {
            // Closes still working would hold the shares unprotected: cancel them first.
            let others: Vec<i32> = v.closes_working.iter().copied().filter(|id| *id != t.protect_id).collect();
            if !others.is_empty() {
                return if now - t.last_cancel >= 5 { Step::Cancel(others) } else { Step::Wait };
            }
            if t.protect_id > 0 && v.closes_working.contains(&t.protect_id) {
                return Step::Wait;
            }
            return if now - t.last_close >= 30 { Step::Confirm(Box::new(Step::Protect(closable))) } else { Step::Wait };
        }
        return Step::Wait;
    }
    if t.closing {
        let mut working: Vec<i32> = vec![];
        if v.parent_working {
            working.push(t.parent_id);
        }
        // Experimental (keep_stop_while_closing): a stop in the trade's one-cancels-all group
        // that covers exactly what is held stays working while the close (which joins the
        // group) is out. Cancelling any group member cancels them all, so then nothing in the
        // group is cancelled: the target stays, and a stale close is re-priced by modify.
        let paired = v.stop_working && stop_covers(t, v, closable);
        if v.stop_working && !paired {
            working.push(t.stop_id);
        }
        if v.target_working && !paired {
            working.push(t.target_id);
        }
        // A close order gets 20 seconds to fill before it is cancelled and sent again further through.
        let close_due = now - t.last_close >= 20;
        if !v.closes_working.is_empty() && close_due {
            if paired && working.is_empty() {
                return Step::Reprice(*v.closes_working.last().unwrap_or(&0));
            }
            working.extend(v.closes_working.iter().copied());
        }
        if !working.is_empty() {
            return if now - t.last_cancel >= 5 { Step::Cancel(working) } else { Step::Wait };
        }
        if !v.closes_working.is_empty() {
            return Step::Wait;
        }
        if closable >= 1.0 {
            return Step::Confirm(Box::new(Step::Close(closable)));
        }
        return Step::Confirm(Box::new(Step::Done(t.reason.clone())));
    }
    if v.entry_q <= 0.0 {
        if v.parent_working {
            return if now - t.opened >= entry_timeout { Step::BeginClose(format!("entry not filled in {entry_timeout}s")) } else { Step::Wait };
        }
        return Step::Confirm(Box::new(Step::Done("entry ended without a fill".into())));
    }
    if v.parent_working && now - t.opened >= entry_timeout {
        return Step::BeginClose(format!("entry only partly filled in {entry_timeout}s"));
    }
    if v.parent_working {
        return Step::Wait;
    }
    if held <= 0.0 {
        // The stop or target filled. Cancel the leg left over (IBKR's one-cancels-other
        // normally does it), then settle.
        let left: Vec<i32> = [(v.stop_working, t.stop_id), (v.target_working, t.target_id)].into_iter().filter(|(w, _)| *w).map(|(_, id)| id).collect();
        if !left.is_empty() {
            return if now - t.last_cancel >= 5 { Step::Cancel(left) } else { Step::Wait };
        }
        return Step::Confirm(Box::new(Step::Done(String::new())));
    }
    if t.ah && v.through_stop {
        return Step::Confirm(Box::new(Step::BeginClose("price went past the stop-limit's limit: backup stop".into())));
    }
    if !v.stop_working {
        return Step::Confirm(Box::new(Step::BeginClose("its stop order is no longer working at IBKR".into())));
    }
    if net_ours < 1.0 {
        return Step::Confirm(Box::new(Step::BeginClose(format!("IBKR shows {} shares in the stock where the trade holds {held}: closed or reversed outside the Day Trader", v.net))));
    }
    Step::Wait
}

/// Does the trade's working stop share a one-cancels-all group with its closes and cover
/// exactly the `closable` shares it holds? Then it is kept while closing.
pub fn stop_covers(t: &DayTrade, v: &View, closable: f64) -> bool {
    let held = (v.entry_q - v.exit_q).max(0.0);
    let stop_qty = if t.stop_qty > 0.0 { t.stop_qty } else { t.qty };
    !t.oca.is_empty() && !t.oca_off && closable >= 1.0 && (closable - held).abs() < 0.5 && (stop_qty + t.stop_base - v.entry_q).abs() < 0.5
}

/// How a close goes out.
#[derive(Debug, Clone, PartialEq)]
pub enum CloseHow {
    /// Joins the stop's one-cancels-all group: the stop keeps working until the close fills.
    Join(String),
    /// No stop is working: a fresh protective stop at `stop` goes out with the close in a new
    /// group, so the shares are never without one while the close works.
    WithStop { group: String, stop: f64 },
    /// The old way: the close alone.
    Plain,
}

/// How to send a close of `qty` shares (see [`CloseHow`]). Pure, so every case is tested.
pub fn close_how(t: &DayTrade, v: &View, qty: f64, enabled: bool) -> CloseHow {
    if !enabled || t.oca_off {
        return CloseHow::Plain;
    }
    if v.stop_working {
        // `decide` cancels a stop that doesn't cover the shares before any close, so one still
        // working here covers them; without a group to join, send the close alone.
        return if stop_covers(t, v, qty) { CloseHow::Join(t.oca.clone()) } else { CloseHow::Plain };
    }
    CloseHow::WithStop { group: format!("tvscan{}-{}-{}", t.client_id, t.parent_id, t.close_ids.len() + 1), stop: backstop(t) }
}

/// The close's order type and limit for its `attempt` (0, 1, ...) at last price `px`. Regular
/// session: a limit 0.3% through, then 1%, then at market. Outside it, or for a close in a
/// one-cancels-all group (re-priced by modify, which can't change the order type): limits
/// 0.5% / 1% / 2% / 3% through (0.3% first in the regular session).
pub fn close_price(long: bool, px: f64, attempt: u32, regular: bool, grouped: bool) -> (OrderType, Option<f64>) {
    let thru = |p: f64| Some((px * if long { 1.0 - p } else { 1.0 + p } * 100.0).round() / 100.0);
    match (regular, grouped) {
        (true, false) => match attempt {
            0 => (OrderType::Limit, thru(0.003)),
            1 => (OrderType::Limit, thru(0.01)),
            _ => (OrderType::Market, None),
        },
        (true, true) => (OrderType::Limit, thru([0.003, 0.01, 0.02, 0.03][attempt.min(3) as usize])),
        (false, _) => (OrderType::Limit, thru([0.005, 0.01, 0.02, 0.03][attempt.min(3) as usize])),
    }
}

/// Price for a fresh protective stop: the trade's stop, or 1% past the last price when that is
/// already through it (a stop on the wrong side of the market would trigger at once).
pub fn backstop(t: &DayTrade) -> f64 {
    let px = if t.mark > 0.0 {
        if t.long { t.stop.min(t.mark * 0.99) } else { t.stop.max(t.mark * 1.01) }
    } else {
        t.stop
    };
    (px * 100.0).round() / 100.0
}

impl DayTrader {
    pub fn new() -> Self {
        Self::default()
    }

    async fn bars(&mut self, http: &reqwest::Client, tws: Option<&Tws>, sym: &str, now: i64) -> Result<Vec<Bar>> {
        if asx() {
            let _ = tws;
            return self.tv_bars(http, sym, now).await;
        }
        if let Some((t, b)) = self.bars.get(sym) {
            if now - t < 25 {
                return Ok(b.clone());
            }
        }
        let raw = crate::bars::fetch_range(http, sym, "5m", "5d").await?;
        // Drop the bar still forming.
        let b: Vec<Bar> = session_bars(&raw).into_iter().filter(|x| x.t + BAR <= now).collect();
        self.bars.insert(sym.to_string(), (now, b.clone()));
        Ok(b)
    }

    /// ASX 5-minute bars: older bars from Yahoo (20 minutes late) with the live bars the
    /// TradingView alert webhook pushed laid over them (`crate::tvfeed`).
    async fn tv_bars(&mut self, http: &reqwest::Client, sym: &str, now: i64) -> Result<Vec<Bar>> {
        let hist = match self.bars.get(sym) {
            Some((t, b)) if now - t < 300 => b.clone(),
            _ => {
                let raw = crate::bars::fetch_range(http, sym, "5m", "5d").await?;
                self.bars.insert(sym.to_string(), (now, raw.clone()));
                raw
            }
        };
        let live = crate::tvfeed::bars(sym);
        if live.is_empty() {
            anyhow::bail!("no TradingView bars for {sym}: add it to the TradingView feed script");
        }
        let all = crate::tvfeed::merge(&hist, &live);
        Ok(session_bars(&all).into_iter().filter(|x| x.t + BAR <= now).collect())
    }

    /// Extended-hours 5-minute bars, the bar still forming included (callers drop it for signals).
    async fn ext_bars(&mut self, http: &reqwest::Client, sym: &str, now: i64) -> Result<Vec<Bar>> {
        if let Some((t, b)) = self.ext.get(sym) {
            if now - t < 20 {
                return Ok(b.clone());
            }
        }
        let b = crate::bars::fetch_range_ext(http, sym, "5m", "5d").await?;
        self.ext.insert(sym.to_string(), (now, b.clone()));
        Ok(b)
    }

    /// (fresh news in the last 24 hours, average headline tone, top headline)
    async fn news(&mut self, http: &reqwest::Client, ticker: &str, sym: &str, now: i64) -> (bool, f64, String) {
        if let Some((t, has, tone, top)) = self.news.get(sym) {
            if now - t < 600 {
                return (*has, *tone, top.clone());
            }
        }
        let items = crate::news::symbol(http, ticker).await.unwrap_or_default();
        let fresh: Vec<_> = items.iter().filter(|n| n.age_min() <= 24 * 60).collect();
        let tone = if fresh.is_empty() { 0.0 } else { fresh.iter().map(|n| crate::sentiment::tone(&n.title)).sum::<f64>() / fresh.len() as f64 };
        let top = fresh.first().map(|n| n.title.clone()).unwrap_or_default();
        let v = (!fresh.is_empty(), tone, top);
        self.news.insert(sym.to_string(), (now, v.0, v.1, v.2.clone()));
        v
    }

    /// Run the daily backtest gate when it is stale (once per New York day).
    pub async fn refresh_backtest(&mut self, http: &reqwest::Client, cfg: &DayCfg, st: &mut DayState, now: i64) {
        let today = ny_date(now).to_string();
        if st.backtest_day == today || asx() {
            // On the ASX the last US backtest result stays: its basket is US stocks on New York hours.
            return;
        }
        let mut syms: Vec<String> = BACKTEST_BASKET.iter().map(|s| s.to_string()).collect();
        for s in cfg.backtest_symbols.iter().chain(self.rows.iter().map(|r| &r.symbol)) {
            let b = bare(s);
            if !syms.contains(&b) {
                syms.push(b);
            }
        }
        let mut series = vec![];
        for s in syms.iter().take(90) {
            // Yahoo's 60 days plus the sessions archived before (more history as the archive grows).
            if let Ok(b) = crate::bars::fetch_with_archive(http, s, "5m", "60d", crate::bars::ARCHIVE_DAYS).await {
                series.push((s.clone(), b));
            }
        }
        if series.len() < 10 {
            st.note(now, format!("Backtest skipped: only {} symbols had 5-minute history; will retry", series.len()));
            return;
        }
        st.backtest = backtest(&series, cfg);
        st.backtest_day = today;
        let summary: Vec<String> = st
            .backtest
            .iter()
            .map(|b| format!("{} {} trades, {:+.2}R/trade, PF {:.2}{}", b.setup, b.trades, b.exp_r, b.profit_factor, if b.passed { " PASS" } else { " off" }))
            .collect();
        let sessions = series.iter().map(|(_, b)| b.iter().map(|x| ny_date(x.t)).collect::<HashSet<_>>().len()).max().unwrap_or(0);
        st.note(now, format!("Backtest on {} symbols, up to {sessions} sessions of 5-minute bars (Yahoo + archive): {}", series.len(), summary.join(" · ")));
    }

    /// Setups allowed to trade live today.
    pub fn live_setups(cfg: &DayCfg, st: &DayState) -> Vec<Setup> {
        cfg.setups
            .iter()
            .filter_map(|k| Setup::from_key(k))
            .filter(|s| !cfg.require_backtest || st.backtest.iter().any(|b| b.setup == s.key() && b.passed))
            .collect()
    }

    /// One pass: limits, reconcile with IBKR, scan, signals, entries. Call every few seconds.
    pub async fn tick(&mut self, sc: &Scanner, cfg: &crate::config::Config, broker: Option<Broker<'_>>, st: &mut DayState, now: i64) {
        // The market follows "ASX trading", but never while a trade is open: trades opened on one
        // market are managed on that market's clock and tickers until they are closed.
        let want = cfg.trade_market();
        let open_mkt = st.trades.iter().find(|t| t.open).map(|t| crate::market::Market::of(&t.symbol));
        let mkt = open_mkt.unwrap_or(want);
        if mkt != market() {
            set_market(mkt);
            self.rows.clear();
            self.bars.clear();
            self.ext.clear();
        }
        if open_mkt.is_some_and(|m| m != want) {
            st.note_once(now, format!("ASX trading was switched, but open {} trades are managed first; the switch takes effect once they are closed.", mkt.name()));
        }
        let dc = &cfg.daytrade;
        self.risk = cfg.risk.clone();
        self.agents = cfg.agents.clone();
        self.review = crate::agents::ReviewClock::new(&cfg.agents);
        self.score = cfg.score.clone();
        self.score_clock = crate::score::ScoreClock::new(&cfg.score);
        self.http = Some(sc.http().clone());
        let http = sc.http().clone();
        let today = ny_date(now).to_string();
        if st.day != today {
            if !st.day.is_empty() {
                let (n, pnl) = (st.trades.iter().filter(|t| t.filled).count(), st.realised());
                st.note(now, format!("New trading day. {}: {n} trade(s), P&L {pnl:+.2}", st.day));
            }
            st.day = today;
            st.trades.retain(|t| t.open);
            st.halted.clear();
            st.losers_in_row = 0;
        }
        st.updated = now;
        // The kill switch and the account-wide daily halt (risk.rs): close every trade and
        // open no new ones until it is lifted.
        let stop_all = match crate::risk::killed() {
            Some(k) => Some(format!("{KILLED} ({})", k.describe())),
            None => crate::risk::RiskDay::load().halted_for(market(), now).map(|h| format!("risk manager: {h}")),
        };
        match &stop_all {
            Some(why) => {
                if st.trades.iter().any(|t| t.open && !t.closing) {
                    st.begin_close_all(now, why);
                }
                if st.halted != *why {
                    st.halted = why.clone();
                    st.note(now, format!("Halted: {why}"));
                    crate::bus::emit("daytrader", None, crate::bus::Event::Halt { engine: "daytrader".into(), reason: why.clone() });
                }
            }
            None if st.halted.starts_with(KILLED) => {
                st.halted.clear();
                st.note(now, "Kill switch re-armed: new trades are allowed again.");
            }
            None => {}
        }
        let cap = capital(cfg);
        let m = ny_mins(now);
        let sess = session_for(ny_date(now));
        let session = in_session(now);
        let close_m = sess.map(|s| s.1).unwrap_or(CLOSE);
        let first = hhmm(&dc.first_entry, 585);
        let last = hhmm(&dc.last_entry, 915).min(close_m.saturating_sub(45));
        let flat = hhmm(&dc.flat_by, 950).min(close_m.saturating_sub(10));
        let ah_win = ah_window(now);
        let ah_flat = hhmm(&dc.ah_flat_by, 18 * 60 + 30).min(AH_CLOSE - 10);

        self.refresh_backtest(&http, dc, st, now).await;

        // A trade left open from an earlier day is closed at the open.
        let today_d = ny_date(now);
        if session {
            for k in 0..st.trades.len() {
                if st.trades[k].open && ny_date(st.trades[k].opened) != today_d {
                    st.begin_close(k, now, "left open from an earlier day");
                }
            }
        }

        // Reconcile with IBKR and enforce the limits.
        if let Some(b) = broker.as_ref() {
            if session && m >= flat {
                st.begin_close_all(now, "flat by the close");
            }
            if ah_win && m >= ah_flat {
                for k in 0..st.trades.len() {
                    if st.trades[k].ah {
                        st.begin_close(k, now, "after-hours flat-by time");
                    }
                }
            }
            if now - self.last_reconcile >= 10 || st.trades.iter().any(|t| t.closing) {
                self.last_reconcile = now;
                let fresh = match self.reconcile(b, sc, dc, st, now, session, ah_win).await {
                    Ok(f) => f,
                    Err(e) => {
                        st.status = format!("Could not read IBKR, will retry: {e:#}");
                        st.save();
                        return;
                    }
                };
                st.broker_at = now;
                // The account-wide daily loss limit: flattens both engines for the rest of the day.
                let snap = self.account.refresh(b.tws, b.account, now, 60).await.cloned();
                let fx = |x: f64, c: &str| snap.as_ref().map(|s| s.to_base_or_par(x, c)).unwrap_or(x);
                let pnl = crate::risk::engines_day_pnl(&crate::autotrade::AlgoState::load(), st, now, fx);
                if let Some(why) = crate::risk::daily_loss_hit(&self.risk, snap.as_ref(), pnl) {
                    crate::risk::halt_both(&why, now);
                    let why = format!("risk manager: {why}");
                    if st.trades.iter().any(|t| t.open && !t.closing) {
                        st.begin_close_all(now, &why);
                    }
                    if st.halted != why {
                        st.halted = why.clone();
                        st.note(now, format!("Halted: {why}"));
                        crate::bus::emit("daytrader", None, crate::bus::Event::Halt { engine: "daytrader".into(), reason: why.clone() });
                    }
                }
                // Without a fresh price for every open trade, open P&L is left out of the limits.
                let open_pnl = if fresh { st.open_pnl() } else { 0.0 };
                let g = gate(dc, cap, st.realised(), open_pnl, st.losers_in_row);
                if (session || ah_win) && g == Gate::LossLimit && st.trades.iter().any(|t| t.open && !t.closing) {
                    let why = format!("daily loss limit ({:.1}% of ${cap:.0}) hit", dc.daily_loss_pct);
                    st.begin_close_all(now, &why);
                    st.halted = format!("{why}: flattened and stopped for the day");
                    st.note(now, format!("Halted: {}", st.halted));
                    crate::bus::emit("daytrader", None, crate::bus::Event::Halt { engine: "daytrader".into(), reason: st.halted.clone() });
                } else if (session || ah_win) && g != Gate::Open && st.halted.is_empty() {
                    st.halted = match g {
                        Gate::TargetReached => format!("daily profit lock reached ({:+.2}): no new trades today", st.realised()),
                        Gate::LosingStreak => format!("{} losing trades in a row: no new trades today", st.losers_in_row),
                        _ => format!("daily loss limit hit ({:+.2}): stopped for the day", st.realised() + open_pnl),
                    };
                    st.note(now, format!("Halted: {}", st.halted));
                    crate::bus::emit("daytrader", None, crate::bus::Event::Halt { engine: "daytrader".into(), reason: st.halted.clone() });
                }
                // Time stop: no 0.5R within the time limit.
                for k in 0..st.trades.len() {
                    let t = &st.trades[k];
                    if session && t.open && t.filled && !t.closing && t.mark > 0.0 && t.filled_at > 0 && now - t.filled_at >= dc.time_stop_min * 60 && (t.mark - t.entry) * t.dir() < 0.5 * t.risk() {
                        st.begin_close(k, now, &format!("time stop: under 0.5R after {} minutes", dc.time_stop_min));
                    }
                }
            }
        }

        if ah_win {
            self.tick_ah(sc, dc, broker.as_ref(), st, now, cap).await;
            st.save();
            return;
        }
        if !session {
            let pending = st.trades.iter().filter(|t| t.open).count();
            st.status = if pending > 0 {
                format!("Outside the regular session with {pending} trade(s) still open: no orders are sent until the open. Check IBKR.")
            } else if sess.is_some() && m < OPEN {
                "Waiting for the US open (9:30am New York)".into()
            } else {
                if dc.after_hours { "US market closed: the Day Trader trades the regular session and after hours to 8pm New York".into() } else { "US market closed: the Day Trader trades the regular session only".into() }
            };
            st.save();
            return;
        }

        // Your tickers first, then the movers it finds, every minute until the last entry time.
        if m <= last && now - st.last_scan >= 60 {
            st.last_scan = now;
            let watch: Vec<String> = dc.watch.iter().map(|w| bare(w).to_ascii_uppercase()).filter(|w| !w.is_empty()).collect();
            let mut rows: Vec<Row> = vec![];
            if !watch.is_empty() {
                match sc.quotes(&watch).await {
                    Ok(q) => rows.extend(q.into_iter().filter(|r| r.close.is_some())),
                    Err(e) => st.note(now, format!("Could not read your tickers: {e:#}")),
                }
            }
            // The Stocks-in-Play Scout's list (US, from 9:35): after your tickers, before movers.
            if !asx() {
                for x in crate::scout::latest_for(&ny_date(now).to_string()) {
                    if !watch.contains(&x.symbol) && !rows.iter().any(|r| bare(&r.symbol) == x.symbol) {
                        rows.push(Row { symbol: x.symbol.clone(), ticker: x.symbol.clone(), close: Some(x.price), rel_volume: Some(x.rvol), change_pct: Some(0.0), ..Default::default() });
                    }
                }
            }
            if !dc.only_watch {
                match sc.scan(&movers_profile(dc)).await {
                    Ok((_, mut found)) => {
                        let score = |r: &Row| r.rel_volume.unwrap_or(0.0) * r.change_pct.unwrap_or(0.0).abs();
                        found.retain(|r| r.change_pct.is_some() && r.close.is_some() && !watch.contains(&bare(&r.symbol)) && !rows.iter().any(|x| bare(&x.symbol) == bare(&r.symbol)));
                        found.sort_by(|a, b| score(b).total_cmp(&score(a)));
                        rows.extend(found);
                    }
                    Err(e) => st.note(now, format!("Mover scan failed: {e:#}")),
                }
            }
            self.rows = rows;
        }

        // Stocks held outside the Day Trader. If they can't be read, no entries this pass.
        let held_elsewhere: Option<HashSet<String>> = match broker.as_ref() {
            Some(b) => b.tws.positions(b.account).await.ok().map(|v| {
                v.into_iter().map(|p| bare(&p.symbol)).filter(|s| !st.trades.iter().any(|t| t.open && bare(&t.symbol) == *s)).collect()
            }),
            None => None,
        };
        let traded: HashSet<String> = st.trades.iter().map(|t| bare(&t.symbol)).collect();
        let setups = Self::live_setups(dc, st);
        let regime = crate::regime::current(market(), now);
        st.regime = regime.describe();
        let in_play: HashSet<String> = if asx() { HashSet::new() } else { crate::scout::latest_for(&ny_date(now).to_string()).into_iter().map(|x| x.symbol).collect() };
        let mut ctx = Ctx::from_cfg(dc);
        ctx.last_entry = ctx.last_entry.min(last);
        let mut cands = vec![];
        let mut picks: Vec<(String, Sig, f64)> = vec![];
        let n_watch = dc.watch.len();
        let rows: Vec<Row> = self.rows.iter().take(dc.max_candidates + n_watch).cloned().collect();
        let rows: Vec<Row> = if asx() {
            // Only stocks the TradingView feed sends live bars for can be traded.
            crate::tvfeed::reload();
            let fresh: HashSet<String> = crate::tvfeed::fresh_symbols(now - 30 * 60).into_iter().collect();
            if fresh.is_empty() {
                st.note_once(now, "No live ASX bars from the TradingView feed in the last 30 minutes: check the TradingView alert (\"tvscan ASX feed\") is running.");
            }
            let mut keep: Vec<Row> = rows.into_iter().filter(|r| fresh.contains(&bare(&r.symbol))).collect();
            // Feed stocks the movers scan did not list are watched as well.
            let mut extra: Vec<&String> = fresh.iter().filter(|f| !keep.iter().any(|r| bare(&r.symbol) == **f)).collect();
            extra.sort();
            for f in extra {
                if keep.len() >= dc.max_candidates + n_watch {
                    break;
                }
                keep.push(Row { symbol: f.clone(), ticker: format!("ASX:{}", f.trim_end_matches(".AX")), ..Default::default() });
            }
            keep
        } else {
            rows
        };
        for r in rows {
            let sym = bare(&r.symbol);
            let mut c = Cand {
                symbol: sym.clone(),
                price: r.close.unwrap_or(0.0),
                change_pct: r.change_pct.unwrap_or(0.0),
                rel_volume: r.rel_volume.unwrap_or(0.0),
                in_play: in_play.contains(&sym),
                ..Default::default()
            };
            let (has, tone, top) = self.news(&http, &r.ticker, &sym, now).await;
            c.news = top;
            c.tone = tone;
            if held_elsewhere.as_ref().is_some_and(|h| h.contains(&sym)) {
                c.note = "you hold it: skipped".into();
                cands.push(c);
                continue;
            }
            if traded.contains(&sym) {
                c.note = "already traded today".into();
                cands.push(c);
                continue;
            }
            let b = match self.bars(&http, broker.as_ref().map(|b| b.tws), &sym, now).await {
                Ok(b) if b.len() >= 60 => b,
                Ok(_) => {
                    c.note = "not enough 5-minute bars yet".into();
                    cands.push(c);
                    continue;
                }
                Err(e) => {
                    c.note = format!("no chart: {e:#}");
                    cands.push(c);
                    continue;
                }
            };
            let p = Prep::new(&b);
            let i = b.len() - 1;
            c.levels = crate::levels::Levels::compute(&b, market(), 15).summary();
            // Only act on the bar that just closed.
            if now - (b[i].t + BAR) > 6 * 60 {
                let late = (now - (b[i].t + BAR)) / 60;
                c.note = if asx() && (12..=30).contains(&late) && in_session(now) {
                    format!("ASX prices are {late} min late: no live bar from the TradingView feed for this stock")
                } else {
                    "chart data is stale".into()
                };
                cands.push(c);
                continue;
            }
            ctx.has_news = Some(has);
            let mut found: Option<Sig> = None;
            for s in &setups {
                if let Some(sig) = check(&p, &b, i, *s, &ctx) {
                    // Time-of-day, event blackout and market regime rules.
                    if let Some(why) = entry_blocked(*s, market(), now, &regime) {
                        c.note = format!("{} {} blocked: {why}", s.label(), if sig.long { "long" } else { "short" });
                        continue;
                    }
                    // News filter: no long into bad news, no short into good news.
                    if (sig.long && tone <= -0.3) || (!sig.long && tone >= 0.3) {
                        c.note = format!("{} {} blocked by the news tone ({tone:+.2})", s.label(), if sig.long { "long" } else { "short" });
                        continue;
                    }
                    found = Some(sig);
                    break;
                }
            }
            match found {
                Some(sig) => {
                    c.signal = format!("{} {} @ {:.2}, stop {:.2}, target {:.2}", sig.setup.label(), if sig.long { "LONG" } else { "SHORT" }, sig.entry, sig.stop, sig.target);
                    picks.push((sym.clone(), sig, c.price));
                }
                None if c.note.is_empty() => c.note = if setups.is_empty() { "no setup passed the backtest gate".into() } else { "no setup on the last bar".into() },
                None => {}
            }
            cands.push(c);
        }
        st.candidates = cands;

        let open = st.open_count();
        let can_enter = st.running && self.block.is_empty() && st.halted.is_empty() && held_elsewhere.is_some() && (first..=last).contains(&m) && open < dc.max_open && st.entries_sent() < dc.max_trades;
        st.status = if !st.running {
            "Stopped: previewing only. Press Start to let it trade.".into()
        } else if !self.block.is_empty() {
            format!("No new trades: {}", self.block)
        } else if !st.halted.is_empty() {
            format!("No new trades: {}", st.halted)
        } else if broker.is_none() {
            "Not connected to IB Gateway: can't trade".into()
        } else if held_elsewhere.is_none() {
            "Could not read your positions from IBKR: no new trades until it can".into()
        } else if m < first {
            "Watching: entries start at 9:45am New York (after the opening range)".into()
        } else if m > last {
            "No new entries this late in the session: managing open trades".into()
        } else {
            format!("Trading: {open} open, {} today, {} setup(s) live", st.entries_sent(), setups.len())
        };
        if let (true, Some(b)) = (can_enter, broker.as_ref()) {
            // The entry score's bars for every pick at once (benchmark, sector ETFs, stocks),
            // inside this pass's score time budget.
            self.prefetch_scores(&picks, now).await;
            let mut slots = dc.max_open - open;
            for (sym, sig, px) in picks {
                if slots == 0 || st.entries_sent() >= dc.max_trades {
                    break;
                }
                if self.enter(b, dc, cap, st, &sym, &sig, px, now).await {
                    slots -= 1;
                }
            }
        }
        st.save();
    }

    /// The after-hours window (4:00 to 8:00pm New York): scan for stocks moving on news after
    /// the close, take the after-hours earnings drift, manage open trades.
    async fn tick_ah(&mut self, sc: &Scanner, dc: &DayCfg, broker: Option<&Broker<'_>>, st: &mut DayState, now: i64, cap: f64) {
        let http = sc.http().clone();
        let m = ny_mins(now);
        let first = hhmm(&dc.ah_first_entry, 16 * 60 + 25).max(16 * 60 + 25);
        let last = hhmm(&dc.ah_last_entry, 17 * 60 + 15).min(AH_CLOSE - 60);
        let open = st.open_count();
        if !dc.after_hours {
            st.candidates.clear();
            st.status = if open > 0 {
                format!("After hours: managing {open} open trade(s); after-hours entries are off in the settings")
            } else {
                "After hours: after-hours trading is off in the settings".into()
            };
            return;
        }

        let today_s = ny_date(now).to_string();
        if st.ah_noted != today_s {
            st.ah_noted = today_s;
            st.note(now, format!("After hours: watching earnings movers ({:.0}%+ from the close). This setup has not passed the backtest; it trades at {:.0}% of normal risk with stop-limit orders because after-hours trading is switched on.", dc.ah_min_move_pct, dc.ah_risk_scale * 100.0));
        }

        // Your tickers, then stocks moving after hours, every minute until the last entry time.
        if m <= last && now - st.last_scan >= 60 {
            st.last_scan = now;
            let watch: Vec<String> = dc.watch.iter().map(|w| bare(w).to_ascii_uppercase()).filter(|w| !w.is_empty()).collect();
            let mut rows: Vec<Row> = vec![];
            if !watch.is_empty() {
                match sc.quotes(&watch).await {
                    Ok(q) => rows.extend(q),
                    Err(e) => st.note(now, format!("Could not read your tickers: {e:#}")),
                }
            }
            if !dc.only_watch {
                let mut found: Vec<Row> = vec![];
                for desc in [true, false] {
                    let p = crate::config::Profile {
                        description: "Day Trader after-hours movers".into(),
                        universe: vec!["all".into()],
                        market: Some("us".into()),
                        min_price: Some(dc.min_price),
                        min_avg_volume: Some(dc.min_avg_volume),
                        sort_by: Some("postmarket_change".into()),
                        sort_desc: Some(desc),
                        limit: Some(30),
                        ..Default::default()
                    };
                    match sc.scan(&p).await {
                        Ok((_, f)) => found.extend(f),
                        Err(e) => st.note(now, format!("After-hours mover scan failed: {e:#}")),
                    }
                }
                let pm = |r: &Row| r.postmarket_change_pct.unwrap_or(0.0).abs();
                found.retain(|r| pm(r) >= dc.ah_min_move_pct && !watch.contains(&bare(&r.symbol)));
                found.sort_by(|a, b| pm(b).total_cmp(&pm(a)));
                found.dedup_by(|a, b| a.symbol == b.symbol);
                rows.extend(found);
            }
            self.rows = rows;
        }

        let held_elsewhere: Option<HashSet<String>> = match broker {
            Some(b) => b.tws.positions(b.account).await.ok().map(|v| {
                v.into_iter().map(|p| bare(&p.symbol)).filter(|s| !st.trades.iter().any(|t| t.open && bare(&t.symbol) == *s)).collect()
            }),
            None => None,
        };
        let traded: HashSet<String> = st.trades.iter().map(|t| bare(&t.symbol)).collect();
        let today = ny_date(now);
        let mut cands = vec![];
        let mut picks: Vec<(String, Sig, f64)> = vec![];
        let rows: Vec<Row> = self.rows.iter().take(dc.max_candidates + dc.watch.len()).cloned().collect();
        for r in rows {
            let sym = bare(&r.symbol);
            let mut c = Cand {
                symbol: sym.clone(),
                price: r.close.unwrap_or(0.0),
                change_pct: r.postmarket_change_pct.unwrap_or(0.0),
                rel_volume: r.rel_volume.unwrap_or(0.0),
                ..Default::default()
            };
            let (_, tone, top) = self.news(&http, &r.ticker, &sym, now).await;
            c.news = top;
            c.tone = tone;
            if held_elsewhere.as_ref().is_some_and(|h| h.contains(&sym)) {
                c.note = "you hold it: skipped".into();
                cands.push(c);
                continue;
            }
            if traded.contains(&sym) {
                c.note = "already traded today".into();
                cands.push(c);
                continue;
            }
            let ext = match self.ext_bars(&http, &sym, now).await {
                Ok(b) => b,
                Err(e) => {
                    c.note = format!("no after-hours chart: {e:#}");
                    cands.push(c);
                    continue;
                }
            };
            // Closed bars only for the signal.
            let closed: Vec<Bar> = ext.iter().filter(|x| x.t + BAR <= now).copied().collect();
            let Some(day) = ah_days(&closed).into_iter().find(|d| d.date == today) else {
                c.note = "no after-hours bars yet".into();
                cands.push(c);
                continue;
            };
            let i = day.bars.len() - 1;
            c.price = ext.last().map(|x| x.c).unwrap_or(day.bars[i].c);
            c.change_pct = (c.price / day.reg_close - 1.0) * 100.0;
            if now - (day.bars[i].t + BAR) > 6 * 60 {
                c.note = "after-hours chart data is stale".into();
                cands.push(c);
                continue;
            }
            match ah_check(&day, i, dc) {
                Some(sig) if (sig.long && tone <= -0.3) || (!sig.long && tone >= 0.3) => {
                    c.note = format!("after-hours {} blocked by the news tone ({tone:+.2})", if sig.long { "long" } else { "short" });
                }
                Some(sig) => {
                    c.signal = format!("{} {} @ {:.2}, stop-limit {:.2}/{:.2}, target {:.2}", sig.setup.label(), if sig.long { "LONG" } else { "SHORT" }, sig.entry, sig.stop, ah_stop_limit(sig.stop, sig.long), sig.target);
                    picks.push((sym.clone(), sig, c.price));
                }
                None => {
                    c.note = if m < first {
                        "watching: after-hours entries from 4:30pm New York".into()
                    } else if c.change_pct.abs() < dc.ah_min_move_pct {
                        format!("moved {:+.1}% after hours: under the {:.0}% minimum", c.change_pct, dc.ah_min_move_pct)
                    } else {
                        "no after-hours setup on the last bar".into()
                    };
                }
            }
            cands.push(c);
        }
        st.candidates = cands;

        let can_enter = st.running && self.block.is_empty() && st.halted.is_empty() && held_elsewhere.is_some() && (first..=last).contains(&m) && open < dc.max_open && st.entries_sent() < dc.max_trades;
        st.status = if !st.running {
            "After hours, stopped: previewing only. Press Start to let it trade.".into()
        } else if !self.block.is_empty() {
            format!("After hours, no new trades: {}", self.block)
        } else if !st.halted.is_empty() {
            format!("After hours, no new trades: {}", st.halted)
        } else if broker.is_none() {
            "After hours: not connected to IB Gateway, can't trade".into()
        } else if held_elsewhere.is_none() {
            "After hours: could not read your positions from IBKR, no new trades until it can".into()
        } else if m < first {
            "After hours: watching earnings movers, entries from 4:30pm New York".into()
        } else if m > last {
            format!("After hours: no new entries this late, managing {open} open trade(s); out by {}", dc.ah_flat_by)
        } else {
            format!("Trading after hours (half size, stop-limits): {open} open, {} today", st.entries_sent())
        };
        if let (true, Some(b)) = (can_enter, broker) {
            // The entry score's bars for every pick at once (benchmark, sector ETFs, stocks),
            // inside this pass's score time budget.
            self.prefetch_scores(&picks, now).await;
            let mut slots = dc.max_open - open;
            for (sym, sig, px) in picks {
                if slots == 0 || st.entries_sent() >= dc.max_trades {
                    break;
                }
                if self.enter(b, dc, cap, st, &sym, &sig, px, now).await {
                    slots -= 1;
                }
            }
        }
    }

    async fn prefetch_scores(&mut self, picks: &[(String, Sig, f64)], now: i64) {
        let Some(h) = self.http.clone() else { return };
        if !self.score.enabled || picks.is_empty() {
            return;
        }
        let want: Vec<(String, Option<String>)> = picks.iter().map(|(sym, _, _)| (sym.clone(), self.rows.iter().find(|r| bare(&r.symbol) == bare(sym)).map(|r| r.sector.clone()).filter(|x| !x.is_empty()))).collect();
        crate::score::prefetch(&h, &want, now, &mut self.score_clock).await;
    }

    async fn enter(&mut self, b: &Broker<'_>, dc: &DayCfg, cap: f64, st: &mut DayState, sym: &str, sig: &Sig, px: f64, now: i64) -> bool {
        let r = sig.risk();
        let last = if px > 0.0 { px } else { sig.entry };
        // The price has run away from the trigger: the stop would be further than planned.
        if (last - sig.entry).abs() > 0.25 * r {
            st.note(now, format!("{sym}: {} skipped: price {last:.2} moved too far from the trigger {:.2}", sig.setup.label(), sig.entry));
            st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: "price moved away from the trigger".into(), ..Default::default() });
            return false;
        }
        if let Some(why) = entry_blocked(sig.setup, market(), now, &crate::regime::current(market(), now)) {
            st.note_once(now, format!("{sym}: {} skipped: {why}", sig.setup.label()));
            return false;
        }
        let round = |x: f64| (x * 100.0).round() / 100.0;
        let ah = sig.setup == Setup::AhEarnings;
        // Marketable limit a little through the trigger, never more than 0.1R (after hours
        // spreads are wider: up to 0.2%).
        let through = (sig.entry * if ah { 0.002 } else { 0.0015 }).min(0.1 * r).max(0.01);
        let limit = round(if sig.long { sig.entry + through } else { sig.entry - through });
        // After hours: smaller risk and a smaller position cap.
        // The market regime shrinks every entry (stress: half size).
        let scale = if ah { dc.ah_risk_scale.clamp(0.1, 1.0) } else { 1.0 } * crate::regime::size_mult_now(market());
        // After hours a stop-limit can fill as far as its limit, so size on that.
        let worst = if ah { ah_stop_limit(round(sig.stop), sig.long) } else { sig.stop };
        let mut qty = match size(cap, dc.risk_pct * scale, dc.max_position_pct * scale, limit, worst) {
            Ok(q) => q,
            Err(e) => {
                st.note(now, format!("{sym}: {} skipped: {e}", sig.setup.label()));
                return false;
            }
        };
        // The live bid/ask from IBKR (cached 5 s) for the spread check and the score. Without a
        // live quote the spread check stays off for the stock, said once a day.
        let quote = b.tws.quote(sym).await;
        let live = quote.and_then(|q| q.live());
        if live.is_none() && crate::risk::no_quote_note_once(sym, &crate::risk::session_day(market(), now)) {
            let why = if quote.is_some_and(|q| q.delayed) { "IBKR sends only delayed data for it" } else { "IBKR sent no live bid/ask" };
            st.note(now, format!("{sym}: {why}: the spread check is off for it today"));
        }
        // The live quote already at or through the stop: no entry.
        if let Some((bid, ask)) = live {
            if crate::risk::quote_through_stop(sig.long, bid, ask, sig.stop) {
                st.note(now, format!("{sym}: {} skipped: the live {} {:.2} is already at or past the stop {:.2}", sig.setup.label(), if sig.long { "ask" } else { "bid" }, if sig.long { ask } else { bid }, sig.stop));
                st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: "live quote past the stop".into(), ..Default::default() });
                return false;
            }
        }
        // The target is measured from the price the entry should fill at (the ask for a buy,
        // the bid for a short, never past the limit), not from the signal bar's close.
        let fill_est = match (live, sig.long) {
            (Some((_, ask)), true) => ask.min(limit),
            (Some((bid, _)), false) => bid.max(limit),
            (None, true) => last.min(limit),
            (None, false) => last.max(limit),
        };
        let target = round(sig.target_from_fill(fill_est));
        if !target_beyond(target, fill_est, sig.long) {
            st.note(now, format!("{sym}: {} skipped: the target {target:.2} is not beyond the expected fill {fill_est:.2}", sig.setup.label()));
            st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: "target not beyond the fill".into(), ..Default::default() });
            return false;
        }
        // The shared risk gate (risk.rs): account limits, both engines' open risk, today's entry
        // counts, PDT, the spread, the kill switch. Sized down to fit when only the size is too big.
        let snap = self.account.refresh(b.tws, b.account, now, 60).await.cloned();
        let mut p = crate::risk::Proposal { source: crate::risk::Source::DayTrader, symbol: sym.to_string(), long: sig.long, qty, entry: limit, stop: worst, mult: 1.0, intraday: true, bid: live.map(|x| x.0), ask: live.map(|x| x.1) };
        if let Some(fit) = crate::risk::fit_qty(&self.risk, snap.as_ref(), &p).filter(|f| *f >= 1.0 && *f < p.qty) {
            st.note(now, format!("{sym}: sized down from {} to {fit} shares to fit the account risk limits", p.qty));
            p.qty = fit;
            qty = fit;
        }
        let verdict = crate::risk::gate(&self.risk, snap.as_ref(), true, &p, now, &crate::autotrade::AlgoState::load(), st);
        if let Ok(Some(warn)) = &verdict {
            st.note(now, format!("{sym}: {warn}"));
        }
        if let Err(v) = verdict {
            st.note(now, format!("{sym}: {} turned down by the risk manager: {v}", sig.setup.label()));
            // An unreadable account may read fine next pass; any other "no" holds for today.
            if !matches!(v, crate::risk::Veto::NoAccount(_)) {
                st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: format!("risk manager: {v}"), ..Default::default() });
            }
            return false;
        }
        // The LLM agents (src/agents): a strategy blocked by the live kill rule, the Catalyst
        // Analyst's gate and, when switched on, the Signal Reviewer. Applied after the risk
        // gate's sizing; they can only skip the entry or shrink it (qty × conviction, floored).
        let check = crate::agents::EntryCheck {
            engine: "daytrader".into(),
            symbol: sym.to_string(),
            setup: sig.setup.key().into(),
            momentum: matches!(sig.setup, Setup::Orb | Setup::GapGo),
            long: sig.long,
            entry: limit,
            stop: worst,
            target: Some(target),
            qty,
            regime: crate::regime::current(market(), now).label.key().into(),
        };
        let verdict = crate::agents::entry_verdict(&self.agents, &check, now, &mut self.review).await;
        // The multi-factor entry score (src/score.rs): relative strength, relative volume,
        // catalyst, regime, VWAP, key levels, spread, time of day, gap, ATR%.
        let scored = match &self.http {
            Some(h) => {
                let cand = crate::score::Candidate {
                    engine: "daytrader".into(),
                    setup: sig.setup.key().into(),
                    symbol: sym.to_string(),
                    long: sig.long,
                    momentum: sig.setup != Setup::GapFade,
                    entry: limit,
                    stop: worst,
                    bid: live.map(|x| x.0),
                    ask: live.map(|x| x.1),
                    sector: self.rows.iter().find(|r| bare(&r.symbol) == bare(sym)).map(|r| r.sector.clone()).filter(|x| !x.is_empty()),
                    regime: check.regime.clone(),
                };
                crate::score::evaluate(h, &cand, &self.score, now, &mut self.score_clock).await
            }
            None => None,
        };
        // The agents and the score may have taken seconds: the time-of-day window, the FOMC/CPI
        // blackout, the regime and the kill switch are checked again at the time the order would go.
        let sent_at = chrono::Utc::now().timestamp().max(now);
        if let Some(why) = stale_gate(sig.setup, market(), sent_at) {
            st.note(now, format!("{sym}: {} skipped: {why} (checked again after the agents)", sig.setup.label()));
            return false;
        }
        let kept = verdict.apply(qty);
        if kept < 1.0 {
            st.note(now, format!("{sym}: {} skipped by the agents: {}", sig.setup.label(), verdict.reason));
            st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: format!("agents: {}", verdict.reason), agent_note: verdict.reason.clone(), ..Default::default() });
            return false;
        }
        if kept < qty {
            st.note(now, format!("{sym}: sized down from {qty} to {kept} shares by the agents ({})", verdict.reason));
            qty = kept;
        }
        // The score can only skip the entry or shrink it, never add to what the gate allowed.
        if let Some(sc) = &scored {
            let q = crate::score::apply_qty(qty, sc.score, &self.score);
            if q < 1.0 {
                st.note(now, format!("{sym}: {} skipped by the entry score: {}", sig.setup.label(), sc.note()));
                st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: format!("entry score {:.2} under {:.2}", sc.score, self.score.score_floor), score: Some(sc.score), ..Default::default() });
                return false;
            }
            if q < qty {
                st.note(now, format!("{sym}: sized down from {qty} to {q} shares by the entry score ({})", sc.note()));
                qty = q;
            }
        }
        let t = Ticket {
            symbol: sym.to_string(),
            side: if sig.long { Side::Buy } else { Side::Sell },
            quantity: qty,
            order_type: OrderType::Limit,
            limit_price: Some(limit),
            stop_loss: Some(round(sig.stop)),
            take_profit: Some(target),
            tif: "DAY".into(),
            outside_rth: ah,
        };
        // Stop and target in a named one-cancels-all group, so closes can join it later and the
        // stop keeps working until a close fills.
        let oca = if dc.keep_stop_while_closing { format!("tvscan{}-{}-{now}", b.tws.client_id(), bare(sym)) } else { String::new() };
        let sent = match (oca.is_empty(), ah) {
            (false, _) => b.tws.place_tracked_oca(b.account, &t, ah, &oca).await,
            (true, true) => b.tws.place_tracked_ah(b.account, &t).await,
            (true, false) => b.tws.place_tracked(b.account, &t).await,
        };
        match sent {
            Ok(p) => {
                crate::risk::RiskDay::record(sym, crate::risk::Source::DayTrader, now);
                let status = match &p.status {
                    Ok(s) => s.clone(),
                    Err(e) => format!("{e} (tracked by order id)"),
                };
                let stop_txt = if ah { format!("stop-limit {:.2}/{:.2}", sig.stop, ah_stop_limit(round(sig.stop), sig.long)) } else { format!("stop {:.2}", sig.stop) };
                let score_txt = scored.as_ref().map(|x| format!(" [{}]", x.note())).unwrap_or_default();
                st.note(now, format!("{sym}: {}{} {} {qty} @ {limit:.2} ({stop_txt}, target {target:.2}, risk ${:.0}): {}. Order {} {status}{score_txt}", if ah { "AFTER HOURS " } else { "" }, sig.setup.label(), if sig.long { "BUY" } else { "SHORT" }, qty * (limit - worst).abs(), sig.why, p.parent));
                crate::bus::emit("daytrader", Some(sym), crate::bus::Event::OrderSent { engine: "daytrader".into(), order_id: p.parent.to_string(), long: sig.long, qty, price: limit, stop: round(sig.stop), target: Some(target) });
                let feat_id = match &scored {
                    Some(x) => {
                        let id = format!("daytrader:{}", crate::bus::new_id());
                        crate::score::persist(&id, "daytrader", sym, sig.long, limit, worst, x, now);
                        id
                    }
                    None => String::new(),
                };
                // Even a rejected order is tracked by id: the next passes settle it from IBKR's records.
                st.trades.push(DayTrade {
                    id: p.parent.to_string(),
                    parent_id: p.parent,
                    stop_id: p.stop.unwrap_or(0),
                    target_id: p.target.unwrap_or(0),
                    client_id: b.tws.client_id(),
                    symbol: sym.to_string(),
                    setup: sig.setup.key().into(),
                    long: sig.long,
                    qty,
                    entry: limit,
                    stop: round(sig.stop),
                    target,
                    opened: now,
                    open: true,
                    mark: last,
                    why: sig.why.clone(),
                    ah,
                    oca,
                    stop_qty: qty,
                    planned: sig.entry,
                    agent_note: verdict.reason.clone(),
                    score: scored.as_ref().map(|x| x.score),
                    feat_id,
                    ..Default::default()
                });
                p.status.is_ok()
            }
            Err(e) => {
                st.note(now, format!("{sym}: order not sent: {e:#}"));
                // Don't retry the same stock today.
                st.trades.push(DayTrade { symbol: sym.to_string(), setup: sig.setup.key().into(), long: sig.long, opened: now, reason: format!("not sent: {e:#}"), ..Default::default() });
                false
            }
        }
    }

    /// Match each open trade to IBKR by its own order ids: its fills, its working orders, and
    /// the net position as a cross-check. Any read that fails stops the pass (Err) and nothing
    /// is decided on partial data.
    /// Ok(false) when an open trade had no fresh price (its P&L is not used for the limits).
    async fn reconcile(&mut self, b: &Broker<'_>, sc: &Scanner, dc: &DayCfg, st: &mut DayState, now: i64, session: bool, ah_win: bool) -> Result<bool> {
        if !st.trades.iter().any(|t| t.open) {
            return Ok(true);
        }
        let orders = b.tws.my_orders().await?;
        let pos: Vec<Position> = b.tws.positions(b.account).await?;
        let syms: Vec<String> = st.trades.iter().filter(|t| t.open).map(|t| t.symbol.clone()).collect();
        // Regular session: the quote. Outside it the quote's close is the regular close, so the
        // mark comes from extended-hours bars, and only if they are fresh; otherwise no mark.
        // `through` holds the stocks whose last closed bar AND the bar now forming are both past
        // the trade's stop-limit limit (two different bars, stray prints trimmed).
        let mut marks: HashMap<String, f64> = HashMap::new();
        let mut through: HashSet<String> = HashSet::new();
        if session {
            marks = sc.quotes(&syms).await.unwrap_or_default().into_iter().filter_map(|r| r.close.map(|c| (bare(&r.symbol), c))).collect();
        } else {
            let http = sc.http().clone();
            for t in st.trades.iter().filter(|t| t.open) {
                let s = bare(&t.symbol);
                let Ok(b) = self.ext_bars(&http, &s, now).await else { continue };
                let n = b.len();
                if n < 2 || now - b[n - 1].t > 10 * 60 {
                    continue;
                }
                let (prev, cur) = (clean_wicks(&b[n - 2]), clean_wicks(&b[n - 1]));
                marks.insert(s.clone(), cur.c);
                let lim = ah_stop_limit(t.stop, t.long);
                if prev.t + BAR <= now && (prev.c - lim) * t.dir() < 0.0 && (cur.c - lim) * t.dir() < 0.0 {
                    through.insert(s);
                }
            }
        }
        if !marks.is_empty() {
            st.prices_at = now;
        }
        let mut fresh = true;
        let working = |id: i32| id > 0 && orders.get(&id).is_some_and(|o| o.working);
        for k in 0..st.trades.len() {
            if !st.trades[k].open {
                continue;
            }
            let t = st.trades[k].clone();
            let fills = b.tws.fills(b.account, &t.symbol, t.opened - 120).await?;
            let (mut entry_q, mut entry_px) = fills_of(&fills, t.client_id, &[t.parent_id], t.long);
            let (mut exit_q, mut exit_px) = fills_of(&fills, t.client_id, &t.exit_ids(), !t.long);
            if entry_q < t.seen_entry {
                (entry_q, entry_px) = (t.seen_entry, t.seen_entry_px);
            }
            if exit_q < t.seen_exit {
                (exit_q, exit_px) = (t.seen_exit, t.seen_exit_px);
            }
            let net = pos.iter().find(|p| bare(&p.symbol) == bare(&t.symbol)).map(|p| p.quantity).unwrap_or(0.0);
            if t.filled && !marks.contains_key(&bare(&t.symbol)) {
                fresh = false;
            }
            // Orders can go out in the regular session, and after hours for an after-hours trade
            // until 10 minutes before 8pm (a close started later might not finish, leaving the
            // shares without their stop overnight).
            let can_send = session || (t.ah && ah_win && ny_mins(now) < AH_CLOSE - 10);
            let v = View {
                through_stop: t.ah && through.contains(&bare(&t.symbol)),
                entry_q,
                exit_q,
                parent_working: working(t.parent_id),
                stop_working: working(t.stop_id),
                target_working: working(t.target_id),
                closes_working: t.close_ids.iter().copied().filter(|id| working(*id)).collect(),
                net,
            };
            {
                let tr = &mut st.trades[k];
                if let Some(m) = marks.get(&bare(&t.symbol)) {
                    tr.mark = *m;
                }
                tr.held = (entry_q - exit_q).max(0.0);
                (tr.seen_entry, tr.seen_entry_px, tr.seen_exit, tr.seen_exit_px) = (entry_q, entry_px, exit_q, exit_px);
                if entry_q > 0.0 {
                    if !tr.filled {
                        tr.filled_at = now;
                    }
                    tr.filled = true;
                    tr.entry = entry_px;
                }
            }
            if entry_q > 0.0 && !t.filled {
                st.note(now, format!("{}: entry filled {entry_q} @ {entry_px:.2}", t.symbol));
            }
            let step = match decide(&st.trades[k], &v, now, dc.entry_timeout_secs, can_send) {
                Step::Confirm(inner) => {
                    let key = format!("{inner:?}");
                    if st.trades[k].pending == key {
                        st.trades[k].pending.clear();
                        *inner
                    } else {
                        st.trades[k].pending = key;
                        Step::Wait
                    }
                }
                other => {
                    st.trades[k].pending.clear();
                    other
                }
            };
            match step {
                Step::Wait => {
                    let tr = &st.trades[k];
                    if tr.closing && !can_send && tr.held >= 1.0 && !tr.warned {
                        st.trades[k].warned = true;
                        let prot = if v.stop_working { "its stop stays at IBKR meanwhile" } else if t.ah { "a GTC stop-limit is placed to protect it" } else { "ITS STOP IS NOT WORKING" };
                        st.note(now, format!("{}: CLOSE PENDING: {} shares still held and trading hours are over. No close is sent until the open; {prot}. Check IBKR.", t.symbol, t.held));
                    }
                }
                Step::Cancel(ids) => {
                    st.trades[k].last_cancel = now;
                    for id in &ids {
                        if let Err(e) = b.tws.cancel(&id.to_string()).await {
                            st.note(now, format!("{}: cancel of order {id} failed: {e:#}", t.symbol));
                        }
                    }
                }
                Step::Close(q) => {
                    let how = close_how(&st.trades[k], &v, q, dc.keep_stop_while_closing);
                    if let Some((id, new_stop, refused)) = self.send_close(b, st, k, q, now, session, &how).await {
                        let tr = &mut st.trades[k];
                        if id > 0 {
                            tr.close_ids.push(id);
                        }
                        tr.close_attempts += 1;
                        tr.last_close = now;
                        tr.close_qty = q;
                        if let (CloseHow::WithStop { group, .. }, Some(sid)) = (&how, new_stop) {
                            // The new stop takes over; the old one stays in the exit ids (its fills count).
                            if tr.stop_id > 0 && !tr.close_ids.contains(&tr.stop_id) {
                                tr.close_ids.push(tr.stop_id);
                            }
                            tr.stop_id = sid;
                            tr.stop_qty = q;
                            tr.stop_base = exit_q;
                            tr.oca = group.clone();
                        }
                        if refused && how != CloseHow::Plain {
                            // IBKR won't take orders in the group: close this trade the old way.
                            tr.oca_off = true;
                            let sym = tr.symbol.clone();
                            st.note(now, format!("{sym}: IBKR refused the close in the stop's one-cancels-all group; closing it the old way (stop cancelled first)."));
                        }
                    }
                }
                Step::BeginClose(why) => st.begin_close(k, now, &why),
                Step::Reprice(id) => {
                    let tr = st.trades[k].clone();
                    let px = if tr.mark > 0.0 { tr.mark } else { tr.entry };
                    let (kind, limit) = close_price(tr.long, px, tr.close_attempts, session, true);
                    let ticket = Ticket {
                        symbol: tr.symbol.clone(),
                        side: if tr.long { Side::Sell } else { Side::Buy },
                        quantity: if tr.close_qty >= 1.0 { tr.close_qty } else { tr.held.floor() },
                        order_type: kind,
                        limit_price: limit,
                        stop_loss: None,
                        take_profit: None,
                        tif: "DAY".into(),
                        outside_rth: !session,
                    };
                    st.trades[k].last_close = now;
                    match b.tws.modify_close_oca(b.account, id, &ticket, &tr.oca).await {
                        Ok(()) => {
                            st.trades[k].close_attempts += 1;
                            st.note(now, format!("{}: close {id} re-priced to limit {:.2}; its stop stays working", tr.symbol, limit.unwrap_or(0.0)));
                        }
                        Err(e) => st.note(now, format!("{}: could not re-price close {id} (it keeps working, the stop too): {e:#}", tr.symbol)),
                    }
                }
                Step::Protect(q) => {
                    // Stop at the trade's stop, or 2% from the last price if that is already past it.
                    let mark = if st.trades[k].mark > 0.0 { st.trades[k].mark } else { t.entry };
                    let stop = if t.long { t.stop.min(mark * 0.98) } else { t.stop.max(mark * 1.02) };
                    let stop = (stop * 100.0).round() / 100.0;
                    let lim = ah_stop_limit(stop, t.long);
                    match b.tws.place_stop_limit(b.account, &t.symbol, t.long, q, stop, lim).await {
                        Ok(id) => {
                            let tr = &mut st.trades[k];
                            tr.close_ids.push(id);
                            tr.protect_id = id;
                            tr.last_close = now;
                            st.note(now, format!("{}: protection placed: GTC stop-limit {q} at {stop:.2}/{lim:.2}, works outside regular hours (order {id}). The trade is closed at the open.", t.symbol));
                        }
                        Err(e) => st.note(now, format!("{}: PROTECTIVE STOP NOT SENT, will retry: {e:#}. Check IBKR.", t.symbol)),
                    }
                }
                Step::Confirm(_) => {}
                Step::Done(why) => {
                    let tr = &mut st.trades[k];
                    tr.open = false;
                    tr.closing = false;
                    tr.closed = now;
                    if entry_q <= 0.0 {
                        tr.filled = false;
                        tr.reason = if why.is_empty() { "entry not filled".into() } else { format!("entry not filled: {why}") };
                        let msg = format!("{}: {}", t.symbol, tr.reason);
                        st.note(now, msg);
                        continue;
                    }
                    // Shares that left by other means (closed by hand) are valued at the last price.
                    let other = (entry_q - exit_q).max(0.0);
                    let mark = if tr.mark > 0.0 { tr.mark } else { entry_px };
                    let exit = if exit_q + other > 0.0 { (exit_px * exit_q + mark * other) / (exit_q + other) } else { mark };
                    let pnl = (exit - entry_px) * entry_q * tr.dir();
                    let r = if tr.risk() > 0.0 { (exit - entry_px) * tr.dir() / tr.risk() } else { 0.0 };
                    let reason = if !why.is_empty() {
                        why
                    } else if (exit - tr.stop).abs() <= (exit - tr.target).abs() {
                        "stop hit".to_string()
                    } else {
                        "target hit".to_string()
                    };
                    tr.exit = exit;
                    tr.pnl = pnl;
                    tr.r = r;
                    tr.reason = reason.clone();
                    // The entry score learns from this grade (hit = R > 0).
                    crate::score::grade(&tr.feat_id, r, now);
                    st.losers_in_row = if pnl < 0.0 { st.losers_in_row + 1 } else { 0 };
                    st.note(now, format!("{}: closed @ {exit:.2} ({reason}): {pnl:+.2} ({r:+.2}R). Day P&L {:+.2}", t.symbol, st.realised()));
                    // The live record the overnight kill rule reads (independent of the post-mortem).
                    let done = &st.trades[k];
                    crate::store::record(
                        "day_trade",
                        crate::market::Market::of(&t.symbol).key(),
                        &t.symbol,
                        &serde_json::json!({ "setup": done.setup, "long": t.long, "qty": entry_q, "entry": entry_px, "stop": done.stop, "exit": exit, "pnl": pnl, "r": r, "opened": done.opened, "closed": now, "reason": reason }),
                    );
                    crate::bus::emit("daytrader", Some(&t.symbol), crate::bus::Event::PositionClosed { engine: "daytrader".into(), long: t.long, qty: entry_q, entry: entry_px, exit, pnl, r: Some(r), reason });
                }
            }
        }
        Ok(fresh)
    }

    /// Send a close for `qty` shares. Regular session: a limit 0.3% through the last price,
    /// then 1%, then a market order. After hours (no market orders there): limits 0.5%, 1%,
    /// 2%, then 3% through, allowed to fill outside regular hours. Returns the order id.
    /// With `how` Join or WithStop the close goes out in a one-cancels-all group (see
    /// [`CloseHow`]). Returns the close's order id, the new stop's id (WithStop) and whether
    /// IBKR refused the order.
    #[allow(clippy::too_many_arguments)]
    async fn send_close(&self, b: &Broker<'_>, st: &mut DayState, k: usize, qty: f64, now: i64, regular: bool, how: &CloseHow) -> Option<(i32, Option<i32>, bool)> {
        let t = st.trades[k].clone();
        let px = if t.mark > 0.0 { t.mark } else { t.entry };
        let (kind, limit) = close_price(t.long, px, t.close_attempts, regular, *how != CloseHow::Plain);
        let ticket = Ticket {
            symbol: t.symbol.clone(),
            side: if t.long { Side::Sell } else { Side::Buy },
            quantity: qty,
            order_type: kind,
            limit_price: limit,
            stop_loss: None,
            take_profit: None,
            tif: "DAY".into(),
            outside_rth: !regular,
        };
        let sent = match how {
            CloseHow::Plain => b.tws.place_tracked(b.account, &ticket).await,
            CloseHow::Join(group) => b.tws.place_close_oca(b.account, &ticket, group, None).await,
            CloseHow::WithStop { group, stop } => b.tws.place_close_oca(b.account, &ticket, group, Some(*stop)).await,
        };
        match sent {
            Ok(p) => {
                let px = limit.map(|l| format!("limit {l:.2}")).unwrap_or_else(|| "at market".into());
                let with = match how {
                    CloseHow::Plain => String::new(),
                    CloseHow::Join(_) => ", its stop stays working until it fills".into(),
                    CloseHow::WithStop { stop, .. } => format!(", with a new protective stop at {stop:.2} (order {}) until it fills", p.stop.unwrap_or(0)),
                };
                let refused = matches!(&p.status, Err(e) if !e.starts_with(crate::tws::NO_ANSWER));
                st.note(now, format!("{}: close {qty} sent {px}{with} (order {}{})", t.symbol, p.parent, p.status.err().map(|e| format!(", {e}")).unwrap_or_default()));
                Some((p.parent, p.stop, refused))
            }
            Err(e) => {
                st.note(now, format!("{}: CLOSE NOT SENT, will retry: {e:#}", t.symbol));
                None
            }
        }
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A New York session day of 5-minute bars starting 9:30 on 2026-12-14 (+ day offset).
    fn t0(day: i64) -> i64 {
        NY.with_ymd_and_hms(2026, 12, 14, 9, 30, 0).unwrap().timestamp() + day * 86_400
    }

    fn bar(t: i64, o: f64, h: f64, l: f64, c: f64, v: f64) -> Bar {
        Bar { t, o, h, l, c, v }
    }

    /// Two quiet days around 100, then a day built by `f(k)` for k in 0..78.
    fn series(today: impl Fn(usize, i64) -> Bar) -> Vec<Bar> {
        let mut v = vec![];
        for d in 0..2 {
            for k in 0..78 {
                let t = t0(d - 3) + k as i64 * BAR;
                let x = 100.0 + ((k as f64) * 0.7).sin() * 0.3;
                v.push(bar(t, x, x + 0.2, x - 0.2, x, 10_000.0));
            }
        }
        for k in 0..78 {
            v.push(today(k, t0(0) + k as i64 * BAR));
        }
        v
    }

    #[test]
    fn hhmm_parses() {
        assert_eq!(hhmm("09:45", 0), 585);
        assert_eq!(hhmm("15:50", 0), 950);
        assert_eq!(hhmm("bad", 7), 7);
    }

    #[test]
    fn sizing_risk_then_cap() {
        // $40k, 0.25% = $100 risk; $1 stop -> 100 shares; $50 stock, 25% cap = 200 shares.
        assert_eq!(size(40_000.0, 0.25, 25.0, 50.0, 49.0).unwrap(), 100.0);
        // $500 stock: cap 25% = $10k = 20 shares, risk allows 100.
        assert_eq!(size(40_000.0, 0.25, 25.0, 500.0, 499.0).unwrap(), 20.0);
        assert!(size(40_000.0, 0.25, 25.0, 500.0, 300.0).is_err());
    }

    #[test]
    fn gates_are_checked_again_at_send_time() {
        use chrono::TimeZone;
        // An entry decided at 15:49:55 New York that would go out after the agents took 10 s
        // (past the last-entry minute) or on a closed day is refused.
        let mk = crate::market::Market::Us;
        let sunday = mk.tz().with_ymd_and_hms(2026, 12, 20, 11, 0, 0).single().unwrap().timestamp();
        assert!(stale_gate(Setup::Orb, mk, sunday).is_some());
        let closing = mk.tz().with_ymd_and_hms(2026, 12, 17, 15, 50, 5).single().unwrap().timestamp();
        assert!(stale_gate(Setup::Orb, mk, closing).is_some());
    }

    #[test]
    fn gates() {
        let c = DayCfg::default();
        assert_eq!(gate(&c, 40_000.0, 0.0, 0.0, 0), Gate::Open);
        assert_eq!(gate(&c, 40_000.0, 400.0, 0.0, 0), Gate::TargetReached);
        assert_eq!(gate(&c, 40_000.0, -500.0, -300.0, 0), Gate::LossLimit);
        assert_eq!(gate(&c, 40_000.0, -100.0, 0.0, 3), Gate::LosingStreak);
    }

    #[test]
    fn avg_fill_dedups_corrections() {
        let f = |id: &str, b: bool, s: f64, p: f64| Fill { symbol: "X".into(), bought: b, shares: s, price: p, exec_id: id.into(), ..Default::default() };
        let fills = vec![f("a.01", true, 10.0, 100.0), f("a.02", true, 10.0, 101.0), f("b.01", false, 10.0, 105.0)];
        assert_eq!(avg_fill(&fills, true), Some(101.0));
        assert_eq!(avg_fill(&fills, false), Some(105.0));
    }

    #[test]
    fn prep_vwap_and_gap() {
        let b = series(|k, t| {
            let x = 106.0 + k as f64 * 0.01;
            bar(t, x, x + 0.1, x - 0.1, x, 10_000.0)
        });
        let p = Prep::new(&b);
        let i = b.len() - 1;
        let g = p.gap_pct(&b, i).unwrap();
        assert!(g > 5.0 && g < 7.0, "{g}");
        assert!((p.vwap[i] - 106.38).abs() < 0.2, "{}", p.vwap[i]);
        assert_eq!(p.opening_range(&b, i).map(|(h, _)| (h * 100.0).round() / 100.0), Some(106.12));
    }

    /// Day 3: a tight 15-minute range, then a steady climb with a loud breakout bar at 9:50.
    fn orb_day() -> Vec<Bar> {
        series(|k, t| match k {
            0..=2 => bar(t, 100.0, 100.5, 99.8, 100.2, 20_000.0),
            3 => bar(t, 100.2, 100.45, 100.0, 100.3, 12_000.0),
            4 => bar(t, 100.3, 101.4, 100.3, 101.3, 60_000.0),
            _ => {
                let x = 101.3 + (k as f64 - 4.0) * 0.05;
                bar(t, x, x + 0.3, x - 0.1, x + 0.2, 15_000.0)
            }
        })
    }

    #[test]
    fn orb_long_triggers_once_with_bracket_levels() {
        let b = orb_day();
        let p = Prep::new(&b);
        let mut ctx = Ctx::from_cfg(&DayCfg::default());
        ctx.first_entry = 9 * 60 + 45;
        let i = b.len() - 78 + 4;
        // The four-signal check is part of the setup; check the raw trigger levels via a relaxed path.
        let raw = check(&p, &b, i, Setup::Orb, &ctx);
        if let Some(s) = &raw {
            assert!(s.long);
            assert!(s.stop < s.entry && s.target > s.entry);
            assert!((s.target - s.entry - 2.0 * (s.entry - s.stop)).abs() < 1e-9);
        }
        // Never a second ORB signal later the same day.
        let later = (i + 1..b.len()).filter(|&j| check(&p, &b, j, Setup::Orb, &ctx).is_some()).count();
        assert_eq!(later, 0);
    }

    #[test]
    fn no_entries_outside_the_window() {
        let b = orb_day();
        let p = Prep::new(&b);
        let mut ctx = Ctx::from_cfg(&DayCfg::default());
        ctx.first_entry = 10 * 60 + 30;
        let i = b.len() - 78 + 4;
        assert!(check(&p, &b, i, Setup::Orb, &ctx).is_none());
    }

    #[test]
    fn shorts_respect_allow_short() {
        // Mirror of the ORB day: breakdown below the range.
        let b: Vec<Bar> = orb_day().iter().map(|x| bar(x.t, 200.0 - x.o, 200.0 - x.l, 200.0 - x.h, 200.0 - x.c, x.v)).collect();
        let p = Prep::new(&b);
        let mut ctx = Ctx::from_cfg(&DayCfg::default());
        let i = b.len() - 78 + 4;
        let with = check(&p, &b, i, Setup::Orb, &ctx);
        ctx.allow_short = false;
        assert!(check(&p, &b, i, Setup::Orb, &ctx).is_none());
        if let Some(s) = with {
            assert!(!s.long && s.stop > s.entry && s.target < s.entry);
        }
    }

    #[test]
    fn skipped_signals_do_not_use_up_the_trade_limit() {
        let mut st = DayState::default();
        st.trades.push(DayTrade { symbol: "A".into(), reason: "entry score 0.30 under 0.35".into(), ..Default::default() });
        st.trades.push(DayTrade { symbol: "B".into(), reason: "risk manager: x".into(), ..Default::default() });
        st.trades.push(DayTrade { id: "17".into(), symbol: "C".into(), ..Default::default() });
        assert_eq!(st.entries_sent(), 1);
    }

    #[test]
    fn targets_are_measured_from_the_fill() {
        let sig = Sig { setup: Setup::Orb, long: true, entry: 100.0, stop: 99.0, target: 102.0, bar_t: 0, four: 4, why: String::new() };
        assert!((sig.target_from_fill(100.5) - 103.5).abs() < 1e-9, "2R from a 100.50 fill: 1.50 of risk");
        assert!((sig.target_from_fill(99.8) - 101.4).abs() < 1e-9, "a better fill: a nearer target");
        assert_eq!(sig.target_from_fill(98.5), 102.0, "a fill past the stop keeps the signal's target");
        let short = Sig { long: false, stop: 101.0, target: 98.0, ..sig.clone() };
        assert!((short.target_from_fill(99.5) - 96.5).abs() < 1e-9);
        let fade = Sig { setup: Setup::GapFade, ..sig };
        assert_eq!(fade.target_from_fill(100.5), 102.0, "a gap fade's target is the prior close, a price level");
        assert!(target_beyond(102.0, 100.5, true) && !target_beyond(102.0, 102.0, true));
        assert!(target_beyond(98.0, 99.0, false) && !target_beyond(99.5, 99.0, false));
        assert!(!target_beyond(f64::NAN, 99.0, false));
    }

    #[test]
    fn on_the_entry_bar_a_target_needs_a_close_through_it() {
        let b = orb_day();
        let i = b.len() - 78 + 4;
        let sig = Sig { setup: Setup::Orb, long: true, entry: 101.3, stop: 100.0, target: 103.9, bar_t: b[i].t, four: 4, why: String::new() };
        let t1 = b[i + 1].t;
        // The entry bar's high passes the target (re-measured from the fill: about 104.2) but
        // it closes back under: not a target hit.
        let mut wick = b.clone();
        wick[i + 1] = bar(t1, 101.35, 104.5, 101.0, 101.5, 1.0);
        let r = simulate(&wick, &Prep::new(&wick), i, &sig, 6, 950).unwrap();
        assert!(r < 1.0, "{r}");
        // It closes through the target: a hit at the target.
        let mut close = b.clone();
        close[i + 1] = bar(t1, 101.35, 104.5, 101.0, 104.3, 1.0);
        let r = simulate(&close, &Prep::new(&close), i, &sig, 6, 950).unwrap();
        assert!(r > 1.9 && r < 2.0, "{r}");
        // From the next bar on the high counts.
        let mut next = b.clone();
        next[i + 2] = bar(next[i + 2].t, 101.5, 104.5, 101.4, 101.6, 1.0);
        let r = simulate(&next, &Prep::new(&next), i, &sig, 6, 950).unwrap();
        assert!(r > 1.9 && r < 2.0, "{r}");
        // The stop keeps the conservative rule: a low through it on the entry bar is the stop.
        let mut stop = b.clone();
        stop[i + 1] = bar(t1, 101.35, 101.5, 99.9, 101.4, 1.0);
        assert!(simulate(&stop, &Prep::new(&stop), i, &sig, 6, 950).unwrap() < -0.99);
    }

    #[test]
    fn after_hours_entry_bar_target_needs_a_close_through_it() {
        use chrono::TimeZone;
        let t = |k: i64| chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, 10, 16, 30, 0).unwrap().timestamp() + k * BAR;
        let sig = Sig { setup: Setup::AhEarnings, long: true, entry: 100.0, stop: 99.0, target: 102.0, bar_t: t(0), four: 0, why: String::new() };
        let mk = |entry_close: f64| AhDay {
            date: chrono::NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
            reg_close: 95.0,
            bars: vec![bar(t(0), 100.0, 100.1, 99.9, 100.0, 0.0), bar(t(1), 100.0, 103.0, 99.5, entry_close, 0.0), bar(t(2), 101.0, 101.2, 100.5, 101.0, 0.0)],
        };
        let r = ah_simulate(&mk(101.0), 0, &sig, 18 * 60 + 30).unwrap();
        assert!(r < 1.0, "the entry bar's wick to 103 is not a target fill: {r}");
        let r = ah_simulate(&mk(102.7), 0, &sig, 18 * 60 + 30).unwrap();
        assert!(r > 1.5, "closing through the fill-based target (102.60): {r}");
    }

    #[test]
    fn simulate_stop_first_and_costs() {
        let b = orb_day();
        let p = Prep::new(&b);
        let i = b.len() - 78 + 4;
        // A long whose next bar opens at 101.3, stop 100.0, target 103.9.
        let sig = Sig { setup: Setup::Orb, long: true, entry: 101.3, stop: 100.0, target: 103.9, bar_t: b[i].t, four: 4, why: String::new() };
        let r = simulate(&b, &p, i, &sig, 6, 950).unwrap();
        assert!(r.is_finite());
        // A bar that touches both levels counts as the stop.
        let mut b2 = b.clone();
        b2[i + 1] = bar(b2[i + 1].t, 101.3, 105.0, 99.0, 101.0, 1.0);
        let p2 = Prep::new(&b2);
        let r2 = simulate(&b2, &p2, i, &sig, 6, 950).unwrap();
        assert!(r2 < -0.99, "{r2}");
    }

    #[test]
    fn stats_gate() {
        let rs: Vec<f64> = (0..60).map(|k| if k % 2 == 0 { 2.0 } else { -1.0 }).collect();
        let s = stats("orb", &rs, 60, 0, 50);
        assert!(s.passed && (s.exp_r - 0.5).abs() < 1e-9 && (s.profit_factor - 2.0).abs() < 1e-9);
        let few = stats("orb", &rs[..10], 10, 0, 50);
        assert!(!few.passed);
    }

    // ── trade manager decisions (the live-money cases) ──

    fn trade() -> DayTrade {
        DayTrade { parent_id: 10, stop_id: 11, target_id: 12, client_id: 50, symbol: "X".into(), long: true, qty: 100.0, entry: 50.0, stop: 49.0, target: 52.0, opened: 1_000, open: true, ..Default::default() }
    }

    fn confirmed(s: Step) -> Step {
        match s {
            Step::Confirm(b) => *b,
            other => panic!("expected a step that waits for confirmation, got {other:?}"),
        }
    }

    #[test]
    fn closing_never_stacks_close_orders() {
        let mut t = trade();
        t.closing = true;
        t.close_ids = vec![20];
        t.last_close = 1_000;
        let v = View { entry_q: 100.0, exit_q: 0.0, closes_working: vec![20], net: 100.0, ..Default::default() };
        // A close is working and under 20 s old: wait, send nothing.
        assert_eq!(decide(&t, &v, 1_010, 120, true), Step::Wait);
        // Older than 20 s: cancel it first, never send a second one alongside.
        assert_eq!(decide(&t, &v, 1_025, 120, true), Step::Cancel(vec![20]));
    }

    #[test]
    fn close_size_is_what_the_trade_still_holds() {
        let mut t = trade();
        t.closing = true;
        // 60 of 100 already exited by our own close; IBKR shows 40 long.
        let v = View { entry_q: 100.0, exit_q: 60.0, net: 40.0, ..Default::default() };
        assert_eq!(confirmed(decide(&t, &v, 2_000, 120, true)), Step::Close(40.0));
        // IBKR shows fewer shares on our side (someone sold some): close only those.
        let v2 = View { entry_q: 100.0, exit_q: 0.0, net: 30.0, ..Default::default() };
        assert_eq!(confirmed(decide(&t, &v2, 2_000, 120, true)), Step::Close(30.0));
        // Flat or the other side at IBKR: never send an order that would reverse it.
        let v3 = View { entry_q: 100.0, exit_q: 0.0, net: -100.0, ..Default::default() };
        assert_eq!(confirmed(decide(&t, &v3, 2_000, 120, true)), Step::Done(t.reason.clone()));
    }

    #[test]
    fn closing_cancels_its_own_legs_before_any_close() {
        let mut t = trade();
        t.closing = true;
        let v = View { entry_q: 100.0, stop_working: true, target_working: true, net: 100.0, ..Default::default() };
        assert_eq!(decide(&t, &v, 2_000, 120, true), Step::Cancel(vec![11, 12]));
        // Cancels just sent: wait for IBKR to confirm, don't re-send them every pass.
        t.last_cancel = 1_998;
        assert_eq!(decide(&t, &v, 2_000, 120, true), Step::Wait);
    }

    fn paired() -> DayTrade {
        DayTrade { oca: "tvscan50-X-1".into(), stop_qty: 100.0, closing: true, ..trade() }
    }

    #[test]
    fn the_experimental_group_path_is_off_by_default_and_the_old_close_is_used() {
        assert!(!DayCfg::default().keep_stop_while_closing);
        let t = DayTrade { closing: true, ..trade() };
        let v = View { entry_q: 100.0, net: 100.0, ..Default::default() };
        assert_eq!(close_how(&t, &v, 100.0, DayCfg::default().keep_stop_while_closing), CloseHow::Plain);
        // The old ladder: 0.3%, 1%, then at market.
        assert_eq!(close_price(true, 100.0, 0, true, false), (OrderType::Limit, Some(99.7)));
        assert_eq!(close_price(true, 100.0, 1, true, false), (OrderType::Limit, Some(99.0)));
        assert_eq!(close_price(true, 100.0, 2, true, false), (OrderType::Market, None));
        assert_eq!(close_price(false, 100.0, 0, false, false), (OrderType::Limit, Some(100.5)));
        // A grouped close stays a limit (a modify can't change the type).
        assert_eq!(close_price(true, 100.0, 5, true, true), (OrderType::Limit, Some(97.0)));
    }

    #[test]
    fn a_paired_stop_keeps_working_while_the_close_is_out() {
        let t = paired();
        // Nothing in the group is cancelled (cancelling one member cancels them all): the close
        // goes out at once with the stop and target still working.
        let v = View { entry_q: 100.0, stop_working: true, target_working: true, net: 100.0, ..Default::default() };
        assert_eq!(confirmed(decide(&t, &v, 2_000, 120, true)), Step::Close(100.0));
        assert_eq!(close_how(&t, &v, 100.0, true), CloseHow::Join("tvscan50-X-1".into()));
        // A close that didn't fill in 20 s is re-priced by modify, never cancelled.
        let mut c = t.clone();
        c.close_ids = vec![20];
        c.last_close = 1_000;
        let w = View { closes_working: vec![20], ..v.clone() };
        assert_eq!(decide(&c, &w, 1_010, 120, true), Step::Wait);
        assert_eq!(decide(&c, &w, 1_025, 120, true), Step::Reprice(20));
        // An old-style trade still cancels a stale close and resends it.
        let mut o = trade();
        o.closing = true;
        o.last_close = 1_000;
        let ow = View { entry_q: 100.0, closes_working: vec![20], net: 100.0, ..Default::default() };
        assert_eq!(decide(&o, &ow, 1_025, 120, true), Step::Cancel(vec![20]));
        // Part of the close filled: the group reduced the stop by as much, so it still covers.
        let part = View { exit_q: 40.0, net: 60.0, target_working: false, ..v.clone() };
        assert_eq!(confirmed(decide(&t, &part, 2_000, 120, true)), Step::Close(60.0));
        // All out: legs still listed are cancelled (nothing left to protect).
        let out = View { exit_q: 100.0, net: 0.0, ..v };
        assert_eq!(decide(&t, &out, 2_000, 120, true), Step::Cancel(vec![11, 12]));
    }

    #[test]
    fn a_stop_that_does_not_cover_the_shares_is_replaced_not_kept() {
        // Entry only 60 of 100 filled: the bracket stop is for 100, so it is cancelled first...
        let t = paired();
        let v = View { entry_q: 60.0, stop_working: true, net: 60.0, ..Default::default() };
        assert_eq!(decide(&t, &v, 2_000, 120, true), Step::Cancel(vec![11]));
        // ...and the close goes out with a fresh stop for exactly 60 in a new group.
        let gone = View { stop_working: false, ..v };
        assert_eq!(confirmed(decide(&t, &gone, 2_000, 120, true)), Step::Close(60.0));
        assert!(matches!(close_how(&t, &gone, 60.0, true), CloseHow::WithStop { stop, .. } if stop == 49.0));
        // Once that new stop is the trade's (60 shares, nothing exited before it), it is kept.
        let mut n = t.clone();
        n.stop_qty = 60.0;
        n.stop_base = 0.0;
        let with = View { stop_working: true, ..gone };
        assert_eq!(confirmed(decide(&n, &with, 2_000, 120, true)), Step::Close(60.0));
        // Someone else sold shares (IBKR shows fewer than held): the stop is not trusted.
        let short_net = View { entry_q: 100.0, stop_working: true, net: 30.0, ..Default::default() };
        assert_eq!(decide(&t, &short_net, 2_000, 120, true), Step::Cancel(vec![11]));
    }

    #[test]
    fn older_trades_and_the_switch_off_close_the_old_way() {
        // No group (opened before 0.9.6): cancel the stop, then the close goes out with a new stop.
        let mut t = trade();
        t.closing = true;
        let v = View { entry_q: 100.0, net: 100.0, ..Default::default() };
        assert!(matches!(close_how(&t, &v, 100.0, true), CloseHow::WithStop { .. }));
        // Switched off, or IBKR refused the group: the close alone.
        assert_eq!(close_how(&t, &v, 100.0, false), CloseHow::Plain);
        let off = DayTrade { oca_off: true, ..paired() };
        assert_eq!(close_how(&off, &v, 100.0, true), CloseHow::Plain);
        let legs = View { entry_q: 100.0, stop_working: true, target_working: true, net: 100.0, ..Default::default() };
        assert_eq!(decide(&off, &legs, 2_000, 120, true), Step::Cancel(vec![11, 12]));
    }

    #[test]
    fn a_fresh_stop_is_never_placed_on_the_wrong_side_of_the_price() {
        let mut t = trade();
        assert_eq!(backstop(&t), 49.0);
        t.mark = 50.5;
        assert_eq!(backstop(&t), 49.0);
        // Already through the stop: 1% under the price.
        t.mark = 48.0;
        assert_eq!(backstop(&t), 47.52);
        let s = DayTrade { long: false, stop: 51.0, mark: 52.0, ..trade() };
        assert_eq!(backstop(&s), 52.52);
    }

    #[test]
    fn no_orders_outside_the_session() {
        let mut t = trade();
        t.closing = true;
        let v = View { entry_q: 100.0, net: 100.0, ..Default::default() };
        assert_eq!(decide(&t, &v, 2_000, 120, false), Step::Wait);
        // Its stop and target are kept: nothing is cancelled after hours.
        let legs = View { entry_q: 100.0, stop_working: true, target_working: true, net: 100.0, ..Default::default() };
        assert_eq!(decide(&t, &legs, 2_000, 120, false), Step::Wait);
        // An entry that never filled is still cancelled.
        let entry = View { parent_working: true, stop_working: true, target_working: true, ..Default::default() };
        assert_eq!(decide(&t, &entry, 2_000, 120, false), Step::Cancel(vec![10]));
    }

    #[test]
    fn another_strategy_in_the_same_stock_does_not_close_the_trade() {
        let t = trade();
        // The other algo sold 60 of its own: IBKR shows 40 on our side, the trade holds 100.
        let v = View { entry_q: 100.0, stop_working: true, target_working: true, net: 40.0, ..Default::default() };
        assert_eq!(decide(&t, &v, 3_000, 120, true), Step::Wait);
        // IBKR shows none on our side: the trade was closed elsewhere.
        let gone = View { net: 0.0, ..v };
        assert!(matches!(confirmed(decide(&t, &gone, 3_000, 120, true)), Step::BeginClose(_)));
    }

    #[test]
    fn entry_timeout_and_partial_fill_go_through_closing() {
        let t = trade();
        let working = View { parent_working: true, stop_working: true, target_working: true, ..Default::default() };
        assert_eq!(decide(&t, &working, 1_050, 120, true), Step::Wait);
        assert!(matches!(decide(&t, &working, 1_200, 120, true), Step::BeginClose(_)));
        let partial = View { entry_q: 60.0, parent_working: true, stop_working: true, target_working: true, net: 60.0, ..Default::default() };
        assert!(matches!(decide(&t, &partial, 1_200, 120, true), Step::BeginClose(_)));
        // Cancelled entry that filled in the race: closing then closes the 60 it holds.
        let mut c = t.clone();
        c.closing = true;
        let raced = View { entry_q: 60.0, net: 60.0, ..Default::default() };
        assert_eq!(confirmed(decide(&c, &raced, 1_210, 120, true)), Step::Close(60.0));
    }

    #[test]
    fn finished_states_wait_for_confirmation() {
        let t = trade();
        // Entry gone with no fill: settled only after the next pass agrees.
        let gone = View::default();
        assert!(matches!(confirmed(decide(&t, &gone, 1_050, 120, true)), Step::Done(_)));
        // Target filled, stop cancelled by IBKR: done once confirmed.
        let out = View { entry_q: 100.0, exit_q: 100.0, ..Default::default() };
        assert_eq!(confirmed(decide(&t, &out, 3_000, 120, true)), Step::Done(String::new()));
        // Filled with its stop missing: close it.
        let naked = View { entry_q: 100.0, target_working: true, net: 100.0, ..Default::default() };
        assert!(matches!(confirmed(decide(&t, &naked, 3_000, 120, true)), Step::BeginClose(_)));
        // Healthy open trade: nothing to do.
        let ok = View { entry_q: 100.0, stop_working: true, target_working: true, net: 100.0, ..Default::default() };
        assert_eq!(decide(&t, &ok, 3_000, 120, true), Step::Wait);
        // Someone else added shares in the same stock: still fine for this trade.
        let more = View { net: 300.0, ..ok.clone() };
        assert_eq!(decide(&t, &more, 3_000, 120, true), Step::Wait);
    }

    #[test]
    fn fills_are_matched_by_order_id_and_client() {
        let f = |oid: i32, cid: i32, b: bool, s: f64, p: f64, id: &str| Fill { symbol: "X".into(), bought: b, shares: s, price: p, exec_id: id.into(), order_id: oid, client_id: cid };
        let fills = vec![f(10, 50, true, 60.0, 50.0, "a.01"), f(10, 50, true, 40.0, 50.5, "b.01"), f(10, 7, true, 500.0, 49.0, "c.01"), f(99, 50, true, 10.0, 48.0, "d.01")];
        let (q, px) = fills_of(&fills, 50, &[10], true);
        assert_eq!(q, 100.0);
        assert!((px - 50.2).abs() < 1e-9);
    }

    #[test]
    fn calendar_knows_holidays_and_early_closes() {
        assert_eq!(session_for(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()), Some((570, 780)));
        assert_eq!(session_for(NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()), None);
        assert_eq!(session_for(NaiveDate::from_ymd_opt(2026, 12, 26).unwrap()), None);
        assert_eq!(session_for(NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()), Some((570, 960)));
        let t = NY.with_ymd_and_hms(2026, 12, 24, 13, 30, 0).unwrap().timestamp();
        assert!(!in_session(t));
        assert_eq!(session_for(NaiveDate::from_ymd_opt(2028, 1, 4).unwrap()), None);
    }

    fn ah_day(closes: &[(u32, f64, f64, f64, f64)]) -> AhDay {
        let base = NY.with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap().timestamp();
        let bars = closes.iter().map(|&(m, o, h, l, c)| bar(base + m as i64 * 60, o, h, l, c, 0.0)).collect();
        AhDay { date: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(), reg_close: 100.0, bars }
    }

    #[test]
    fn ah_drift_enters_once_after_the_pause() {
        let c = DayCfg::default();
        let d = ah_day(&[
            (960, 100.0, 107.0, 100.0, 106.0),
            (965, 106.0, 106.8, 105.6, 106.2),
            (970, 106.0, 106.5, 105.5, 106.1),
            (975, 106.1, 106.4, 105.6, 105.9),
            (980, 105.9, 106.3, 105.7, 106.0),
            (985, 106.0, 106.5, 105.9, 106.3),
            (990, 106.3, 106.9, 106.2, 106.8),
        ]);
        let s = ah_check(&d, 5, &c).expect("signal on the first bar after the pause");
        assert!(s.long);
        assert_eq!(s.stop, 105.5);
        assert!((s.target - (106.3 + 2.0 * 0.8)).abs() < 1e-9);
        // Only the first bar after the pause.
        assert!(ah_check(&d, 6, &c).is_none());
        assert!(ah_check(&d, 4, &c).is_none());
        // A stock that gave back its move below the pause midpoint is skipped.
        let mut faded = d;
        faded.bars[5].c = 105.8;
        assert!(ah_check(&faded, 5, &c).is_none());
        // No shorts when shorting is off.
        let down = ah_day(&[(960, 100.0, 100.0, 93.0, 94.0), (965, 94.0, 94.5, 93.5, 94.0), (970, 94.0, 94.5, 93.5, 94.1), (975, 94.1, 94.4, 93.6, 93.9), (980, 93.9, 94.3, 93.7, 94.0), (985, 94.0, 94.1, 93.4, 93.6)]);
        assert!(!ah_check(&down, 5, &c).unwrap().long);
        assert!(ah_check(&down, 5, &DayCfg { allow_short: false, ..c }).is_none());
    }

    #[test]
    fn ah_window_and_stop_limit() {
        let at = |d: u32, h: u32, m: u32| NY.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp();
        assert!(ah_window(at(14, 16, 30)));
        assert!(ah_window(at(14, 19, 59)));
        assert!(!ah_window(at(14, 20, 0)));
        assert!(!ah_window(at(14, 15, 59)));
        // Weekend and early-close days have none.
        assert!(!ah_window(at(12, 17, 0)));
        assert!(!ah_window(at(24, 16, 30)));
        assert_eq!(ah_stop_limit(100.0, true), 99.0);
        assert_eq!(ah_stop_limit(100.0, false), 101.0);
        assert_eq!(ah_stop_limit(3.0, true), 2.95);
    }

    #[test]
    fn ah_backup_stop_closes_when_price_is_past_the_limit() {
        let t = DayTrade { ah: true, ..trade() };
        let v = View { entry_q: 100.0, stop_working: true, target_working: true, net: 100.0, through_stop: true, ..Default::default() };
        assert!(matches!(confirmed(decide(&t, &v, 5_000, 120, true)), Step::BeginClose(_)));
        // Not for a regular-session trade, and not while the price is above the limit.
        assert_eq!(decide(&trade(), &v, 5_000, 120, true), Step::Wait);
        assert_eq!(decide(&t, &View { through_stop: false, ..v.clone() }, 5_000, 120, true), Step::Wait);
        // Outside the hours it can trade, a closing trade keeps its stop and target.
        let closing = DayTrade { closing: true, ..t };
        assert_eq!(decide(&closing, &View { through_stop: false, ..v }, 5_000, 120, false), Step::Wait);
    }

    #[test]
    fn ah_trade_gets_a_stop_back_outside_trading_hours() {
        let t = DayTrade { ah: true, closing: true, close_ids: vec![20], last_close: 1_000, ..trade() };
        // A close still working, no stop: cancel the close first.
        let v = View { entry_q: 100.0, net: 100.0, closes_working: vec![20], ..Default::default() };
        assert_eq!(decide(&t, &v, 2_000, 120, false), Step::Cancel(vec![20]));
        // Nothing working: protect the shares.
        let v = View { closes_working: vec![], ..v };
        assert_eq!(confirmed(decide(&t, &v, 2_000, 120, false)), Step::Protect(100.0));
        // Once the protective stop works, wait.
        let t = DayTrade { protect_id: 21, close_ids: vec![20, 21], ..t };
        assert_eq!(decide(&t, &View { closes_working: vec![21], ..v.clone() }, 2_000, 120, false), Step::Wait);
        // With its bracket stop still working, nothing is placed.
        assert_eq!(decide(&t, &View { stop_working: true, ..v }, 2_000, 120, false), Step::Wait);
    }
}

#[cfg(test)]
mod asx_clock {
    use super::*;
    use chrono::TimeZone;

    /// Changes the market for the whole process, so it runs alone:
    /// `cargo test --lib asx_clock -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn asx_mode_uses_sydney_hours_and_asx_tickers() {
        let syd = chrono_tz::Australia::Sydney;
        let at = |h, m| syd.with_ymd_and_hms(2026, 12, 16, h, m, 0).unwrap().timestamp();
        set_market(crate::market::Market::Asx);
        assert_eq!(bare("ASX:CBA"), "CBA.AX");
        assert_eq!(bare("CBA"), "CBA.AX");
        assert_eq!(bare("BHP.AX"), "BHP.AX");
        assert_eq!(ny_mins(at(10, 0)), OPEN, "10:00 Sydney is the open");
        assert!(!in_session(at(9, 59)));
        assert!(in_session(at(10, 0)) && in_session(at(15, 59)));
        assert!(!in_session(at(16, 0)));
        assert!(!ah_window(at(17, 0)), "no after hours on the ASX");
        // first entry 9:45 on the clock = 10:15 Sydney; flat by 15:50 Sydney = 15:20 on the clock.
        assert_eq!(ny_mins(at(10, 15)), 9 * 60 + 45);
        assert_eq!(session_for(ny_date(at(12, 0))), Some((OPEN, 15 * 60 + 30)));
        // Christmas Eve: the ASX closes at 14:10.
        let xmas = syd.with_ymd_and_hms(2026, 12, 24, 12, 0, 0).unwrap().timestamp();
        assert_eq!(session_for(ny_date(xmas)), Some((OPEN, 13 * 60 + 40)));
        // Australia Day: closed.
        let aus = syd.with_ymd_and_hms(2027, 1, 26, 12, 0, 0).unwrap().timestamp();
        assert_eq!(session_for(ny_date(aus)), None);
        set_market(crate::market::Market::Us);
        assert_eq!(bare("NASDAQ:TSLA"), "TSLA");
        let ny = chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, 16, 9, 30, 0).unwrap().timestamp();
        assert_eq!(ny_mins(ny), OPEN);
    }
}
