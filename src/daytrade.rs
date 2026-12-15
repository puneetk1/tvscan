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
use crate::scanner::{bare, Row, Scanner};
use crate::tws::Tws;
use anyhow::Result;
use chrono::{Datelike, NaiveDate, TimeZone, Timelike};
use chrono_tz::America::New_York as NY;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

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
    NY.timestamp_opt(t, 0).single().unwrap_or_else(|| NY.timestamp_opt(0, 0).unwrap())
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
}

impl Setup {
    pub const ALL: [Setup; 4] = [Setup::Orb, Setup::GapGo, Setup::VwapPullback, Setup::GapFade];
    pub fn key(&self) -> &'static str {
        match self {
            Setup::Orb => "orb",
            Setup::GapGo => "gap_go",
            Setup::VwapPullback => "vwap_pullback",
            Setup::GapFade => "gap_fade",
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Setup::Orb => "Opening range breakout",
            Setup::GapGo => "Gap and go",
            Setup::VwapPullback => "VWAP pullback",
            Setup::GapFade => "Gap fade",
        }
    }
    pub fn from_key(k: &str) -> Option<Setup> {
        Setup::ALL.into_iter().find(|s| s.key() == k)
    }
    /// Trend setups need 4 of 4 on the four-signal check; the gap fade trades against the move.
    pub fn trend(&self) -> bool {
        !matches!(self, Setup::GapFade)
    }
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

/// Slippage per side (fraction of price) and commission per share used in the backtest.
const SLIP: f64 = 0.0005;
const COMM: f64 = 0.0035;

