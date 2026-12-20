//! Quant Lab: six research agents, each testing one published intraday strategy on a stock's
//! own last ~60 trading days of 5-minute bars, then a lead agent that turns what worked into
//! today's trade plan (side, entry, stop, target, exit time) for the stocks you select.
//!
//! The agents keep a memory (`~/.config/tvscan/quant_memory.json`):
//! - evidence for every strategy setting across all stocks they have studied (new days only,
//!   so nothing is counted twice);
//! - the playbook: which setting of each strategy is active. It changes only when the
//!   evidence says another setting is better, and each change bumps the playbook version
//!   and writes a changelog line;
//! - follow-ups: every plan they give is checked against what the stock actually did, and a
//!   strategy whose live plans lose gets less weight (and more when they win);
//! - lessons, notes per stock and a journal of every observation.
//!
//! Strategies (sources):
//! - Opening-range breakout on "stocks in play": Zarattini, Barbon & Aziz (2024), "A Profitable
//!   Day Trading Strategy for the U.S. Equity Market".
//! - Noise-boundary intraday momentum: Zarattini, Aziz & Barbon (2024/2025), "Beat the Market:
//!   An Effective Intraday Momentum Strategy for S&P500 ETF (SPY)".
//! - VWAP trend: Zarattini & Aziz (2023), "Volume Weighted Average Price (VWAP): The Holy Grail
//!   for Day Trading Systems".
//! - Last half-hour momentum / reversal: Gao, Han, Li & Zhou (2018), "Market Intraday Momentum",
//!   and the single-stock end-of-day reversal literature.
//! - Gap-and-go / gap fade: overnight-gap continuation and reversal.
//! - Short-term mean reversion: Connors-style RSI(2) with Bollinger bands on 5-minute bars.
//!
//! Research only: backtests on 60 days of delayed data are noisy. Not investment advice.

use crate::bars::{self, Bar};
use crate::indicators;
use anyhow::Result;
use chrono::{Datelike, NaiveDate, Timelike, Weekday};
use crate::market::Market;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use crate::fills::FillModel;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

/// Most 5-minute bars in any market's regular session (US 9:30–16:00). Per-market session
/// times (ASX 10:00–16:00, 72 bars), costs and ticks come from `Market`.
const SLOTS: usize = 78;
/// Days of history used for ATR, noise and volume baselines.
const LOOKBACK: usize = 14;
/// "Recent" window for the stats.
const RECENT: usize = 20;

// ───────────────────────────── sessions ─────────────────────────────

#[derive(Debug, Clone)]
pub struct Day {
    pub date: NaiveDate,
    pub bars: Vec<Bar>,
    /// Bar position in the session (0 = the open, e.g. 9:30 US / 10:00 ASX).
    pub slot: Vec<usize>,
    /// The market whose session clock this day follows.
    pub mk: Market,
    /// 5-minute RSI(2) and Bollinger(20, 2), computed on the continuous series.
    rsi2: Vec<f64>,
    bb_lo: Vec<f64>,
    bb_mid: Vec<f64>,
    bb_hi: Vec<f64>,
    pub complete: bool,
}

impl Day {
    fn open(&self) -> f64 {
        self.bars[0].o
    }
    fn close(&self) -> f64 {
        self.bars.last().map(|b| b.c).unwrap_or(0.0)
    }
    fn high(&self) -> f64 {
        self.bars.iter().map(|b| b.h).fold(f64::MIN, f64::max)
    }
    fn low(&self) -> f64 {
        self.bars.iter().map(|b| b.l).fold(f64::MAX, f64::min)
    }
    fn vwap(&self) -> Vec<f64> {
        let (mut pv, mut v) = (0.0, 0.0);
        self.bars
            .iter()
            .map(|b| {
                let tp = (b.h + b.l + b.c) / 3.0;
                pv += tp * b.v;
                v += b.v;
                if v > 0.0 { pv / v } else { tp }
            })
            .collect()
    }
    fn index_of_slot(&self, s: usize) -> Option<usize> {
        self.slot.iter().position(|&x| x == s)
    }
    /// Slot of the bar ending at 15:55: day trades are flat by then.
    fn flat(&self) -> usize {
        self.mk.flat_slot()
    }
}

fn local_minutes(mk: Market, t: i64) -> (NaiveDate, u32) {
    let d = mk.at(t);
    (d.date_naive(), d.hour() * 60 + d.minute())
}

/// Split 5-minute bars into regular sessions (US 9:30–16:00 New York, ASX 10:00–16:00 Sydney;
/// the ASX closing auction bar at 16:10 is left out).
pub fn sessions(b: &[Bar], mk: Market) -> Vec<Day> {
    let (o, c) = (mk.open_min(), mk.close_min());
    let regular: Vec<(NaiveDate, usize, Bar)> = b
        .iter()
        .filter_map(|x| {
            let (d, m) = local_minutes(mk, x.t);
            (o..c).contains(&m).then(|| (d, ((m - o) / 5) as usize, *x))
        })
        .collect();
    let closes: Vec<f64> = regular.iter().map(|r| r.2.c).collect();
    let rsi = indicators::rsi(&closes, 2);
    let bb = indicators::bollinger(&closes, 20, 2.0);
    let mut days: Vec<Day> = vec![];
    for (i, (d, s, bar)) in regular.iter().enumerate() {
        if days.last().map(|x| x.date != *d).unwrap_or(true) {
            days.push(Day { date: *d, mk, bars: vec![], slot: vec![], rsi2: vec![], bb_lo: vec![], bb_mid: vec![], bb_hi: vec![], complete: false });
        }
        let day = days.last_mut().unwrap();
        day.bars.push(*bar);
        day.slot.push(*s);
        day.rsi2.push(rsi[i]);
        day.bb_lo.push(bb.lower[i]);
        day.bb_mid.push(bb.mid[i]);
        day.bb_hi.push(bb.upper[i]);
    }
    for d in &mut days {
        d.complete = d.slot.last().map(|&s| s >= mk.flat_slot() + 1).unwrap_or(false);
    }
    // Drop sessions that start late (data gaps), they break the opening-range rules. Short
    // sessions are dropped too, except the latest: that is today's, just after the open.
    let last = days.last().map(|d| d.date);
    days.retain(|d| d.slot.first() == Some(&0) && (d.bars.len() >= 6 || (Some(d.date) == last && !d.complete)));
    days
}

/// What the agents know before a session starts (from earlier sessions only).
#[derive(Debug, Clone)]
pub struct Ctx {
    pub prev_close: f64,
    /// Daily average true range over the last 14 sessions.
    pub atr: f64,
    /// Average |close / open − 1| at each slot (the "noise area").
    sigma: Vec<f64>,
    /// Average volume at each slot.
    vol: Vec<f64>,
    /// Average 5-minute true range over the same sessions (for stop slippage).
    pub atr5: f64,
}

/// Context for `days[i]` built from the sessions before it.
pub fn ctx_for(days: &[Day], i: usize) -> Option<Ctx> {
    if i < 5 || i > days.len() {
        return None;
    }
    let from = i.saturating_sub(LOOKBACK);
    let prior = &days[from..i];
    let mut tr = vec![];
    for (k, d) in prior.iter().enumerate() {
        let pc = if k + from > 0 { days[k + from - 1].close() } else { d.open() };
        tr.push((d.high() - d.low()).max((d.high() - pc).abs()).max((d.low() - pc).abs()));
    }
    let atr = tr.iter().sum::<f64>() / tr.len() as f64;
    let mut sig = vec![(0.0, 0usize); SLOTS];
    let mut vol = vec![(0.0, 0usize); SLOTS];
    let (mut tr5, mut n5) = (0.0, 0usize);
    for d in prior {
        let o = d.open();
        for (j, b) in d.bars.iter().enumerate() {
            let pc = if j > 0 { d.bars[j - 1].c } else { b.o };
            tr5 += (b.h - b.l).max((b.h - pc).abs()).max((b.l - pc).abs());
            n5 += 1;
            let s = d.slot[j].min(SLOTS - 1);
            sig[s].0 += (b.c / o - 1.0).abs();
            sig[s].1 += 1;
            vol[s].0 += b.v;
            vol[s].1 += 1;
        }
    }
    let avg = |v: &[(f64, usize)]| v.iter().map(|(s, n)| if *n > 0 { s / *n as f64 } else { 0.0 }).collect::<Vec<_>>();
    Some(Ctx { prev_close: days[i - 1].close(), atr, sigma: avg(&sig), vol: avg(&vol), atr5: if n5 > 0 { tr5 / n5 as f64 } else { 0.0 } })
}

// ───────────────────────────── strategies ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub enum Strat {
    Orb,
    Noise,
    Vwap,
    Gap,
    LastHalf,
    MeanRev,
}

impl Strat {
    pub const ALL: [Strat; 6] = [Strat::Orb, Strat::Noise, Strat::Vwap, Strat::Gap, Strat::LastHalf, Strat::MeanRev];
    pub fn key(&self) -> &'static str {
        match self {
            Strat::Orb => "orb",
            Strat::Noise => "noise",
            Strat::Vwap => "vwap",
            Strat::Gap => "gap",
            Strat::LastHalf => "lasthalf",
            Strat::MeanRev => "meanrev",
        }
    }
    pub fn from_key(k: &str) -> Option<Strat> {
        Strat::ALL.into_iter().find(|s| s.key() == k)
    }
    pub fn name(&self) -> &'static str {
        match self {
            Strat::Orb => "Opening-range breakout",
            Strat::Noise => "Noise-boundary momentum",
            Strat::Vwap => "VWAP trend",
            Strat::Gap => "Gap and go / gap fade",
            Strat::LastHalf => "Last half-hour",
            Strat::MeanRev => "Mean reversion (RSI 2)",
        }
    }
    pub fn agent(&self) -> &'static str {
        match self {
            Strat::Orb => "Opening-Range agent",
            Strat::Noise => "Noise-Boundary agent",
            Strat::Vwap => "VWAP agent",
            Strat::Gap => "Gap agent",
            Strat::LastHalf => "Close agent",
            Strat::MeanRev => "Mean-Reversion agent",
        }
    }
    pub fn source(&self) -> &'static str {
        match self {
            Strat::Orb => "Zarattini, Barbon & Aziz (2024), A Profitable Day Trading Strategy for the U.S. Equity Market",
            Strat::Noise => "Zarattini, Aziz & Barbon (2024, rev. 2025), Beat the Market: An Effective Intraday Momentum Strategy",
            Strat::Vwap => "Zarattini & Aziz (2023), VWAP: The Holy Grail for Day Trading Systems",
            Strat::Gap => "Overnight-gap continuation vs. reversal studies",
            Strat::LastHalf => "Gao, Han, Li & Zhou (2018), Market Intraday Momentum; end-of-day reversal studies",
            Strat::MeanRev => "Connors & Alvarez, short-term RSI(2) mean reversion, on 5-minute bars",
        }
    }
    /// The settings an agent tests. The first one is the paper's own.
    pub fn variants(&self) -> Vec<Variant> {
        let v = |id: String, a: f64, b: f64, c: f64| Variant { id, a, b, c };
        let mut out = vec![];
        match self {
            Strat::Orb => {
                for (bars, min) in [(1.0, 5), (3.0, 15), (6.0, 30)] {
                    for stop in [0.10, 0.25] {
                        for rvol in [1.0, 0.0] {
                            out.push(v(format!("orb-{min}m-{stop:.2}atr{}", if rvol > 0.0 { "-inplay" } else { "" }), bars, stop, rvol));
                        }
                    }
                }
            }
            Strat::Noise => {
                for m in [1.0, 1.5] {
                    for trail in [0.0, 1.0] {
                        out.push(v(format!("noise-{m:.1}x-{}", if trail == 0.0 { "bound+vwap" } else { "vwap" }), m, trail, 0.0));
                    }
                }
            }
            Strat::Vwap => {
                for start in [6.0, 12.0] {
                    for filt in [0.0, 1.0] {
                        out.push(v(format!("vwap-from{}-{}", if start == 6.0 { "1000" } else { "1030" }, if filt > 0.0 { "trend" } else { "any" }), start, filt, 0.0));
                    }
                }
            }
            Strat::Gap => {
                for g in [1.0, 2.0] {
                    for mode in [0.0, 1.0] {
                        out.push(v(format!("gap-{g:.0}pct-{}", if mode == 0.0 { "go" } else { "fade" }), g, mode, 0.0));
                    }
                }
            }
            Strat::LastHalf => {
                for th in [0.0, 0.5] {
                    for mode in [0.0, 1.0] {
                        out.push(v(format!("close-{}-{th:.1}pct", if mode == 0.0 { "momentum" } else { "reversal" }), th, mode, 0.0));
                    }
                }
            }
            Strat::MeanRev => {
                for th in [10.0, 5.0] {
                    for stop in [0.3, 0.6] {
                        out.push(v(format!("rsi2-{th:.0}-{stop:.1}atr"), th, stop, 0.0));
                    }
                }
            }
        }
        out
    }
    pub fn variant(&self, id: &str) -> Variant {
        let all = self.variants();
        all.iter().find(|v| v.id == id).cloned().unwrap_or_else(|| all[0].clone())
    }
}

/// One setting of a strategy; `a`, `b`, `c` mean different things per strategy (see `describe`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variant {
    pub id: String,
    pub a: f64,
    pub b: f64,
    pub c: f64,
}

impl Variant {
    /// Setting in words, with US session times.
    pub fn describe(&self, s: Strat) -> String {
        self.describe_in(s, Market::Us)
    }

    /// Setting in words, with the market's session times.
    pub fn describe_in(&self, s: Strat, mk: Market) -> String {
        match s {
            Strat::Orb => format!(
                "{}-min opening range, stop {:.2}×ATR{}, exit {}",
                (self.a * 5.0) as i32,
                self.b,
                if self.c > 0.0 { ", only when opening volume ≥ normal (in play)" } else { "" },
                mk.hm(mk.flat_slot(), true)
            ),
            Strat::Noise => format!(
                "boundary = open ± {:.1}× average move by that time, checked every half hour, trailing stop {}",
                self.a,
                if self.b == 0.0 { "at the boundary or VWAP" } else { "at VWAP" }
            ),
            Strat::Vwap => format!(
                "from {} trade the side of VWAP{}, exit on a close back through VWAP",
                mk.hm(self.a as usize, false),
                if self.b > 0.0 { " only when it agrees with the day's direction" } else { "" }
            ),
            Strat::Gap => format!(
                "gaps ≥ {:.0}%: {} after the first 15 minutes",
                self.a,
                if self.b == 0.0 { "follow the gap on a break of the range" } else { "fade the gap back to yesterday's close when the range fails" }
            ),
            Strat::LastHalf => format!(
                "at {} trade {} the move from yesterday's close to {} (if ≥ {:.1}%), exit at the close",
                mk.hm(mk.last_half_slot(), false),
                if self.b == 0.0 { "with" } else { "against" },
                mk.hm(5, true),
                self.a
            ),
            Strat::MeanRev => format!("fade 5-min RSI(2) below {:.0} / above {:.0} outside the Bollinger band, exit at the mid band, stop {:.1}×ATR", self.a, 100.0 - self.a, self.b),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trade {
    pub date: String,
    pub long: bool,
    pub entry: f64,
    pub stop: f64,
    pub target: Option<f64>,
    pub exit: f64,
    pub r: f64,
    pub entry_time: String,
    pub exit_time: String,
    pub exit_why: String,
    /// Still open (session in progress).
    pub open: bool,
}


/// Walk the trade forward from bar `i0`. `close_entry`: entered at the close of `i0` (stops
/// count from the next bar); otherwise entered inside bar `i0`, where a stop inside the bar's
/// range counts as hit (worst case: the move to the stop may have come after the entry), and a
/// bar that reaches both the stop and the target is a stop. `trail(i)` may move the stop at the
/// close of bar `i`; `exit_on(i)` exits at the close of bar `i`.
///
/// Fills follow [`FillModel`]: stops fill `max(1 tick, 0.05 × 5-minute ATR)` worse than the
/// stop (or the gap open), targets at the target, and each side pays the market's cost per
/// side plus IBKR's per-share commission.
#[allow(clippy::too_many_arguments)]
fn walk(
    d: &Day,
    ctx: &Ctx,
    i0: usize,
    long: bool,
    entry: f64,
    stop: f64,
    target: Option<f64>,
    close_entry: bool,
    trail: &dyn Fn(usize, f64) -> f64,
    exit_on: &dyn Fn(usize) -> bool,
    hold_to_close: bool,
) -> (Trade, usize) {
    let fm = FillModel::default();
    let sgn = if long { 1.0 } else { -1.0 };
    let risk = (entry - stop).abs().max(0.05 * ctx.atr).max(entry * 0.001);
    let slip = fm.stop_slip(d.mk.tick(stop), ctx.atr5);
    let mut st = stop;
    let last = if hold_to_close { d.bars.len() - 1 } else { d.index_of_slot(d.flat()).unwrap_or(d.bars.len() - 1).min(d.bars.len() - 1) };
    let mut out = (d.bars[last.min(d.bars.len() - 1)].c, last, "time exit (flat by the close)");
    let mut open = !d.complete;
    let mut i = i0;
    while i <= last && i < d.bars.len() {
        let b = d.bars[i];
        let first = i == i0;
        if first && close_entry {
            // nothing more happens in the entry bar
        } else if first {
            if (long && b.l <= st) || (!long && b.h >= st) {
                out = (fm.stop_fill(long, st, entry, slip), i, "stopped out");
                open = false;
                break;
            }
            // The entry came in somewhere inside this bar: its high (low) may have printed
            // before the entry, so the target counts only when the bar closes through it. From
            // the next bar on, the bar's high (low) counts. (The stop keeps the conservative
            // rule above: any touch in the entry bar.)
            if let Some(t) = target {
                if (long && b.c >= t) || (!long && b.c <= t) {
                    out = (t, i, "target hit");
                    open = false;
                    break;
                }
            }
        } else {
            if (long && b.o <= st) || (!long && b.o >= st) {
                out = (fm.stop_fill(long, st, b.o, slip), i, "stopped out (gap)");
                open = false;
                break;
            }
            if (long && b.l <= st) || (!long && b.h >= st) {
                out = (fm.stop_fill(long, st, b.o, slip), i, "stopped out");
                open = false;
                break;
            }
            if let Some(t) = target {
                if (long && b.h >= t) || (!long && b.l <= t) {
                    out = (if (long && b.o >= t) || (!long && b.o <= t) { b.o } else { t }, i, "target hit");
                    open = false;
                    break;
                }
            }
            if exit_on(i) {
                out = (b.c, i, "exit signal");
                open = false;
                break;
            }
        }
        let ns = trail(i, st);
        st = if long { st.max(ns) } else { st.min(ns) };
        if i == last {
            out = (b.c, i, "time exit (flat by the close)");
            open = !d.complete && i == d.bars.len() - 1 && d.slot[i] < last_slot(d.mk, hold_to_close);
            break;
        }
        i += 1;
    }
    if i >= d.bars.len() {
        open = !d.complete;
    }
    let cost = d.mk.cost() * (entry + out.0) + fm.commission_per_share(d.mk, entry) + fm.commission_per_share(d.mk, out.0);
    let r = sgn * (out.0 - entry) / risk - cost / risk;
    let t = Trade {
        date: d.date.to_string(),
        long,
        entry: px(entry),
        stop: px(stop),
        target: target.map(px),
        exit: px(out.0),
        r: (r * 100.0).round() / 100.0,
        entry_time: d.mk.hm(d.slot[i0], close_entry),
        exit_time: d.mk.hm(d.slot[out.1.min(d.slot.len() - 1)], true),
        exit_why: if open { "still open".into() } else { out.2.into() },
        open,
    };
    (t, out.1)
}

fn last_slot(mk: Market, hold: bool) -> usize {
    if hold { mk.slots() - 1 } else { mk.flat_slot() }
}

fn shares(v: f64) -> String {
    if v >= 1e6 { format!("{:.1}M", v / 1e6) } else if v >= 1e3 { format!("{:.0}K", v / 1e3) } else { format!("{v:.0}") }
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// A price rounded for display: cents, or tenths of a cent under $2 (ASX trades in half cents there).
fn px(x: f64) -> f64 {
    if x.abs() < 2.0 { (x * 1000.0).round() / 1000.0 } else { r2(x) }
}

/// Price to text with the decimals its size needs.
pub fn fmt_px(x: f64) -> String {
    if x.abs() < 2.0 { format!("{x:.3}") } else { format!("{x:.2}") }
}

fn no_trail(_: usize, s: f64) -> f64 {
    s
}
fn never(_: usize) -> bool {
    false
}

/// Simulate one strategy setting on one session. Returns the trades it would have taken.
pub fn simulate(s: Strat, v: &Variant, d: &Day, ctx: &Ctx) -> Vec<Trade> {
    if d.bars.is_empty() || ctx.atr <= 0.0 {
        return vec![];
    }
    let n = d.bars.len();
    let open = d.open();
    match s {
        Strat::Orb => {
            let k = v.a as usize;
            if n <= k {
                return vec![];
            }
            let rng = &d.bars[..k];
            let hi = rng.iter().map(|b| b.h).fold(f64::MIN, f64::max);
            let lo = rng.iter().map(|b| b.l).fold(f64::MAX, f64::min);
            let rc = rng[k - 1].c;
            let rv: f64 = rng.iter().map(|b| b.v).sum();
            let base: f64 = ctx.vol[..k].iter().sum();
            if v.c > 0.0 && base > 0.0 && rv / base < v.c {
                return vec![];
            }
            let long = if rc > open { true } else if rc < open { false } else { return vec![] };
            for i in k..n {
                if d.slot[i] >= d.flat() {
                    break;
                }
                let b = d.bars[i];
                if (long && b.h > hi) || (!long && b.l < lo) {
                    let entry = if long { b.o.max(hi + d.mk.tick(hi)) } else { b.o.min(lo - d.mk.tick(lo)) };
                    let stop = if long { entry - v.b * ctx.atr } else { entry + v.b * ctx.atr };
                    return vec![walk(d, ctx, i, long, entry, stop, None, false, &no_trail, &never, false).0];
                }
            }
            vec![]
        }
        Strat::Noise => {
            let vw = d.vwap();
            let up_ref = open.max(ctx.prev_close);
            let dn_ref = open.min(ctx.prev_close);
            let bound = |i: usize, long: bool| {
                let sg = ctx.sigma[d.slot[i].min(SLOTS - 1)] * v.a;
                if long { up_ref * (1.0 + sg) } else { dn_ref * (1.0 - sg) }
            };
            let check = |i: usize| d.slot[i] >= 5 && d.slot[i] % 6 == 5;
            for i in 0..n {
                if d.slot[i] >= d.flat() {
                    break;
                }
                if !check(i) {
                    continue;
                }
                let c = d.bars[i].c;
                let long = if c > bound(i, true) { true } else if c < bound(i, false) { false } else { continue };
                let lvl = |j: usize| {
                    if v.b == 0.0 {
                        if long { bound(j, true).max(vw[j]) } else { bound(j, false).min(vw[j]) }
                    } else {
                        vw[j]
                    }
                };
                let exit_on = |j: usize| check(j) && ((long && d.bars[j].c < lvl(j)) || (!long && d.bars[j].c > lvl(j)));
                // The paper exits on the half-hour check only; a hard stop at 1 ATR guards gaps.
                // That hard stop is the most the trade can lose, so R is measured against it
                // (not against the boundary/VWAP distance, which the price can blow through
                // between checks).
                let hard = if long { c - ctx.atr } else { c + ctx.atr };
                return vec![walk(d, ctx, i, long, c, hard, None, true, &no_trail, &exit_on, false).0];
            }
            vec![]
        }
        Strat::Vwap => {
            let vw = d.vwap();
            let start = v.a as usize;
            let mut out = vec![];
            let mut i = 0;
            while i < n && out.len() < 3 {
                if d.slot[i] < start {
                    i += 1;
                    continue;
                }
                if d.slot[i] >= d.flat() - 6 {
                    break;
                }
                let c = d.bars[i].c;
                let long = c > vw[i];
                let first = out.is_empty();
                let crossed = i > 0 && ((long && d.bars[i - 1].c <= vw[i - 1]) || (!long && d.bars[i - 1].c >= vw[i - 1]));
                let agrees = v.b == 0.0 || (long && c > open) || (!long && c < open);
                if (first && d.slot[i] == start || crossed) && agrees && (c - vw[i]).abs() > 0.0 {
                    let stop = if long { vw[i] - 0.1 * ctx.atr } else { vw[i] + 0.1 * ctx.atr };
                    let exit_on = |j: usize| (long && d.bars[j].c < vw[j]) || (!long && d.bars[j].c > vw[j]);
                    let (t, j) = walk(d, ctx, i, long, c, stop, None, true, &no_trail, &exit_on, false);
                    let still = t.open;
                    out.push(t);
                    if still {
                        break;
                    }
                    i = j + 1;
                    continue;
                }
                i += 1;
            }
            out
        }
        Strat::Gap => {
            let gap = open / ctx.prev_close - 1.0;
            if gap.abs() * 100.0 < v.a || n <= 3 {
                return vec![];
            }
            let rng = &d.bars[..3];
            let hi = rng.iter().map(|b| b.h).fold(f64::MIN, f64::max);
            let lo = rng.iter().map(|b| b.l).fold(f64::MAX, f64::min);
            let up = gap > 0.0;
            let go = v.b == 0.0;
            // go: up-gap → buy above the range; fade: up-gap → sell below the range.
            let long = if go { up } else { !up };
            for i in 3..n {
                if d.slot[i] > 18 {
                    break;
                }
                let b = d.bars[i];
                if (long && b.h > hi) || (!long && b.l < lo) {
                    let entry = if long { b.o.max(hi + d.mk.tick(hi)) } else { b.o.min(lo - d.mk.tick(lo)) };
                    let stop = if long { lo } else { hi };
                    let target = if go { None } else { Some(ctx.prev_close) };
                    if let Some(t) = target {
                        if (long && t <= entry) || (!long && t >= entry) {
                            return vec![];
                        }
                    }
                    return vec![walk(d, ctx, i, long, entry, stop, target, false, &no_trail, &never, false).0];
                }
            }
            vec![]
        }
        Strat::LastHalf => {
            let (Some(i10), Some(i330)) = (d.index_of_slot(5), d.index_of_slot(d.mk.last_half_slot())) else { return vec![] };
            let r1 = d.bars[i10].c / ctx.prev_close - 1.0;
            if r1.abs() * 100.0 < v.a || r1 == 0.0 {
                return vec![];
            }
            let long = if v.b == 0.0 { r1 > 0.0 } else { r1 < 0.0 };
            let entry = d.bars[i330].o;
            let stop = if long { entry - 0.25 * ctx.atr } else { entry + 0.25 * ctx.atr };
            // Enters at the 15:30 open: treat the bar before as the "entry close".
            let i0 = i330.saturating_sub(1).max(i10);
            let mut dd = d.clone();
            dd.bars[i0].c = entry;
            vec![walk(&dd, ctx, i0, long, entry, stop, None, true, &no_trail, &never, true).0]
        }
        Strat::MeanRev => {
            let mut out = vec![];
            let mut i = 0;
            while i < n && out.len() < 2 {
                let s = d.slot[i];
                if !(6..=d.mk.late_slot()).contains(&s) || d.rsi2[i].is_nan() || d.bb_lo[i].is_nan() {
                    i += 1;
                    continue;
                }
                let c = d.bars[i].c;
                let long = d.rsi2[i] < v.a && c < d.bb_lo[i];
                let short = d.rsi2[i] > 100.0 - v.a && c > d.bb_hi[i];
                if long || short {
                    let stop = if long { c - v.b * ctx.atr } else { c + v.b * ctx.atr };
                    let mid = d.bb_mid[i];
                    let exit_on = |j: usize| (long && d.bars[j].c >= d.bb_mid[j]) || (short && d.bars[j].c <= d.bb_mid[j]);
                    let (t, j) = walk(d, ctx, i, long, c, stop, Some(mid + if long { ctx.atr } else { -ctx.atr }), true, &no_trail, &exit_on, false);
                    let still = t.open;
                    out.push(t);
                    if still {
                        break;
                    }
                    i = j + 1;
                    continue;
                }
                i += 1;
            }
            out
        }
    }
}

// ───────────────────────────── statistics ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Stats {
    pub n: usize,
    pub wins: usize,
    pub sum_r: f64,
    pub sum_r2: f64,
    pub gross_win: f64,
    pub gross_loss: f64,
    pub long_n: usize,
    pub long_r: f64,
    pub short_n: usize,
    pub short_r: f64,
}

impl Stats {
    pub fn add(&mut self, t: &Trade) {
        self.add_r(t.r, t.long);
    }
    pub fn add_r(&mut self, r: f64, long: bool) {
        self.n += 1;
        self.sum_r += r;
        self.sum_r2 += r * r;
        if r > 0.0 {
            self.wins += 1;
            self.gross_win += r;
        } else {
            self.gross_loss -= r;
        }
        if long {
            self.long_n += 1;
            self.long_r += r;
        } else {
            self.short_n += 1;
            self.short_r += r;
        }
    }
    pub fn merge(&mut self, o: &Stats) {
        self.n += o.n;
        self.wins += o.wins;
        self.sum_r += o.sum_r;
        self.sum_r2 += o.sum_r2;
        self.gross_win += o.gross_win;
        self.gross_loss += o.gross_loss;
        self.long_n += o.long_n;
        self.long_r += o.long_r;
        self.short_n += o.short_n;
        self.short_r += o.short_r;
    }
    pub fn avg(&self) -> f64 {
        if self.n > 0 { self.sum_r / self.n as f64 } else { 0.0 }
    }
    pub fn win_rate(&self) -> f64 {
        if self.n > 0 { self.wins as f64 / self.n as f64 } else { 0.0 }
    }
    pub fn pf(&self) -> f64 {
        if self.gross_loss > 0.0 { self.gross_win / self.gross_loss } else if self.gross_win > 0.0 { 9.99 } else { 0.0 }
    }
    pub fn sd(&self) -> f64 {
        if self.n < 2 {
            return 1.0;
        }
        let m = self.avg();
        ((self.sum_r2 / self.n as f64 - m * m).max(0.0) * self.n as f64 / (self.n - 1) as f64).sqrt().max(0.05)
    }
    /// t-statistic of the average R: how sure we are it is not zero.
    pub fn t(&self) -> f64 {
        if self.n < 2 { 0.0 } else { self.avg() / self.sd() * (self.n as f64).sqrt() }
    }
    /// Average R shrunk toward zero when there are few trades.
    pub fn shrunk(&self, k: f64) -> f64 {
        self.sum_r / (self.n as f64 + k)
    }
    pub fn long_avg(&self) -> f64 {
        if self.long_n > 0 { self.long_r / self.long_n as f64 } else { 0.0 }
    }
    pub fn short_avg(&self) -> f64 {
        if self.short_n > 0 { self.short_r / self.short_n as f64 } else { 0.0 }
    }
    pub fn line(&self) -> String {
        if self.n == 0 {
            return "no trades".into();
        }
        format!("{} trades, {:.0}% won, avg {:+.2}R, profit factor {:.2}", self.n, self.win_rate() * 100.0, self.avg(), self.pf())
    }
}

// ───────────────────────────── memory ─────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Live {
    pub n: usize,
    pub sum_r: f64,
    /// Exponentially weighted average R of the plans given (newest count most).
    pub ewma: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Call {
    /// Session the plan was for.
    pub date: String,
    pub symbol: String,
    pub strat: Strat,
    pub variant: String,
    /// Some(true) longs only, Some(false) shorts only, None either side.
    pub side: Option<bool>,
    pub done: bool,
    pub r: Option<f64>,
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub time: String,
    pub agent: String,
    pub symbol: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    /// Playbook version: goes up every time the agents change a setting or a weight.
    pub version: u32,
    pub updated: String,
    /// Evidence per strategy setting (variant id), across every stock studied.
    pub evidence: BTreeMap<String, Stats>,
    /// Active setting per strategy key.
    pub active: BTreeMap<String, String>,
    /// How the plans the agents gave actually did, per strategy key.
    pub live: BTreeMap<String, Live>,
    /// Weight per strategy key (1.0 = neutral), learned from the live results.
    pub weights: BTreeMap<String, f64>,
    /// Last session already counted as evidence, per stock.
    pub seen: BTreeMap<String, String>,
    pub calls: Vec<Call>,
    pub changelog: Vec<String>,
    /// Current lessons per strategy key (rewritten as evidence grows).
    pub lessons: BTreeMap<String, Vec<String>>,
    /// What the agents learned per stock (rewritten at each study of that stock).
    pub stock_notes: BTreeMap<String, Vec<String>>,
    /// Every observation, newest last (capped).
    pub journal: Vec<Note>,
    /// The market this playbook trades: each market learns on its own.
    #[serde(default)]
    pub market: Market,
}

impl Default for Memory {
    fn default() -> Self {
        let mut active = BTreeMap::new();
        let mut weights = BTreeMap::new();
        for s in Strat::ALL {
            active.insert(s.key().to_string(), s.variants()[0].id.clone());
            weights.insert(s.key().to_string(), 1.0);
        }
        Memory {
            version: 1,
            updated: String::new(),
            evidence: BTreeMap::new(),
            active,
            live: BTreeMap::new(),
            weights,
            seen: BTreeMap::new(),
            calls: vec![],
            changelog: vec!["v1: playbook starts from each paper's own settings".into()],
            lessons: BTreeMap::new(),
            stock_notes: BTreeMap::new(),
            journal: vec![],
            market: Market::Us,
        }
    }
}

impl Memory {
    /// US playbook file.
    pub fn path() -> Option<PathBuf> {
        Self::path_for(Market::Us)
    }
    /// quant_memory.json (US) or quant_memory_asx.json.
    pub fn path_for(mk: Market) -> Option<PathBuf> {
        let name = match mk {
            Market::Us => "quant_memory.json".to_string(),
            m => format!("quant_memory_{}.json", m.key()),
        };
        crate::config::Config::data_dir().map(|d| d.join(name))
    }
    /// US playbook.
    pub fn load() -> Self {
        Self::load_for(Market::Us)
    }
    pub fn load_for(mk: Market) -> Self {
        let mut m: Memory = Self::path_for(mk).and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        m.market = mk;
        m
    }
    pub fn save(&self) -> Result<()> {
        crate::store::record_changed("quant_memory", self.market.key(), "", &serde_json::to_value(self)?);
        if let Some(p) = Self::path_for(self.market) {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        }
        Ok(())
    }
    pub fn active_variant(&self, s: Strat) -> Variant {
        s.variant(self.active.get(s.key()).map(|x| x.as_str()).unwrap_or(""))
    }
    pub fn weight(&self, s: Strat) -> f64 {
        *self.weights.get(s.key()).unwrap_or(&1.0)
    }
    fn note(&mut self, agent: &str, symbol: &str, text: String) {
        self.journal.push(Note { time: self.market.now().format("%Y-%m-%d %H:%M").to_string(), agent: agent.into(), symbol: symbol.into(), text });
        let n = self.journal.len();
        if n > 600 {
            self.journal.drain(0..n - 600);
        }
    }
    fn bump(&mut self, why: String) {
        self.version += 1;
        self.changelog.push(format!("v{} ({}): {why}", self.version, self.market.now().format("%Y-%m-%d")));
        let n = self.changelog.len();
        if n > 100 {
            self.changelog.drain(0..n - 100);
        }
    }
    pub fn evidence_for(&self, s: Strat) -> Stats {
        let mut st = Stats::default();
        for v in s.variants() {
            if let Some(e) = self.evidence.get(&v.id) {
                st.merge(e);
            }
        }
        st
    }

    /// Re-pick each strategy's active setting from the evidence, re-weight strategies from
    /// the live follow-ups, and rewrite the lessons. Returns what changed.
    pub fn learn(&mut self) -> Vec<String> {
        let mut changes = vec![];
        for s in Strat::ALL {
            let cur = self.active_variant(s);
            let score = |id: &str| self.evidence.get(id).map(|e| (e.shrunk(30.0), e.n)).unwrap_or((0.0, 0));
            let (cur_score, _) = score(&cur.id);
            let best = s
                .variants()
                .into_iter()
                .map(|v| {
                    let (sc, n) = score(&v.id);
                    (v, sc, n)
                })
                .filter(|(_, _, n)| *n >= 25)
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
            if let Some((v, sc, n)) = best {
                if v.id != cur.id && sc > cur_score + 0.03 {
                    let msg = format!(
                        "{}: switched to “{}” ({:+.2}R per trade over {n} trades) from “{}” ({:+.2}R)",
                        s.name(),
                        v.describe_in(s, self.market),
                        self.evidence[&v.id].avg(),
                        cur.describe_in(s, self.market),
                        self.evidence.get(&cur.id).map(|e| e.avg()).unwrap_or(0.0)
                    );
                    self.active.insert(s.key().into(), v.id.clone());
                    changes.push(msg);
                }
            }
            if let Some(l) = self.live.get(s.key()) {
                let conf = (l.n as f64 / 8.0).min(1.0);
                let w = (1.0 + 1.5 * l.ewma * conf).clamp(0.3, 1.8);
                let old = self.weight(s);
                if (w - old).abs() >= 0.1 {
                    changes.push(format!(
                        "{}: weight {:.2} → {:.2} after {} live plans (recent avg {:+.2}R)",
                        s.name(),
                        old,
                        w,
                        l.n,
                        l.ewma
                    ));
                    self.weights.insert(s.key().into(), (w * 100.0).round() / 100.0);
                }
            }
            // Lessons.
            let mut ls = vec![];
            let mut rows: Vec<(Variant, Stats)> = s.variants().into_iter().filter_map(|v| self.evidence.get(&v.id).cloned().map(|e| (v, e))).filter(|(_, e)| e.n >= 10).collect();
            rows.sort_by(|a, b| b.1.shrunk(30.0).partial_cmp(&a.1.shrunk(30.0)).unwrap());
            let all = self.evidence_for(s);
            if all.n > 0 {
                ls.push(format!("Tested {} trades so far. Overall {}.", all.n, all.line()));
            }
            if let (Some(b), Some(w)) = (rows.first(), rows.last()) {
                if rows.len() > 1 {
                    ls.push(format!("Best setting: {} ({}).", b.0.describe_in(s, self.market), b.1.line()));
                    ls.push(format!("Worst setting: {} ({}).", w.0.describe_in(s, self.market), w.1.line()));
                }
            }
            if all.long_n >= 10 && all.short_n >= 10 {
                let (la, sa) = (all.long_avg(), all.short_avg());
                if (la - sa).abs() > 0.1 {
                    ls.push(format!(
                        "{} have worked better ({:+.2}R vs {:+.2}R per trade).",
                        if la > sa { "Longs" } else { "Shorts" },
                        la.max(sa),
                        la.min(sa)
                    ));
                }
            }
            if let Some(l) = self.live.get(s.key()) {
                if l.n > 0 {
                    ls.push(format!("Live follow-ups: {} plans checked, total {:+.2}R, recent avg {:+.2}R.", l.n, l.sum_r, l.ewma));
                }
            }
            let act = self.evidence.get(&self.active_variant(s).id).cloned().unwrap_or_default();
            if act.n >= 40 && act.t() < -2.0 {
                ls.push("Loses money consistently: the lead agent will not recommend it until that changes.".into());
            }
            self.lessons.insert(s.key().into(), ls);
        }
        if !changes.is_empty() {
            for c in &changes {
                self.bump(c.clone());
            }
            for c in changes.clone() {
                self.note("Lead agent", "", format!("Playbook updated: {c}"));
            }
        }
        self.updated = format!("{} {}", self.market.now().format("%Y-%m-%d %H:%M"), self.market.tz_label());
        changes
    }
}


// ───────────────────────────── research output ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub strat: Strat,
    pub agent: String,
    pub variant: String,
    pub setting: String,
    /// All tested sessions with the active setting.
    pub all: Stats,
    /// Last 20 sessions.
    pub recent: Stats,
    /// The setting that worked best on this stock (may differ from the playbook's).
    pub best_here: String,
    pub best_here_avg: f64,
    /// Sides allowed: longs, shorts.
    pub longs: bool,
    pub shorts: bool,
    pub score: f64,
    pub eligible: bool,
    pub observations: Vec<String>,
    pub today: Plan,
    pub last_trades: Vec<Trade>,
    pub equity: Vec<f64>,
    /// Out-of-sample trades of the walk-forward procedure.
    #[serde(default)]
    pub n_oos: usize,
    #[serde(default)]
    pub oos: Stats,
    /// t-statistic of the out-of-sample mean R.
    #[serde(default)]
    pub oos_t: f64,
    /// One-sided p-value of that mean, Bonferroni-adjusted for every variant × side tried.
    #[serde(default)]
    pub p_adj: f64,
    #[serde(default)]
    pub method: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Plan {
    /// "triggered", "closed", "armed", "conditional", "none"
    pub status: String,
    pub long: Option<bool>,
    pub entry: Option<f64>,
    pub stop: Option<f64>,
    pub target: Option<f64>,
    pub exit: String,
    pub steps: String,
    pub result_r: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Long,
    Short,
    /// Conditional plan: a side is chosen by the open.
    Either,
    NoTrade,
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Long => "BUY",
            Verdict::Short => "SHORT",
            Verdict::Either => "SETUP",
            Verdict::NoTrade => "NO TRADE",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Advice {
    pub symbol: String,
    pub price: f64,
    pub prev_close: f64,
    pub atr: f64,
    pub days: usize,
    pub verdict: Verdict,
    pub confidence: u8,
    pub headline: String,
    pub best: Option<Strat>,
    pub plan: Plan,
    pub why: Vec<String>,
    pub findings: Vec<Finding>,
    pub error: Option<String>,
    /// Market the stock trades on (US or ASX).
    #[serde(default)]
    pub market: Market,
    /// Session the plan is for, e.g. "Tue 2026-12-08".
    #[serde(default)]
    pub for_day: String,
    /// Out-of-sample trades behind the pick (0 = no pick).
    #[serde(default)]
    pub n_oos: usize,
    /// How the confidence was computed.
    #[serde(default)]
    pub method: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FollowUp {
    pub date: String,
    pub symbol: String,
    pub strategy: String,
    pub outcome: String,
    pub r: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QuantReport {
    pub generated: String,
    /// Session the plans are for, e.g. "Mon 2026-12-07".
    pub for_day: String,
    pub in_session: bool,
    pub playbook_version: u32,
    /// Playbook version per market key ("us", "asx").
    #[serde(default)]
    pub playbooks: BTreeMap<String, u32>,
    pub stocks: Vec<Advice>,
    pub followups: Vec<FollowUp>,
    pub changes: Vec<String>,
    /// How confidence is computed ([`METHOD`]).
    #[serde(default)]
    pub method: String,
}

impl QuantReport {
    fn path() -> Option<PathBuf> {
        crate::config::Config::data_dir().map(|d| d.join("quant.json"))
    }
    pub fn load() -> Option<Self> {
        serde_json::from_str(&std::fs::read_to_string(Self::path()?).ok()?).ok()
    }
    pub fn save(&self) -> Result<()> {
        crate::store::record_changed("quant_plans", "", "", &serde_json::to_value(self)?);
        if let Some(p) = Self::path() {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        }
        Ok(())
    }
    pub fn get(&self, symbol: &str) -> Option<&Advice> {
        let b = crate::market::qsym(symbol);
        self.stocks.iter().find(|a| a.symbol == b)
    }
}

fn next_session(after: NaiveDate) -> NaiveDate {
    let mut d = after.succ_opt().unwrap_or(after);
    while matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
        d = d.succ_opt().unwrap_or(d);
    }
    d
}

/// The plan a strategy gives for the coming (or current) session.
fn plan_today(mk: Market, s: Strat, v: &Variant, ctx: &Ctx, today: Option<&Day>, longs: bool, shorts: bool) -> Plan {
    let atr = ctx.atr;
    let pc = ctx.prev_close;
    let tz = mk.tz_label();
    let flat = format!("{} {tz}", mk.hm(mk.flat_slot(), true));
    let p2 = |x: f64| fmt_px(x);
    let side_txt = match (longs, shorts) {
        (true, false) => " (longs only: shorts have not worked on this stock)",
        (false, true) => " (shorts only: longs have not worked on this stock)",
        _ => "",
    };
    if let Some(d) = today {
        let trades: Vec<Trade> = simulate(s, v, d, ctx).into_iter().filter(|t| (t.long && longs) || (!t.long && shorts)).collect();
        if let Some(t) = trades.iter().find(|t| t.open).or(trades.last()) {
            let side = if t.long { "Bought" } else { "Shorted" };
            return Plan {
                status: if t.open { "triggered".into() } else { "closed".into() },
                long: Some(t.long),
                entry: Some(t.entry),
                stop: Some(t.stop),
                target: t.target,
                exit: if t.open { format!("{flat} at the latest") } else { format!("{} at {}", t.exit_why, t.exit_time) },
                steps: if t.open {
                    format!("{side} at {} ({} {tz}). Stop {}{}; out by {flat}.", p2(t.entry), t.entry_time, p2(t.stop), t.target.map(|x| format!(", target {}", p2(x))).unwrap_or_default())
                } else {
                    format!("{side} at {} ({} {tz}), {} at {}: {:+.2}R. Today's trade for this strategy is done.", p2(t.entry), t.entry_time, t.exit_why, p2(t.exit), t.r)
                },
                result_r: (!t.open).then_some(t.r),
            };
        }
    }
    let started = today.is_some();
    let o = today.map(|d| d.open());
    let mut p = Plan { status: "conditional".into(), exit: flat.clone(), ..Default::default() };
    let tick_txt = if mk == Market::Us { "1¢" } else { "one tick" };
    match s {
        Strat::Orb => {
            let k = v.a as usize;
            let mins = k * 5;
            if let Some(d) = today.filter(|d| d.bars.len() >= k) {
                let rng = &d.bars[..k];
                let hi = rng.iter().map(|b| b.h).fold(f64::MIN, f64::max);
                let lo = rng.iter().map(|b| b.l).fold(f64::MAX, f64::min);
                let long = rng[k - 1].c > d.open();
                if (long && !longs) || (!long && !shorts) {
                    p.status = "none".into();
                    p.steps = format!("The {mins}-min range closed {}: that side is off for this stock. No trade.", if long { "up" } else { "down" });
                    return p;
                }
                let entry = if long { hi + mk.tick(hi) } else { lo - mk.tick(lo) };
                let stop = if long { entry - v.b * atr } else { entry + v.b * atr };
                p.status = "armed".into();
                p.long = Some(long);
                p.entry = Some(px(entry));
                p.stop = Some(px(stop));
                p.steps = format!(
                    "{}-min range {}–{} closed {}. {} stop order at {}, stop {} ({:.2}×ATR), no target: exit {flat}. Cancel if not filled by {}.",
                    mins,
                    p2(lo),
                    p2(hi),
                    if long { "up" } else { "down" },
                    if long { "Buy" } else { "Sell-short" },
                    p2(entry),
                    p2(stop),
                    v.b,
                    mk.hm(mk.flat_slot(), false)
                );
            } else {
                p.steps = format!(
                    "Mark the high and low of the first {mins} minutes ({}–{}{}). If that range closes above the open, buy {tick_txt} above its high; if below, short {tick_txt} under its low{side_txt}. Stop {} away ({:.2}×ATR of {}){}. No target: exit {flat}.",
                    mk.hm(0, false),
                    mk.hm(k - 1, true),
                    if mk == Market::Asx { ", counted from the stock's own staggered open" } else { "" },
                    p2(v.b * atr),
                    v.b,
                    p2(atr),
                    if v.c > 0.0 { format!(". Only if volume in those minutes is at least normal (≈{} shares)", shares(ctx.vol[..k].iter().sum::<f64>())) } else { String::new() }
                );
            }
        }
        Strat::Noise => {
            let t30 = mk.hm(5, true);
            let rf_up = o.map(|o| o.max(pc)).unwrap_or(pc);
            let rf_dn = o.map(|o| o.min(pc)).unwrap_or(pc);
            let up = rf_up * (1.0 + v.a * ctx.sigma[5]);
            let dn = rf_dn * (1.0 - v.a * ctx.sigma[5]);
            p.entry = None;
            p.steps = format!(
                "At each half hour from {t30}: buy if price is above the upper noise boundary (≈{} at {t30}{}), short if below the lower one (≈{}){side_txt}. The boundaries widen through the day. Trail the stop at {}; exit {flat}.",
                p2(up),
                if started { "" } else { ", using yesterday's close until the open is known" },
                p2(dn),
                if v.b == 0.0 { "the boundary or VWAP, whichever is tighter" } else { "VWAP" }
            );
            if started {
                p.status = "armed".into();
            }
        }
        Strat::Vwap => {
            p.steps = format!(
                "From {} {tz}: be long while 5-min bars close above VWAP{}, short while they close below{side_txt}. Stop 0.1×ATR ({}) beyond VWAP; exit on a close back through VWAP or at {flat}. At most 3 trades.",
                mk.hm(v.a as usize, false),
                if v.b > 0.0 { " and above the open" } else { "" },
                p2(0.1 * atr)
            );
            if started {
                p.status = "armed".into();
            }
        }
        Strat::Gap => {
            let up = pc * (1.0 + v.a / 100.0);
            let dn = pc * (1.0 - v.a / 100.0);
            if let Some(o) = o {
                let gap = (o / pc - 1.0) * 100.0;
                if gap.abs() < v.a {
                    p.status = "none".into();
                    p.steps = format!("Opened {gap:+.1}% from yesterday's close: under the {:.0}% gap this strategy needs. No trade today.", v.a);
                    return p;
                }
                p.status = "armed".into();
            }
            p.steps = if v.b == 0.0 {
                format!(
                    "If it opens ≥{:.0}% up (above {}): after {} buy a break of the first 15-min high, stop at its low. If it opens ≥{:.0}% down (below {}): short a break of the 15-min low, stop at its high{side_txt}. Entries until {}; exit {flat}.",
                    v.a, p2(up), mk.hm(3, false), v.a, p2(dn), mk.hm(18, false)
                )
            } else {
                format!(
                    "If it opens ≥{:.0}% up (above {}) and then breaks below its first 15-min low: short, stop at the 15-min high, target yesterday's close {}. Mirror for a ≥{:.0}% gap down (below {}){side_txt}. Entries until {}; exit {flat}.",
                    v.a, p2(up), p2(pc), v.a, p2(dn), mk.hm(18, false)
                )
            };
        }
        Strat::LastHalf => {
            let (t330, t30) = (mk.hm(mk.last_half_slot(), false), mk.hm(5, true));
            let th = v.a / 100.0;
            let (hi, lo) = (pc * (1.0 + th), pc * (1.0 - th));
            p.steps = format!(
                "At {t330} {tz}: if the {t30} price was above {}, {}; if it was below {}, {}{side_txt}. Stop 0.25×ATR ({}); exit at the close.",
                p2(hi),
                if v.b == 0.0 { "buy" } else { "short" },
                p2(lo),
                if v.b == 0.0 { "short" } else { "buy" },
                p2(0.25 * atr)
            );
            p.exit = format!("the close (16:00 {tz}{})", if mk == Market::Asx { ", closing auction ~16:10" } else { "" });
            if let Some(d) = today {
                if let Some(i10) = d.index_of_slot(5) {
                    let r1 = d.bars[i10].c / pc - 1.0;
                    if r1.abs() < th || r1 == 0.0 {
                        p.status = "none".into();
                        p.steps = format!("{t30} move was {:+.2}%, under the {:.1}% this setting needs. No trade today.", r1 * 100.0, v.a);
                        return p;
                    }
                    let long = if v.b == 0.0 { r1 > 0.0 } else { r1 < 0.0 };
                    if (long && !longs) || (!long && !shorts) {
                        p.status = "none".into();
                        p.steps = "Today's signal is on the side that has not worked for this stock. No trade.".into();
                        return p;
                    }
                    p.status = "armed".into();
                    p.long = Some(long);
                    p.steps = format!(
                        "{t30} move {:+.2}% → {} at {t330} {tz}, stop 0.25×ATR ({}) from the entry, exit at the close.",
                        r1 * 100.0,
                        if long { "buy" } else { "short" },
                        p2(0.25 * atr)
                    );
                }
            }
        }
        Strat::MeanRev => {
            p.steps = format!(
                "Between {} and {} {tz}: buy when a 5-min bar closes below the lower Bollinger band with RSI(2) under {:.0}; short above the upper band with RSI(2) over {:.0}{side_txt}. Exit at the middle band, stop {:.1}×ATR ({}); out by {flat}. At most 2 trades.",
                mk.hm(6, false),
                mk.hm(mk.late_slot(), false),
                v.a,
                100.0 - v.a,
                v.b,
                p2(v.b * atr)
            );
            if started {
                p.status = "armed".into();
            }
        }
    }
    p
}

// ───────────────────────────── walk-forward selection ─────────────────────────────

/// Sessions the variant and side are chosen on, then the sessions they are scored on, and the
/// step between windows.
pub const WF_CHOOSE: usize = 30;
pub const WF_SCORE: usize = 5;
pub const WF_STEP: usize = 5;
/// Fewest out-of-sample trades before a strategy can be recommended.
pub const MIN_OOS: usize = 20;
/// How confidence is computed, as written to quant.json.
pub const METHOD: &str = "walk-forward: variant and side chosen on 30 sessions, scored on the next 5, rolling by 5; confidence from the out-of-sample t-stat with a Bonferroni haircut for every variant × side tried";

/// Which sides a choice trades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sides {
    Both,
    Long,
    Short,
}

impl Sides {
    pub const ALL: [Sides; 3] = [Sides::Both, Sides::Long, Sides::Short];
    fn takes(self, long: bool) -> bool {
        match self {
            Sides::Both => true,
            Sides::Long => long,
            Sides::Short => !long,
        }
    }
    fn flags(self) -> (bool, bool) {
        (self != Sides::Short, self != Sides::Long)
    }
}

/// Choices tried across every strategy (variants × side settings): the Bonferroni count.
pub fn trials() -> usize {
    Strat::ALL.iter().map(|s| s.variants().len()).sum::<usize>() * Sides::ALL.len()
}

/// The best (variant index, sides) on sessions `days` of `per[v][k]`, by average R shrunk
/// toward zero (`shrunk(5)`) with at least 3 trades; None when no choice made money.
pub fn choose(per: &[Vec<Vec<Trade>>], days: std::ops::Range<usize>) -> Option<(usize, Sides)> {
    let mut best: Option<(usize, Sides, f64)> = None;
    for (v, by_day) in per.iter().enumerate() {
        for sd in Sides::ALL {
            let mut st = Stats::default();
            for k in days.clone() {
                for t in by_day.get(k).into_iter().flatten().filter(|t| sd.takes(t.long)) {
                    st.add(t);
                }
            }
            let sc = st.shrunk(5.0);
            if st.n >= 3 && sc > 0.0 && best.is_none_or(|b| sc > b.2) {
                best = Some((v, sd, sc));
            }
        }
    }
    best.map(|b| (b.0, b.1))
}

/// Out-of-sample stats of the choose-then-trade procedure over `per[v][k]` (k = session):
/// choose on [start, start + WF_CHOOSE), trade the choice on the next WF_SCORE sessions,
/// step WF_STEP. A window whose best choice lost money sits out.
pub fn walk_forward(per: &[Vec<Vec<Trade>>], n_days: usize) -> Stats {
    let mut oos = Stats::default();
    let mut start = 0;
    while start + WF_CHOOSE < n_days {
        let (from, to) = (start + WF_CHOOSE, (start + WF_CHOOSE + WF_SCORE).min(n_days));
        if let Some((v, sd)) = choose(per, start..from) {
            for k in from..to {
                for t in per[v].get(k).into_iter().flatten().filter(|t| sd.takes(t.long)) {
                    oos.add(t);
                }
            }
        }
        start += WF_STEP;
    }
    oos
}

/// Standard normal CDF (Abramowitz-Stegun 7.1.26, error < 1.5e-7).
pub fn norm_cdf(x: f64) -> f64 {
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * z);
    let y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * (-z * z).exp();
    if x >= 0.0 { 0.5 * (1.0 + y) } else { 0.5 * (1.0 - y) }
}

/// One-sided p-value of a positive mean R, Bonferroni-adjusted for `m` choices.
pub fn p_adjusted(t: f64, m: usize) -> f64 {
    ((1.0 - norm_cdf(t)) * m.max(1) as f64).min(1.0)
}

/// Confidence (5-95) from the adjusted p-value: 5 when the out-of-sample record is
/// indistinguishable from luck after the haircut, 95 when it is not luck at any sensible level.
pub fn confidence_of(p_adj: f64) -> u8 {
    (5.0 + 90.0 * (1.0 - p_adj.clamp(0.0, 1.0))).round().clamp(5.0, 95.0) as u8
}

/// Run every agent on one stock's sessions. Adds new sessions to the memory's evidence.
///
/// The variant and side are picked walk-forward ([`walk_forward`]): only the out-of-sample
/// trades count toward eligibility and confidence. Today's plan uses the pick on the latest
/// [`WF_CHOOSE`] sessions, the same rule the out-of-sample record measured.
fn study(symbol: &str, days: &[Day], mem: &mut Memory, today: Option<&Day>, today_ctx: &Ctx) -> Vec<Finding> {
    let complete: Vec<usize> = (0..days.len()).filter(|&i| days[i].complete).collect();
    let seen = mem.seen.get(symbol).cloned().unwrap_or_default();
    let recent_from = complete.len().saturating_sub(RECENT);
    let m = trials();
    let mut out = vec![];
    for s in Strat::ALL {
        let variants = s.variants();
        // Trades per variant per session.
        let mut per: Vec<Vec<Vec<Trade>>> = vec![];
        let mut best_here = (String::new(), f64::MIN);
        for v in &variants {
            let mut st = Stats::default();
            let mut new_ev = Stats::default();
            let mut by_day = vec![];
            for &i in &complete {
                let ts = match ctx_for(days, i) {
                    Some(ctx) => simulate(s, v, &days[i], &ctx),
                    None => vec![],
                };
                for t in &ts {
                    st.add(t);
                    if days[i].date.to_string() > seen {
                        new_ev.add(t);
                    }
                }
                by_day.push(ts);
            }
            if new_ev.n > 0 {
                mem.evidence.entry(v.id.clone()).or_default().merge(&new_ev);
            }
            if st.n >= 6 && st.shrunk(10.0) > best_here.1 {
                best_here = (v.id.clone(), st.shrunk(10.0));
            }
            per.push(by_day);
        }
        let n_days = complete.len();
        let oos = walk_forward(&per, n_days);
        // Today's choice: the same rule on the latest sessions.
        let pick = choose(&per, n_days.saturating_sub(WF_CHOOSE)..n_days);
        let (vi, sides) = match pick {
            Some(p) => p,
            None => (variants.iter().position(|v| v.id == mem.active_variant(s).id).unwrap_or(0), Sides::Both),
        };
        let chosen = variants[vi].clone();
        let (longs, shorts) = sides.flags();
        let mut act_all = Stats::default();
        let mut act_recent = Stats::default();
        let mut trades_act: Vec<Trade> = vec![];
        for (k, ts) in per[vi].iter().enumerate() {
            for t in ts.iter().filter(|t| sides.takes(t.long)) {
                act_all.add(t);
                if k >= recent_from {
                    act_recent.add(t);
                }
                trades_act.push(t.clone());
            }
        }
        let w = mem.weight(s);
        let global = mem.evidence.get(&chosen.id).cloned().unwrap_or_default();
        let global_bad = global.n >= 40 && global.t() < -2.0;
        let oos_t = oos.t();
        let p_adj = p_adjusted(oos_t, m);
        let score = oos.shrunk(8.0) * w;
        let enough = oos.n >= MIN_OOS;
        let eligible = enough && oos.avg() > 0.05 && oos.pf() > 1.15 && !global_bad && score > 0.02;
        // Observations in plain words.
        let mut obs = vec![];
        if act_all.n == 0 && oos.n == 0 {
            obs.push(format!("No {} setups in the last {} sessions.", s.name().to_lowercase(), complete.len()));
        } else {
            obs.push(format!("Out of sample (walk-forward): {}; adjusted p = {p_adj:.2} after {m} choices.", oos.line()));
            if !enough {
                obs.push(format!("Insufficient evidence: {} out-of-sample trades, {MIN_OOS} needed.", oos.n));
            }
            if pick.is_some() {
                obs.push(format!("Current pick ({}{}), in sample: {}.", chosen.describe_in(s, mem.market), match sides {
                    Sides::Long => ", longs only",
                    Sides::Short => ", shorts only",
                    Sides::Both => "",
                }, act_all.line()));
            } else {
                obs.push(format!("No setting made money over the last {WF_CHOOSE} sessions: sitting out."));
            }
            if act_recent.n > 0 {
                obs.push(format!("Last {RECENT} sessions: {}.", act_recent.line()));
            }
            if !best_here.0.is_empty() && best_here.0 != chosen.id {
                let bv = s.variant(&best_here.0);
                obs.push(format!("Over all sessions “{}” did best in sample; the pick follows the latest {WF_CHOOSE} sessions only.", bv.describe_in(s, mem.market)));
            }
            if global_bad {
                obs.push(format!("Across all stocks studied this setting loses (t = {:.1}); not recommended.", global.t()));
            }
            if w < 0.95 || w > 1.05 {
                obs.push(format!("Learned weight {w:.2} from how its past plans did."));
            }
        }
        let today_plan = plan_today(mem.market, s, &chosen, today_ctx, today, longs, shorts);
        let mut eq = vec![];
        let mut cum = 0.0;
        for t in &trades_act {
            cum += t.r;
            eq.push((cum * 100.0).round() / 100.0);
        }
        let last_trades = trades_act.iter().rev().take(8).cloned().collect();
        out.push(Finding {
            strat: s,
            agent: s.agent().into(),
            variant: chosen.id.clone(),
            setting: chosen.describe_in(s, mem.market),
            all: act_all,
            recent: act_recent,
            best_here: best_here.0.clone(),
            best_here_avg: if best_here.1 == f64::MIN { 0.0 } else { best_here.1 },
            longs,
            shorts,
            score,
            eligible,
            observations: obs,
            today: today_plan,
            last_trades,
            equity: eq,
            n_oos: oos.n,
            oos_t: (oos_t * 100.0).round() / 100.0,
            p_adj: (p_adj * 1000.0).round() / 1000.0,
            oos,
            method: METHOD.into(),
        });
    }
    if let Some(&last) = complete.last() {
        mem.seen.insert(symbol.to_string(), days[last].date.to_string());
    }
    out
}

/// Check the plans given on earlier sessions against what the stock did.
fn follow_up(mem: &mut Memory, symbol: &str, days: &[Day]) -> Vec<FollowUp> {
    let mut out = vec![];
    let mut learned = vec![];
    for c in mem.calls.iter_mut().filter(|c| !c.done && c.symbol == symbol) {
        let Some(i) = days.iter().position(|d| d.date.to_string() == c.date && d.complete) else { continue };
        let Some(ctx) = ctx_for(days, i) else {
            c.done = true;
            c.outcome = "not enough history to check".into();
            continue;
        };
        let v = c.strat.variant(&c.variant);
        let trades: Vec<Trade> = simulate(c.strat, &v, &days[i], &ctx).into_iter().filter(|t| c.side.map(|s| s == t.long).unwrap_or(true)).collect();
        c.done = true;
        if trades.is_empty() {
            c.outcome = "did not trigger".into();
        } else {
            let r: f64 = trades.iter().map(|t| t.r).sum();
            c.r = Some((r * 100.0).round() / 100.0);
            let t = &trades[0];
            c.outcome = format!("{} {} → {} {}: {r:+.2}R", if t.long { "bought" } else { "shorted" }, fmt_px(t.entry), t.exit_why, fmt_px(t.exit));
            learned.push((c.strat, r));
        }
        out.push(FollowUp { date: c.date.clone(), symbol: c.symbol.clone(), strategy: c.strat.name().into(), outcome: c.outcome.clone(), r: c.r });
    }
    for (s, r) in learned {
        let l = mem.live.entry(s.key().into()).or_default();
        l.n += 1;
        l.sum_r += r;
        l.ewma = if l.n == 1 { r } else { 0.8 * l.ewma + 0.2 * r };
    }
    for f in &out {
        mem.note("Lead agent", symbol, format!("Follow-up {}: {} plan {}.", f.date, f.strategy, f.outcome));
    }
    out
}

/// Pick the plan for one stock from its findings.
fn advise(symbol: &str, days: &[Day], findings: Vec<Finding>, ctx: &Ctx, price: f64) -> Advice {
    let mut ranked: Vec<&Finding> = findings.iter().filter(|f| f.eligible && f.today.status != "none").collect();
    ranked.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
    // A plan that already triggered today beats an untriggered one of similar score.
    let pick = ranked
        .iter()
        .find(|f| f.today.status == "triggered" && f.score >= ranked[0].score * 0.6)
        .or(ranked.first())
        .copied();
    let mut why = vec![];
    let (verdict, confidence, headline, best, plan) = match pick {
        Some(f) => {
            // Out of sample only, deflated for every choice tried (see METHOD).
            let conf = confidence_of(f.p_adj);
            let verdict = match (f.today.long, f.longs, f.shorts) {
                (Some(true), _, _) => Verdict::Long,
                (Some(false), _, _) => Verdict::Short,
                (None, true, false) => Verdict::Long,
                (None, false, true) => Verdict::Short,
                _ => Verdict::Either,
            };
            why.push(format!("{} ({}): out of sample {} (t = {:.2}, adjusted p = {:.2}).", f.strat.name(), f.setting, f.oos.line(), f.oos_t, f.p_adj));
            why.push(format!("In sample, current pick: {}.", f.all.line()));
            if f.recent.n > 0 {
                why.push(format!("Last {RECENT} sessions: {}.", f.recent.line()));
            }
            for g in ranked.iter().filter(|g| g.strat != f.strat).take(2) {
                why.push(format!("Also works here: {} (out of sample {}).", g.strat.name(), g.oos.line()));
            }
            let losers: Vec<&str> = findings.iter().filter(|g| g.all.n >= 6 && g.all.avg() < -0.05).map(|g| g.strat.name()).collect();
            if !losers.is_empty() {
                why.push(format!("Avoid on this stock: {}.", losers.join(", ")));
            }
            let h = match f.today.status.as_str() {
                "triggered" => format!("{} is live: {}", f.strat.name(), f.today.steps),
                "closed" => format!("{}: {}", f.strat.name(), f.today.steps),
                _ => format!("Use {}: {}", f.strat.name(), f.today.steps),
            };
            (verdict, conf, h, Some(f.strat), f.today.clone())
        }
        None => {
            why.push(format!("None of the six strategies has a positive out-of-sample record of at least {MIN_OOS} trades on this stock (insufficient evidence or no edge)."));
            for f in findings.iter().filter(|f| f.n_oos > 0) {
                why.push(format!("{}: out of sample {}.", f.strat.name(), f.oos.line()));
            }
            (Verdict::NoTrade, 0, "No edge found: skip it today, or trade it only with a plan of your own.".into(), None, Plan { status: "none".into(), ..Default::default() })
        }
    };
    let n_oos = best.and_then(|b| findings.iter().find(|f| f.strat == b)).map(|f| f.n_oos).unwrap_or(0);
    Advice {
        n_oos,
        method: METHOD.into(),
        symbol: symbol.into(),
        price,
        prev_close: r2(ctx.prev_close),
        atr: r2(ctx.atr),
        days: days.iter().filter(|d| d.complete).count(),
        verdict,
        confidence,
        headline,
        best,
        plan,
        why,
        findings,
        error: None,
        market: days.first().map(|d| d.mk).unwrap_or_default(),
        for_day: String::new(),
    }
}

/// One market's part of a run.
struct MarketRun {
    stocks: Vec<Advice>,
    followups: Vec<FollowUp>,
    changes: Vec<String>,
    for_day: String,
    in_session: bool,
    version: u32,
}

/// Research the given stocks and write today's plans. US and ASX stocks are studied with
/// their own playbooks (each market learns separately). Updates and saves the memories.
pub async fn run(http: &reqwest::Client, symbols: &[String]) -> Result<QuantReport> {
    let syms: Vec<String> = {
        let mut seen = HashSet::new();
        symbols.iter().map(|s| crate::market::qsym(s)).filter(|s| !s.is_empty() && seen.insert(s.clone())).collect()
    };
    let mut rep = QuantReport { generated: format!("{} ET", Market::Us.now().format("%Y-%m-%d %H:%M")), method: METHOD.into(), ..Default::default() };
    let mut days_txt = vec![];
    for mk in Market::ALL {
        let group: Vec<String> = syms.iter().filter(|s| Market::of(s) == mk).cloned().collect();
        if group.is_empty() {
            continue;
        }
        let r = run_market(http, mk, &group).await?;
        let tag = |c: String| if mk == Market::Us { c } else { format!("{}: {c}", mk.name()) };
        rep.stocks.extend(r.stocks);
        rep.followups.extend(r.followups);
        rep.changes.extend(r.changes.into_iter().map(tag));
        rep.in_session |= r.in_session;
        rep.playbooks.insert(mk.key().into(), r.version);
        if mk == Market::Us || rep.playbook_version == 0 {
            rep.playbook_version = r.version;
        }
        days_txt.push(if mk == Market::Us { r.for_day } else { format!("{} {}", mk.name(), r.for_day) });
    }
    rep.for_day = days_txt.join(" · ");
    rep.stocks.sort_by(|a, b| {
        let ra = if a.verdict == Verdict::NoTrade { 1 } else { 0 };
        let rb = if b.verdict == Verdict::NoTrade { 1 } else { 0 };
        ra.cmp(&rb).then(b.confidence.cmp(&a.confidence))
    });
    rep.save()?;
    Ok(rep)
}

async fn run_market(http: &reqwest::Client, mk: Market, syms: &[String]) -> Result<MarketRun> {
    let mut mem = Memory::load_for(mk);
    let fetched: Vec<(String, Result<Vec<Bar>>)> = stream::iter(syms.iter().cloned())
        .map(|s| async move {
            // Yahoo serves 60 days of 5-minute bars; the archive adds every session saved before.
            let r = bars::fetch_with_archive(http, &s, "5m", "60d", bars::ARCHIVE_DAYS).await;
            (s, r)
        })
        .buffered(4)
        .collect()
        .await;
    let today = mk.now().date_naive();
    let mut stocks = vec![];
    let mut followups = vec![];
    let mut for_day = String::new();
    let mut in_session = false;
    // Phase 1: check earlier plans and add the new sessions to the evidence, for every stock,
    // then let the playbook learn before anything is advised.
    let mut parsed: Vec<(String, Result<Vec<Day>, String>)> = vec![];
    for (sym, r) in fetched {
        let days = match r {
            Ok(b) => sessions(&b, mk),
            Err(e) => {
                parsed.push((sym, Err(format!("{e:#}"))));
                continue;
            }
        };
        if days.len() < 8 {
            parsed.push((sym, Err("not enough 5-minute history".into())));
            continue;
        }
        followups.extend(follow_up(&mut mem, &sym, &days));
        let study_days: Vec<Day> = days.iter().filter(|d| d.complete).cloned().collect();
        if let Some(ctx) = ctx_for(&days, days.len()) {
            let _ = study(&sym, &study_days, &mut mem, None, &ctx);
        }
        parsed.push((sym, Ok(days)));
    }
    let changes = mem.learn();
    // Phase 2: every agent studies each stock with the updated playbook; the lead agent plans.
    for (sym, r) in parsed {
        let days = match r {
            Ok(d) => d,
            Err(e) => {
                stocks.push(error_advice(&sym, mk, e));
                continue;
            }
        };
        // Today's session (in progress) or the next one.
        let last = days.last().unwrap();
        let (today_day, ctx_idx, plan_date) = if last.date == today && !last.complete {
            (Some(last), days.len() - 1, today)
        } else {
            (None, days.len(), if last.date >= today { next_session(last.date) } else if matches!(today.weekday(), Weekday::Sat | Weekday::Sun) { next_session(today) } else { today })
        };
        in_session |= today_day.is_some();
        for_day = plan_date.format("%a %Y-%m-%d").to_string();
        let Some(ctx) = ctx_for(&days, ctx_idx) else {
            stocks.push(error_advice(&sym, mk, "not enough history".into()));
            continue;
        };
        let study_days: Vec<Day> = days.iter().filter(|d| d.complete).cloned().collect();
        let findings = study(&sym, &study_days, &mut mem, today_day, &ctx);
        let price = last.close();
        let mut adv = advise(&sym, &days, findings, &ctx, px(price));
        adv.for_day = for_day.clone();
        // Journal: each agent's main observation for this stock.
        let mut notes = vec![];
        for f in &adv.findings {
            if let Some(o) = f.observations.first() {
                mem.note(f.agent.as_str(), &sym, o.clone());
            }
            if f.eligible {
                notes.push(format!("{} works out of sample ({:+.2}R/trade, {} trades).", f.strat.name(), f.oos.avg(), f.oos.n));
            } else if f.all.n >= 6 && f.all.avg() < -0.05 {
                notes.push(format!("{} loses ({:+.2}R/trade).", f.strat.name(), f.all.avg()));
            }
        }
        mem.stock_notes.insert(sym.clone(), notes);
        mem.note("Lead agent", &sym, format!("{} ({}%): {}", adv.verdict.label(), adv.confidence, adv.headline));
        // Remember the plan so it can be checked after the session.
        if let Some(b) = adv.best {
            let f = adv.findings.iter().find(|f| f.strat == b).unwrap();
            let date = plan_date.to_string();
            mem.calls.retain(|c| !(c.date == date && c.symbol == sym && !c.done));
            mem.calls.push(Call {
                date,
                symbol: sym.clone(),
                strat: b,
                variant: f.variant.clone(),
                side: match (f.longs, f.shorts) {
                    (true, false) => Some(true),
                    (false, true) => Some(false),
                    _ => None,
                },
                done: false,
                r: None,
                outcome: String::new(),
            });
        }
        stocks.push(adv);
    }
    // Forget calls that could not be checked within 10 days.
    let cutoff = (today - chrono::Duration::days(10)).to_string();
    mem.calls.retain(|c| c.done || c.date >= cutoff);
    let n = mem.calls.len();
    if n > 500 {
        mem.calls.drain(0..n - 500);
    }
    mem.learn();
    mem.save()?;
    Ok(MarketRun { stocks, followups, changes, for_day, in_session, version: mem.version })
}

fn error_advice(sym: &str, mk: Market, e: String) -> Advice {
    Advice {
        symbol: sym.into(),
        price: 0.0,
        prev_close: 0.0,
        atr: 0.0,
        days: 0,
        verdict: Verdict::NoTrade,
        confidence: 0,
        headline: "Could not research this stock.".into(),
        best: None,
        plan: Plan::default(),
        why: vec![],
        findings: vec![],
        error: Some(e),
        market: mk,
        for_day: String::new(),
        n_oos: 0,
        method: METHOD.into(),
    }
}

/// Study one stock with the market's current playbook, without changing the memory or the
/// saved report (for trade ideas you ask about).
pub async fn study_one(http: &reqwest::Client, symbol: &str) -> Result<Advice> {
    let sym = crate::market::qsym(symbol);
    let mk = Market::of(&sym);
    let mut mem = Memory::load_for(mk);
    let b = bars::fetch_with_archive(http, &sym, "5m", "60d", bars::ARCHIVE_DAYS).await?;
    let days = sessions(&b, mk);
    if days.len() < 8 {
        anyhow::bail!("not enough 5-minute history");
    }
    let today = mk.now().date_naive();
    let last = days.last().unwrap();
    let (today_day, ctx_idx, plan_date) = if last.date == today && !last.complete {
        (Some(last), days.len() - 1, today)
    } else {
        (None, days.len(), if last.date >= today { next_session(last.date) } else if matches!(today.weekday(), Weekday::Sat | Weekday::Sun) { next_session(today) } else { today })
    };
    let ctx = ctx_for(&days, ctx_idx).ok_or_else(|| anyhow::anyhow!("not enough history"))?;
    let study_days: Vec<Day> = days.iter().filter(|d| d.complete).cloned().collect();
    let findings = study(&sym, &study_days, &mut mem, today_day, &ctx);
    let mut adv = advise(&sym, &days, findings, &ctx, px(last.close()));
    adv.for_day = plan_date.format("%a %Y-%m-%d").to_string();
    Ok(adv)
}

/// Symbols to study: the selection if any, else My stocks.
pub fn selected(cfg: &crate::config::Config) -> Vec<String> {
    let mine: Vec<String> = cfg.my_stocks().iter().map(|s| crate::market::qsym(s)).collect();
    let sel: Vec<String> = cfg.quant.selected.iter().map(|s| crate::market::qsym(s)).filter(|s| mine.contains(s)).collect();
    let mut v = if sel.is_empty() { mine } else { sel };
    v.truncate(cfg.quant.max_stocks.max(1));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Build `n` synthetic sessions of 78 five-minute bars, trending by `drift` per bar.
    fn days(n: usize, drift: f64) -> Vec<Day> {
        let mut bars = vec![];
        // 2026-11-02 (Monday) 9:30 ET = 14:30 UTC.
        let start = chrono::Utc.with_ymd_and_hms(2026, 11, 2, 14, 30, 0).unwrap().timestamp();
        let mut p = 100.0;
        let mut day = 0;
        let mut k = 0;
        while k < n {
            let t0 = start + day * 86400;
            let wd = chrono::Utc.timestamp_opt(t0, 0).unwrap().weekday();
            day += 1;
            if matches!(wd, Weekday::Sat | Weekday::Sun) {
                continue;
            }
            for s in 0..78 {
                let wig = if s % 2 == 0 { 0.05 } else { -0.03 };
                let o = p;
                p += drift + wig;
                bars.push(Bar { t: t0 + s * 300, o, h: o.max(p) + 0.05, l: o.min(p) - 0.05, c: p, v: 1000.0 + s as f64 });
            }
            k += 1;
        }
        sessions(&bars, Market::Us)
    }

    #[test]
    fn sessions_split_and_complete() {
        let d = days(10, 0.01);
        assert_eq!(d.len(), 10);
        assert!(d.iter().all(|x| x.complete && x.bars.len() == 78 && x.slot[0] == 0));
    }

    #[test]
    fn trend_days_reward_momentum() {
        let d = days(30, 0.02);
        let mut orb = Stats::default();
        for i in 6..d.len() {
            let ctx = ctx_for(&d, i).unwrap();
            for t in simulate(Strat::Orb, &Strat::Orb.variants()[2], &d[i], &ctx) {
                orb.add(&t);
            }
        }
        assert!(orb.n > 10, "{orb:?}");
        assert!(orb.avg() > 0.0, "{orb:?}");
        assert!(orb.long_n == orb.n);
    }

    #[test]
    fn memory_learns_and_versions() {
        let mut m = Memory::default();
        let s = Strat::Orb;
        let alt = s.variants()[3].id.clone();
        let mut good = Stats::default();
        for _ in 0..60 {
            good.add_r(0.4, true);
        }
        m.evidence.insert(alt.clone(), good);
        let mut bad = Stats::default();
        for _ in 0..60 {
            bad.add_r(-0.1, true);
        }
        m.evidence.insert(s.variants()[0].id.clone(), bad);
        let v0 = m.version;
        let ch = m.learn();
        assert_eq!(m.active["orb"], alt);
        assert!(m.version > v0 && !ch.is_empty());
        // Live losses lower the weight.
        m.live.insert("orb".into(), Live { n: 10, sum_r: -5.0, ewma: -0.5 });
        m.learn();
        assert!(m.weight(s) < 0.5);
    }

    #[test]
    fn plan_is_conditional_before_open() {
        let d = days(20, 0.0);
        let ctx = ctx_for(&d, d.len()).unwrap();
        let p = plan_today(Market::Us, Strat::Orb, &Strat::Orb.variants()[0], &ctx, None, true, true);
        assert_eq!(p.status, "conditional");
        assert!(p.steps.contains("15:55"));
    }

    fn tr(r: f64, long: bool) -> Trade {
        Trade { date: String::new(), long, entry: 100.0, stop: 99.0, target: None, exit: 100.0 + r, r, entry_time: String::new(), exit_time: String::new(), exit_why: String::new(), open: false }
    }

    #[test]
    fn walk_forward_scores_only_unseen_sessions() {
        // Variant 0 wins every day for 30 sessions, then loses: in sample it looks great.
        // Variant 1 never trades.
        let n = 45;
        let v0: Vec<Vec<Trade>> = (0..n).map(|k| vec![tr(if k < 30 { 1.0 } else { -1.0 }, true)]).collect();
        let v1: Vec<Vec<Trade>> = vec![vec![]; n];
        let per = vec![v0, v1];
        let oos = walk_forward(&per, n);
        // Each window still picks variant 0 on its trailing 30 sessions (mostly winners) and
        // then trades sessions it never saw: all 15 out-of-sample trades lose, although the
        // in-sample record was +1R a trade.
        assert_eq!((oos.n, oos.avg()), (15, -1.0), "{oos:?}");
        // The choice of side: shorts that win only.
        let mix: Vec<Vec<Trade>> = (0..n).map(|_| vec![tr(-0.5, true), tr(0.8, false)]).collect();
        assert_eq!(choose(&[mix.clone()], 0..30), Some((0, Sides::Short)));
        let oos = walk_forward(&[mix], n);
        assert_eq!(oos.n, 15);
        assert_eq!(oos.long_n, 0);
        // Too few sessions for one window: nothing out of sample.
        assert_eq!(walk_forward(&per, 30).n, 0);
    }

    #[test]
    fn deflated_confidence() {
        assert!((norm_cdf(0.0) - 0.5).abs() < 1e-7);
        assert!((norm_cdf(1.96) - 0.975).abs() < 1e-3);
        assert!((norm_cdf(-1.96) - 0.025).abs() < 1e-3);
        assert_eq!(trials(), 32 * 3);
        // t = 2 is "significant" alone but not after 96 choices.
        assert_eq!(p_adjusted(2.0, 96), 1.0);
        assert_eq!(confidence_of(p_adjusted(2.0, 96)), 5);
        let strong = p_adjusted(4.5, 96);
        assert!(strong < 0.001 && confidence_of(strong) == 95);
        assert!(confidence_of(0.5) == 50);
    }

    #[test]
    fn entry_bar_stop_counts_and_stops_slip() {
        // A long entered inside a bar whose low is under the stop: stopped in that bar, filled
        // below the stop.
        let d = &days(10, 0.0)[9];
        let mut dd = d.clone();
        let ctx = Ctx { prev_close: 100.0, atr: 2.0, sigma: vec![0.0; SLOTS], vol: vec![0.0; SLOTS], atr5: 0.4 };
        let b = dd.bars[10];
        let entry = b.h - 0.01;
        let stop = b.l + 0.01;
        dd.complete = true;
        let (t, j) = walk(&dd, &ctx, 10, true, entry, stop, None, false, &no_trail, &never, false);
        assert_eq!(j, 10);
        assert_eq!(t.exit_why, "stopped out");
        // Slippage max(1 tick, 0.05 × 0.4) = 0.02 under the stop.
        assert!((t.exit - px(stop - 0.02)).abs() < 1e-9, "{t:?}");
        // Costs push a stop-out below -1R.
        assert!(t.r < -1.0, "{t:?}");
    }

    #[test]
    fn entry_bar_target_counts_only_on_the_close() {
        let d = &days(10, 0.0)[9];
        let mut dd = d.clone();
        dd.complete = true;
        let ctx = Ctx { prev_close: 100.0, atr: 2.0, sigma: vec![0.0; SLOTS], vol: vec![0.0; SLOTS], atr5: 0.4 };
        let mut b = dd.bars[10];
        // The entry bar trades up to its high but closes below the target, well above the stop.
        b.l = b.o - 0.05;
        b.c = b.o + 0.05;
        b.h = b.o + 1.0;
        dd.bars[10] = b;
        let (entry, stop, target) = (b.o, b.o - 2.0, b.o + 0.5);
        let (t, j) = walk(&dd, &ctx, 10, true, entry, stop, Some(target), false, &no_trail, &never, false);
        assert!(!(j == 10 && t.exit_why == "target hit"), "the entry bar's high alone is not a target hit: {t:?}");
        // Closing through it in the entry bar does count.
        let mut dd2 = dd.clone();
        dd2.bars[10].c = target + 0.1;
        dd2.bars[10].h = dd2.bars[10].h.max(dd2.bars[10].c);
        let (t2, j2) = walk(&dd2, &ctx, 10, true, entry, stop, Some(target), false, &no_trail, &never, false);
        assert_eq!((j2, t2.exit_why.as_str()), (10, "target hit"));
    }

    /// ASX sessions: 10:00–16:00 Sydney (72 bars) plus the 16:10 closing-auction bar,
    /// which must be left out.
    #[test]
    fn asx_sessions_and_plan_times() {
        // 2026-11-02 (Monday) 10:00 Sydney (AEDT, UTC+11) = 2026-11-01 23:00 UTC.
        let start = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 23, 0, 0).unwrap().timestamp();
        let mut bars = vec![];
        let mut p = 1.2;
        for day in 0..12i64 {
            let t0 = start + day * 86400;
            if matches!(Market::Asx.at(t0).weekday(), Weekday::Sat | Weekday::Sun) {
                continue;
            }
            for s in (0..72).chain([74]) {
                let o = p;
                p += if s % 2 == 0 { 0.004 } else { -0.003 };
                bars.push(Bar { t: t0 + s * 300, o, h: o.max(p) + 0.003, l: o.min(p) - 0.003, c: p, v: 5000.0 });
            }
        }
        let d = sessions(&bars, Market::Asx);
        assert!(d.len() >= 8);
        assert!(d.iter().all(|x| x.complete && x.bars.len() == 72 && x.slot[0] == 0 && x.mk == Market::Asx));
        let ctx = ctx_for(&d, d.len()).unwrap();
        let p = plan_today(Market::Asx, Strat::Orb, &Strat::Orb.variant("orb-15m-0.10atr"), &ctx, None, true, true);
        assert!(p.steps.contains("10:00–10:15"), "{}", p.steps);
        assert!(p.steps.contains("15:55 Sydney") && p.steps.contains("one tick"), "{}", p.steps);
        let l = plan_today(Market::Asx, Strat::LastHalf, &Strat::LastHalf.variants()[0], &ctx, None, true, true);
        assert!(l.steps.contains("At 15:30 Sydney") && l.steps.contains("10:30 price"), "{}", l.steps);
    }
}