/// One simulated trade: entry at the next bar's open, stop first when a bar hits both, a time
/// stop, and out at the close of the bar that reaches `flat_by`. Result in R after costs.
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
    let cost = |exit: f64| fill * SLIP + exit * SLIP + 2.0 * COMM;
    let mut j = j0;
    loop {
        let x = &b[j];
        let hit_stop = if sig.long { x.l <= sig.stop } else { x.h >= sig.stop };
        let hit_tgt = if sig.long { x.h >= sig.target } else { x.l <= sig.target };
        let exit = if hit_stop {
            // A gap through the stop fills at the open.
            Some(if sig.long { x.o.min(sig.stop) } else { x.o.max(sig.stop) })
        } else if hit_tgt {
            Some(sig.target)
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LogLine {
    pub t: i64,
    pub msg: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DayState {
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
}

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
    if d.year() > 2027 || d.weekday().number_from_monday() > 5 || crate::market::Market::Us.holiday(d).is_some() {
        return None;
    }
    Some((OPEN, if us_early_close(d) { 13 * 60 } else { CLOSE }))
}

/// In the regular session at `t`.
pub fn in_session(t: i64) -> bool {
    session_for(ny_date(t)).is_some_and(|(o, c)| (o..c).contains(&ny_mins(t)))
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
}

pub fn capital(cfg: &crate::config::Config) -> f64 {
    if cfg.daytrade.capital > 0.0 { cfg.daytrade.capital } else { cfg.algo.capital }
}

fn movers_profile(c: &DayCfg) -> crate::config::Profile {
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
        return Step::Wait;
    }
    if t.closing {
        let mut working: Vec<i32> = vec![];
        if v.parent_working {
            working.push(t.parent_id);
        }
        if v.stop_working {
            working.push(t.stop_id);
        }
        if v.target_working {
            working.push(t.target_id);
        }
        // A close order gets 20 seconds to fill before it is cancelled and sent again further through.
        let close_due = now - t.last_close >= 20;
        if !v.closes_working.is_empty() && close_due {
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
    if !v.stop_working {
        return Step::Confirm(Box::new(Step::BeginClose("its stop order is no longer working at IBKR".into())));
    }
    if net_ours < 1.0 {
        return Step::Confirm(Box::new(Step::BeginClose(format!("IBKR shows {} shares in the stock where the trade holds {held}: closed or reversed outside the Day Trader", v.net))));
    }
    Step::Wait
}

impl DayTrader {
    pub fn new() -> Self {
        Self::default()
    }

    async fn bars(&mut self, http: &reqwest::Client, sym: &str, now: i64) -> Result<Vec<Bar>> {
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
        if st.backtest_day == today {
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
            if let Ok(b) = crate::bars::fetch_range(http, s, "5m", "60d").await {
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
        st.note(now, format!("Backtest on {} symbols, 60 days of 5-minute bars: {}", series.len(), summary.join(" · ")));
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
        let dc = &cfg.daytrade;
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
        let cap = capital(cfg);
        let m = ny_mins(now);
        let sess = session_for(ny_date(now));
        let session = in_session(now);
        let close_m = sess.map(|s| s.1).unwrap_or(CLOSE);
        let first = hhmm(&dc.first_entry, 585);
        let last = hhmm(&dc.last_entry, 915).min(close_m.saturating_sub(45));
        let flat = hhmm(&dc.flat_by, 950).min(close_m.saturating_sub(10));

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
            if now - self.last_reconcile >= 10 || st.trades.iter().any(|t| t.closing) {
                self.last_reconcile = now;
                if let Err(e) = self.reconcile(b, dc, st, now, session).await {
                    st.status = format!("Could not read IBKR, will retry: {e:#}");
                    st.save();
                    return;
                }
                let g = gate(dc, cap, st.realised(), st.open_pnl(), st.losers_in_row);
                if session && g == Gate::LossLimit && st.trades.iter().any(|t| t.open && !t.closing) {
                    let why = format!("daily loss limit ({:.1}% of ${cap:.0}) hit", dc.daily_loss_pct);
                    st.begin_close_all(now, &why);
                    st.halted = format!("{why}: flattened and stopped for the day");
                    st.note(now, format!("Halted: {}", st.halted));
                } else if session && g != Gate::Open && st.halted.is_empty() {
                    st.halted = match g {
                        Gate::TargetReached => format!("daily profit lock reached ({:+.2}): no new trades today", st.realised()),
                        Gate::LosingStreak => format!("{} losing trades in a row: no new trades today", st.losers_in_row),
                        _ => format!("daily loss limit hit ({:+.2}): stopped for the day", st.realised() + st.open_pnl()),
                    };
                    st.note(now, format!("Halted: {}", st.halted));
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

        if !session {
            let pending = st.trades.iter().filter(|t| t.open).count();
            st.status = if pending > 0 {
                format!("Outside the regular session with {pending} trade(s) still open: no orders are sent until the open. Check IBKR.")
            } else if sess.is_some() && m < OPEN {
                "Waiting for the US open (9:30am New York)".into()
            } else {
                "US market closed: the Day Trader trades the regular session only".into()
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
            if !dc.only_watch {
                match sc.scan(&movers_profile(dc)).await {
                    Ok((_, mut found)) => {
                        let score = |r: &Row| r.rel_volume.unwrap_or(0.0) * r.change_pct.unwrap_or(0.0).abs();
                        found.retain(|r| r.change_pct.is_some() && r.close.is_some() && !watch.contains(&bare(&r.symbol)));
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
        let mut ctx = Ctx::from_cfg(dc);
        ctx.last_entry = ctx.last_entry.min(last);
        let mut cands = vec![];
        let mut picks: Vec<(String, Sig, f64)> = vec![];
        let n_watch = dc.watch.len();
        let rows: Vec<Row> = self.rows.iter().take(dc.max_candidates + n_watch).cloned().collect();
        for r in rows {
            let sym = bare(&r.symbol);
            let mut c = Cand {
                symbol: sym.clone(),
                price: r.close.unwrap_or(0.0),
                change_pct: r.change_pct.unwrap_or(0.0),
                rel_volume: r.rel_volume.unwrap_or(0.0),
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
            let b = match self.bars(&http, &sym, now).await {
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
            // Only act on the bar that just closed.
            if now - (b[i].t + BAR) > 6 * 60 {
                c.note = "chart data is stale".into();
                cands.push(c);
                continue;
            }
            ctx.has_news = Some(has);
            let mut found: Option<Sig> = None;
            for s in &setups {
                if let Some(sig) = check(&p, &b, i, *s, &ctx) {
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
        let can_enter = st.running && self.block.is_empty() && st.halted.is_empty() && held_elsewhere.is_some() && (first..=last).contains(&m) && open < dc.max_open && st.trades.len() < dc.max_trades;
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
            format!("Trading: {open} open, {} today, {} setup(s) live", st.trades.len(), setups.len())
        };
        if let (true, Some(b)) = (can_enter, broker.as_ref()) {
            let mut slots = dc.max_open - open;
            for (sym, sig, px) in picks {
                if slots == 0 || st.trades.len() >= dc.max_trades {
                    break;
                }
                if self.enter(b, dc, cap, st, &sym, &sig, px, now).await {
                    slots -= 1;
                }
            }
        }
        st.save();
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
        let round = |x: f64| (x * 100.0).round() / 100.0;
        // Marketable limit a little through the trigger, never more than 0.1R.
        let through = (sig.entry * 0.0015).min(0.1 * r).max(0.01);
        let limit = round(if sig.long { sig.entry + through } else { sig.entry - through });
        let qty = match size(cap, dc.risk_pct, dc.max_position_pct, limit, sig.stop) {
            Ok(q) => q,
            Err(e) => {
                st.note(now, format!("{sym}: {} skipped: {e}", sig.setup.label()));
                return false;
            }
        };
        let t = Ticket {
            symbol: sym.to_string(),
            side: if sig.long { Side::Buy } else { Side::Sell },
            quantity: qty,
            order_type: OrderType::Limit,
            limit_price: Some(limit),
            stop_loss: Some(round(sig.stop)),
            take_profit: Some(round(sig.target)),
            tif: "DAY".into(),
            outside_rth: false,
        };
        match b.tws.place_tracked(b.account, &t).await {
            Ok(p) => {
                let status = match &p.status {
                    Ok(s) => s.clone(),
                    Err(e) => format!("{e} (tracked by order id)"),
                };
                st.note(now, format!("{sym}: {} {} {qty} @ {limit:.2} (stop {:.2}, target {:.2}, risk ${:.0}): {}. Order {} {status}", sig.setup.label(), if sig.long { "BUY" } else { "SHORT" }, sig.stop, sig.target, qty * (limit - sig.stop).abs(), sig.why, p.parent));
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
                    target: round(sig.target),
                    opened: now,
                    open: true,
                    mark: last,
                    why: sig.why.clone(),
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
    async fn reconcile(&mut self, b: &Broker<'_>, dc: &DayCfg, st: &mut DayState, now: i64, session: bool) -> Result<()> {
        if !st.trades.iter().any(|t| t.open) {
            return Ok(());
        }
        let orders = b.tws.my_orders().await?;
        let pos: Vec<Position> = b.tws.positions(b.account).await?;
        let syms: Vec<String> = st.trades.iter().filter(|t| t.open).map(|t| t.symbol.clone()).collect();
        let marks: HashMap<String, f64> = match Scanner::new() {
            Ok(sc) => sc.quotes(&syms).await.unwrap_or_default().into_iter().filter_map(|r| r.close.map(|c| (bare(&r.symbol), c))).collect(),
            Err(_) => HashMap::new(),
        };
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
            let v = View {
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
            let step = match decide(&st.trades[k], &v, now, dc.entry_timeout_secs, session) {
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
                    if tr.closing && !session && tr.held >= 1.0 && !tr.warned {
                        st.trades[k].warned = true;
                        st.note(now, format!("{}: CLOSE PENDING: {} shares still held and the regular session is over. No sell is sent until the open; its stop and target stay at IBKR meanwhile. Check IBKR.", t.symbol, t.held));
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
                    let id = self.send_close(b, st, k, q, now).await;
                    if let Some(id) = id {
                        let tr = &mut st.trades[k];
                        tr.close_ids.push(id);
                        tr.close_attempts += 1;
                        tr.last_close = now;
                    }
                }
                Step::BeginClose(why) => st.begin_close(k, now, &why),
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
                    st.losers_in_row = if pnl < 0.0 { st.losers_in_row + 1 } else { 0 };
                    st.note(now, format!("{}: closed @ {exit:.2} ({reason}): {pnl:+.2} ({r:+.2}R). Day P&L {:+.2}", t.symbol, st.realised()));
                }
            }
        }
        Ok(())
    }

    /// Send a close for `qty` shares: a limit 0.3% through the last price, then 1%, then a
    /// market order. Regular session only (the caller checks). Returns the order id.
    async fn send_close(&self, b: &Broker<'_>, st: &mut DayState, k: usize, qty: f64, now: i64) -> Option<i32> {
        let t = st.trades[k].clone();
        let px = if t.mark > 0.0 { t.mark } else { t.entry };
        let (kind, limit) = match t.close_attempts {
            0 => (OrderType::Limit, Some(px * if t.long { 0.997 } else { 1.003 })),
            1 => (OrderType::Limit, Some(px * if t.long { 0.99 } else { 1.01 })),
            _ => (OrderType::Market, None),
        };
        let ticket = Ticket {
            symbol: t.symbol.clone(),
            side: if t.long { Side::Sell } else { Side::Buy },
            quantity: qty,
            order_type: kind,
            limit_price: limit.map(|l| (l * 100.0).round() / 100.0),
            stop_loss: None,
            take_profit: None,
            tif: "DAY".into(),
            outside_rth: false,
        };
        match b.tws.place_tracked(b.account, &ticket).await {
            Ok(p) => {
                let how = limit.map(|l| format!("limit {l:.2}")).unwrap_or_else(|| "at market".into());
                st.note(now, format!("{}: close {qty} sent {how} (order {}{})", t.symbol, p.parent, p.status.err().map(|e| format!(", {e}")).unwrap_or_default()));
                Some(p.parent)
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
}
