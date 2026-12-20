//! Multi-factor entry score: one number in 0..1 per candidate entry, from code-computed
//! features, that can only **skip or shrink** an entry the risk gate and the agents already
//! allowed. It never adds size.
//!
//! ## Features
//! Each is an `Option`: a missing reading contributes 0. Directional readings are signed for
//! the trade (a short's relative weakness counts like a long's strength).
//!
//! | # | name | reading | encoded as |
//! |---|---|---|---|
//! | 0 | `rs_bench_day` | stock % since the open − benchmark's (SPY; ASX 200 for the ASX) | dir × pts, ±3 |
//! | 1 | `rs_bench_5d` | the same over 5 sessions | dir × pts / 3, ±3 |
//! | 2 | `rs_sector_day` | stock % since the open − its SPDR sector ETF's | dir × pts, ±3 |
//! | 3 | `relvol` | today's volume so far ÷ the average to the same minute | ln, ±2 |
//! | 4 | `catalyst` | Catalyst Analyst tag | +quality aligned, −quality against, 0 other, −0.5 none |
//! | 5 | `regime` | regime label | trend ±1 / chop ∓1 by setup style, stress −1, unknown missing |
//! | 6 | `vwap_z` | (price − VWAP) ÷ σ | dir × z, ±2 |
//! | 7 | `vwap_chase` | how far past +2σ in the trade's direction | max(0, dir × z − 2), ≤ 3 |
//! | 8 | `level_room` | ATRs to the nearest key level ahead (levels.rs) | room / 1.5 − 1, ±1 |
//! | 9 | `spread_r` | bid/ask spread ÷ risk per share | ÷ 0.1, 0..3 |
//! | 10 | `minutes_open` | minutes since the open | 1 − m / 195 (+1 at the open, −1 at the close) |
//! | 11 | `gap` | today's gap % | dir × % / 3, ±2 |
//! | 12 | `atr_pct` | daily ATR % of the price | ln(% / 2), ±2 |
//!
//! ## Score
//! `score = logistic(PRIOR_BIAS + Σ wᵢ·xᵢ)`. [`PRIOR_BIAS`] puts a candidate with no readings
//! (or exactly average ones) at 0.6, the full-size line, so missing data never shrinks a trade.
//!
//! **Prior weights** ([`prior`], sign only, every magnitude [`PRIOR_W`]): for trend-following
//! setups +RS, +relvol, +catalyst, +regime fit, +VWAP side, −chasing past 2σ, +room to the next
//! level, −spread, +early in the session, +gap in the trade's direction, +ATR%. Fades (mean
//! reversion) drop the RS, VWAP-side and time-of-day signs, take −catalyst (a fade wants no
//! news) and −gap-with-the-trade (they trade against the gap).
//!
//! **Learning** ([`learn`]): per setup kind ("daytrader:orb", "algo:orb_1h"), a ridge logistic
//! regression of hit (R > 0) on the stored feature vectors of graded trades
//! (`entry_features` ⋈ `outcomes`), penalised toward the prior. Under `min_learn_n` graded trades
//! the fit is blended with the prior by n / min_learn_n (under 10: the prior). Safety rails:
//! features are centred on their training means (stored with the weights and applied at score
//! time), λ grows with n ([`ridge_lambda`]), every |w| ≤ [`MAX_W`], the fit is used only when
//! Newton's method converged, and a model that would have skipped more than 30% of the kind's
//! last 200 scored entries is dropped for the prior (logged as `score_guard`). The fitted
//! intercept (the kind's base hit rate) is not used: the score rates a candidate against the
//! average trade of its kind, so an ORB's 40% hit rate does not shrink every ORB. Weights and
//! means are stored in `agent_weights` (role `score:<kind>`, context = feature name, or
//! `mean:<feature>`), read into memory by the [`ScoreAgent`] (never on the entry path).
//!
//! **Use** ([`size_factor`]): under `score_floor` the entry is skipped; in [floor, 0.6) the size
//! is scaled linearly from 0.5 to 1.0; from 0.6 on, full size. Never more than the size given.
//!
//! The relative-strength helpers ([`pct_since_open`], [`pct_over_sessions`],
//! [`relative_strength`], [`sector_etf`]) are pure and public for the UI.

use crate::agents::catalyst::{CatalystKind, CatalystTag};
use crate::bars::Bar;
use crate::bus::{Agent, Bus};
use crate::config::Config;
use crate::levels::Levels;
use crate::market::Market;
use anyhow::Result;
use chrono::{NaiveDate, Timelike};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use futures::StreamExt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// The `[score]` section of the config.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct ScoreCfg {
    /// Off: entries are neither scored nor skipped/shrunk by the score.
    pub enabled: bool,
    /// Under this score the entry is skipped.
    pub score_floor: f64,
    /// Fit the weights from graded trades (else the prior is used).
    pub learn: bool,
    /// Graded trades of a kind before the fit replaces the prior (fewer: blended toward it).
    pub min_learn_n: usize,
    /// Most time one engine pass spends fetching the score's bars, seconds. Once it is spent,
    /// later candidates are scored from the bars already cached (the rest missing = neutral).
    pub score_pass_cap_s: u64,
}

impl Default for ScoreCfg {
    fn default() -> Self {
        Self { enabled: true, score_floor: 0.35, learn: true, min_learn_n: 100, score_pass_cap_s: 15 }
    }
}

/// From this score on, full size.
pub const FULL_SIZE_AT: f64 = 0.6;
/// logit(0.6): a candidate with no readings scores exactly the full-size line.
pub const PRIOR_BIAS: f64 = 0.405_465_108_108_164_4;
/// Every prior weight's magnitude (the prior gives signs only).
pub const PRIOR_W: f64 = 0.4;
/// Ridge penalty toward the prior with `n` graded trades: λ = 2 + 0.05·n, so the penalty
/// keeps pace with the log-likelihood (which grows with n) and one lucky streak can't swing a
/// weight far.
pub fn ridge_lambda(n: usize) -> f64 {
    2.0 + 0.05 * n as f64
}
/// No learned weight goes beyond ±1.0.
pub const MAX_W: f64 = 1.0;
/// A learned model that would have skipped more than this share of a kind's recent scored
/// entries is not used (the prior stays).
pub const MAX_SKIP_SHARE: f64 = 0.3;
/// How many recent scored entries that check looks at.
pub const SKIP_CHECK_N: usize = 200;

pub const N: usize = 13;
pub const FEATURES: [&str; N] = [
    "rs_bench_day",
    "rs_bench_5d",
    "rs_sector_day",
    "relvol",
    "catalyst",
    "regime",
    "vwap_z",
    "vwap_chase",
    "level_room",
    "spread_r",
    "minutes_open",
    "gap",
    "atr_pct",
];

pub type X = [Option<f64>; N];
pub type W = [f64; N];

// ───────────────────────────── relative strength (pure, public) ─────────────────────────────

/// Regular-session bars grouped by the market's local date, oldest first (bad bars dropped).
pub fn sessions(bars: &[Bar], mk: Market) -> Vec<(NaiveDate, Vec<Bar>)> {
    let mut out: Vec<(NaiveDate, Vec<Bar>)> = vec![];
    for b in bars.iter().filter(|b| b.o.is_finite() && b.h.is_finite() && b.l.is_finite() && b.c.is_finite() && b.h >= b.l && b.c > 0.0) {
        let d = mk.at(b.t);
        let (day, m) = (d.date_naive(), d.hour() * 60 + d.minute());
        if m < mk.open_min() || m >= mk.close_on(day) {
            continue;
        }
        match out.last_mut() {
            Some((x, v)) if *x == day => v.push(*b),
            _ => out.push((day, vec![*b])),
        }
    }
    out
}

/// % change of the last session from its first bar's open to its last close.
pub fn pct_since_open(bars: &[Bar], mk: Market) -> Option<f64> {
    let s = sessions(bars, mk);
    let (_, today) = s.last()?;
    let (o, c) = (today.first()?.o, today.last()?.c);
    (o > 0.0).then(|| (c / o - 1.0) * 100.0)
}

/// % change from the close `n` sessions before the last one to the last close.
pub fn pct_over_sessions(bars: &[Bar], mk: Market, n: usize) -> Option<f64> {
    let s = sessions(bars, mk);
    if n == 0 || s.len() <= n {
        return None;
    }
    let base = s[s.len() - 1 - n].1.last()?.c;
    let last = s.last()?.1.last()?.c;
    (base > 0.0).then(|| (last / base - 1.0) * 100.0)
}

/// Stock move minus benchmark move, percentage points (None when either is missing).
pub fn relative_strength(stock_pct: Option<f64>, bench_pct: Option<f64>) -> Option<f64> {
    match (stock_pct, bench_pct) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some(a - b),
        _ => None,
    }
}

/// The benchmark a stock's relative strength is measured against.
pub fn benchmark(mk: Market) -> &'static str {
    match mk {
        Market::Us => "SPY",
        Market::Asx => "^AXJO",
    }
}

/// Large US names whose SPDR sector differs from what the scanner's sector says, or that have
/// no scanner row (the Algo's list).
const SECTOR_OF: &[(&str, &str)] = &[
    ("AAPL", "XLK"), ("MSFT", "XLK"), ("NVDA", "XLK"), ("AVGO", "XLK"), ("AMD", "XLK"), ("ORCL", "XLK"), ("CRM", "XLK"), ("ADBE", "XLK"),
    ("INTC", "XLK"), ("CSCO", "XLK"), ("QCOM", "XLK"), ("MU", "XLK"), ("TXN", "XLK"), ("IBM", "XLK"), ("NOW", "XLK"), ("PLTR", "XLK"),
    ("SMCI", "XLK"), ("ARM", "XLK"),
    ("GOOGL", "XLC"), ("GOOG", "XLC"), ("META", "XLC"), ("NFLX", "XLC"), ("DIS", "XLC"), ("T", "XLC"), ("VZ", "XLC"), ("TMUS", "XLC"),
    ("AMZN", "XLY"), ("TSLA", "XLY"), ("HD", "XLY"), ("MCD", "XLY"), ("NKE", "XLY"), ("SBUX", "XLY"), ("LOW", "XLY"), ("BKNG", "XLY"),
    ("WMT", "XLP"), ("COST", "XLP"), ("PG", "XLP"), ("KO", "XLP"), ("PEP", "XLP"),
    ("JPM", "XLF"), ("BAC", "XLF"), ("WFC", "XLF"), ("GS", "XLF"), ("MS", "XLF"), ("V", "XLF"), ("MA", "XLF"), ("BRK-B", "XLF"),
    ("C", "XLF"), ("SCHW", "XLF"), ("COIN", "XLF"), ("PYPL", "XLF"),
    ("XOM", "XLE"), ("CVX", "XLE"), ("COP", "XLE"), ("OXY", "XLE"), ("SLB", "XLE"),
    ("UNH", "XLV"), ("LLY", "XLV"), ("JNJ", "XLV"), ("PFE", "XLV"), ("MRK", "XLV"), ("ABBV", "XLV"),
    ("BA", "XLI"), ("CAT", "XLI"), ("GE", "XLI"), ("UPS", "XLI"), ("HON", "XLI"), ("UBER", "XLI"),
    ("LIN", "XLB"), ("FCX", "XLB"), ("NEM", "XLB"),
    ("NEE", "XLU"), ("DUK", "XLU"), ("SO", "XLU"),
    ("PLD", "XLRE"), ("AMT", "XLRE"), ("EQIX", "XLRE"),
];

/// The SPDR sector ETF for a US stock: the static map first, then the scanner's (TradingView)
/// sector. None for ASX stocks, futures and unknown sectors (the feature is then missing).
pub fn sector_etf(symbol: &str, sector: Option<&str>) -> Option<&'static str> {
    if Market::of(symbol) != Market::Us || crate::futures::is_future(symbol) {
        return None;
    }
    let bare = crate::bars::yahoo_symbol(symbol);
    if let Some((_, e)) = SECTOR_OF.iter().find(|(s, _)| *s == bare) {
        return Some(e);
    }
    Some(match sector?.trim() {
        "Electronic Technology" | "Technology Services" => "XLK",
        "Finance" => "XLF",
        "Energy Minerals" => "XLE",
        "Health Technology" | "Health Services" => "XLV",
        "Retail Trade" | "Consumer Durables" | "Consumer Services" => "XLY",
        "Consumer Non-Durables" => "XLP",
        "Producer Manufacturing" | "Industrial Services" | "Commercial Services" | "Distribution Services" | "Transportation" => "XLI",
        "Non-Energy Minerals" | "Process Industries" => "XLB",
        "Utilities" => "XLU",
        "Communications" => "XLC",
        _ => return None,
    })
}

// ───────────────────────────── other readings (pure) ─────────────────────────────

/// Today's (the last session's) volume so far ÷ the average volume of up to 20 earlier sessions
/// over the same minutes from the open. Needs 3 earlier sessions.
pub fn rel_volume(bars: &[Bar], mk: Market) -> Option<f64> {
    let s = sessions(bars, mk);
    let (_, today) = s.last()?;
    let mins = |b: &Bar| {
        let d = mk.at(b.t);
        (d.hour() * 60 + d.minute()).saturating_sub(mk.open_min())
    };
    let upto = mins(today.last()?);
    let now: f64 = today.iter().map(|b| b.v.max(0.0)).sum();
    let prior: Vec<f64> = s[..s.len() - 1].iter().rev().take(20).map(|(_, v)| v.iter().filter(|b| mins(b) <= upto).map(|b| b.v.max(0.0)).sum::<f64>()).filter(|v| *v > 0.0).collect();
    if prior.len() < 3 {
        return None;
    }
    let avg = prior.iter().sum::<f64>() / prior.len() as f64;
    (avg > 0.0).then(|| now / avg)
}

/// Today's opening gap, %: the first regular bar's open against the prior session's close.
pub fn gap_pct(bars: &[Bar], mk: Market) -> Option<f64> {
    let s = sessions(bars, mk);
    if s.len() < 2 {
        return None;
    }
    let pc = s[s.len() - 2].1.last()?.c;
    let o = s.last()?.1.first()?.o;
    (pc > 0.0).then(|| (o / pc - 1.0) * 100.0)
}

/// The average daily true range of up to 14 sessions before today, in price.
pub fn daily_atr(bars: &[Bar], mk: Market) -> Option<f64> {
    let s = sessions(bars, mk);
    if s.len() < 3 {
        return None;
    }
    let mut tr = vec![];
    for k in 1..s.len() - 1 {
        let v = &s[k].1;
        let h = v.iter().map(|b| b.h).fold(f64::MIN, f64::max);
        let l = v.iter().map(|b| b.l).fold(f64::MAX, f64::min);
        let pc = s[k - 1].1.last()?.c;
        tr.push((h - l).max((h - pc).abs()).max((l - pc).abs()));
    }
    let tr = &tr[tr.len().saturating_sub(14)..];
    (!tr.is_empty()).then(|| tr.iter().sum::<f64>() / tr.len() as f64).filter(|a| *a > 0.0)
}

/// ATRs from `price` to the nearest of `levels` in the trade's direction (above for a long,
/// below for a short), capped at 3; 3 when no level lies ahead; None without levels or ATR.
pub fn level_room_atr(levels: &[f64], price: f64, atr: f64, long: bool) -> Option<f64> {
    let lv: Vec<f64> = levels.iter().copied().filter(|x| x.is_finite() && *x > 0.0).collect();
    if lv.is_empty() || !(atr > 0.0) || !(price > 0.0) {
        return None;
    }
    let eps = price * 1e-4;
    let ahead = lv.iter().filter(|x| if long { **x > price + eps } else { **x < price - eps }).map(|x| (x - price).abs()).fold(f64::INFINITY, f64::min);
    Some(if ahead.is_finite() { (ahead / atr).min(3.0) } else { 3.0 })
}

/// The key levels other than VWAP itself (which has its own feature).
pub fn key_levels(l: &Levels) -> Vec<f64> {
    [l.pm_high, l.pm_low, l.pd_high, l.pd_low, l.pd_close, l.or_high, l.or_low, l.poc].into_iter().flatten().collect()
}

/// Minutes since the regular open at `t`, None outside the regular session.
pub fn minutes_since_open(mk: Market, t: i64) -> Option<f64> {
    let d = mk.at(t);
    let m = d.hour() * 60 + d.minute();
    (m >= mk.open_min() && m < mk.close_on(d.date_naive())).then(|| (m - mk.open_min()) as f64)
}

// ───────────────────────────── features ─────────────────────────────

/// The raw readings (direction-neutral), kept with each scored entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Raw {
    pub rs_bench_day: Option<f64>,
    pub rs_bench_5d: Option<f64>,
    pub rs_sector_day: Option<f64>,
    pub sector_etf: Option<String>,
    pub relvol: Option<f64>,
    pub catalyst: Option<CatalystKind>,
    pub catalyst_q: Option<f64>,
    /// Regime label key ("trend", "chop", "stress"; "unknown" = missing).
    pub regime: Option<String>,
    pub vwap_z: Option<f64>,
    /// ATRs to the nearest key level above / below the price.
    pub room_up: Option<f64>,
    pub room_down: Option<f64>,
    pub spread_r: Option<f64>,
    pub minutes_open: Option<f64>,
    pub gap_pct: Option<f64>,
    pub atr_pct: Option<f64>,
}

/// What the readings are computed from.
#[derive(Debug, Clone, Default)]
pub struct Inputs<'a> {
    /// The stock's 5-minute bars, several sessions (extended hours allowed).
    pub stock: &'a [Bar],
    pub bench: &'a [Bar],
    pub sector: &'a [Bar],
    pub sector_etf: Option<String>,
    pub catalyst: Option<CatalystTag>,
    pub regime: String,
    /// Expected entry price and the stop.
    pub price: f64,
    pub stop: f64,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
}

/// Every raw reading from the inputs (pure).
pub fn readings(i: &Inputs, mk: Market, now: i64) -> Raw {
    let stock_day = pct_since_open(i.stock, mk);
    let atr = daily_atr(i.stock, mk);
    let lv = if i.stock.is_empty() { Levels::default() } else { Levels::compute(i.stock, mk, 15) };
    let keys = key_levels(&lv);
    let risk = (i.price - i.stop).abs();
    Raw {
        rs_bench_day: relative_strength(stock_day, pct_since_open(i.bench, mk)),
        rs_bench_5d: relative_strength(pct_over_sessions(i.stock, mk, 5), pct_over_sessions(i.bench, mk, 5)),
        rs_sector_day: if i.sector_etf.is_some() { relative_strength(stock_day, pct_since_open(i.sector, mk)) } else { None },
        sector_etf: i.sector_etf.clone(),
        relvol: rel_volume(i.stock, mk),
        catalyst: i.catalyst.as_ref().map(|t| t.kind),
        catalyst_q: i.catalyst.as_ref().map(|t| t.quality),
        regime: Some(i.regime.clone()).filter(|r| !r.is_empty() && r != "unknown"),
        vwap_z: match (lv.vwap, lv.vwap_sd) {
            (Some(v), Some(sd)) if sd > 0.0 && i.price > 0.0 => Some((i.price - v) / sd),
            _ => None,
        },
        room_up: atr.and_then(|a| level_room_atr(&keys, i.price, a, true)),
        room_down: atr.and_then(|a| level_room_atr(&keys, i.price, a, false)),
        spread_r: match (i.bid, i.ask) {
            (Some(b), Some(a)) if b > 0.0 && a >= b && risk > 0.0 => Some((a - b) / risk),
            _ => None,
        },
        minutes_open: minutes_since_open(mk, now),
        gap_pct: gap_pct(i.stock, mk),
        atr_pct: match (atr, i.price) {
            (Some(a), p) if p > 0.0 => Some(a / p * 100.0),
            _ => None,
        },
    }
}

fn fin(x: Option<f64>) -> Option<f64> {
    x.filter(|v| v.is_finite())
}

/// Bullish / bearish catalysts (others are neutral).
fn catalyst_side(k: CatalystKind) -> Option<bool> {
    use CatalystKind::*;
    match k {
        EarningsBeat | GuidanceUp | AnalystUp | MAndA => Some(true),
        EarningsMiss | GuidanceDown | AnalystDown | OfferingDilution | LegalRegulatory => Some(false),
        Other | None => Option::None,
    }
}

/// The encoded feature vector for a trade of this side and style (see the module table).
pub fn encode(r: &Raw, long: bool, momentum: bool) -> X {
    let dir = if long { 1.0 } else { -1.0 };
    let mut x: X = [None; N];
    x[0] = fin(r.rs_bench_day).map(|v| (dir * v).clamp(-3.0, 3.0));
    x[1] = fin(r.rs_bench_5d).map(|v| (dir * v / 3.0).clamp(-3.0, 3.0));
    x[2] = fin(r.rs_sector_day).map(|v| (dir * v).clamp(-3.0, 3.0));
    x[3] = fin(r.relvol).filter(|v| *v > 0.0).map(|v| v.ln().clamp(-2.0, 2.0));
    x[4] = r.catalyst.map(|k| {
        let q = fin(r.catalyst_q).unwrap_or(0.5).clamp(0.0, 1.0);
        match (k, catalyst_side(k)) {
            (CatalystKind::None, _) => -0.5,
            (_, Some(bull)) => if bull == long { q } else { -q },
            (_, Option::None) => 0.0,
        }
    });
    x[5] = r.regime.as_deref().and_then(|g| match g {
        "trend" => Some(if momentum { 1.0 } else { -1.0 }),
        "chop" => Some(if momentum { -1.0 } else { 1.0 }),
        "stress" => Some(-1.0),
        _ => None,
    });
    x[6] = fin(r.vwap_z).map(|z| (dir * z).clamp(-2.0, 2.0));
    x[7] = fin(r.vwap_z).map(|z| (dir * z - 2.0).clamp(0.0, 3.0));
    x[8] = fin(if long { r.room_up } else { r.room_down }).map(|v| (v / 1.5 - 1.0).clamp(-1.0, 1.0));
    x[9] = fin(r.spread_r).map(|v| (v / 0.1).clamp(0.0, 3.0));
    x[10] = fin(r.minutes_open).map(|m| 1.0 - m.clamp(0.0, 390.0) / 195.0);
    x[11] = fin(r.gap_pct).map(|g| (dir * g / 3.0).clamp(-2.0, 2.0));
    x[12] = fin(r.atr_pct).filter(|v| *v > 0.0).map(|v| (v / 2.0).ln().clamp(-2.0, 2.0));
    x
}

/// The prior weights (signs only; see the module docs).
pub fn prior(momentum: bool) -> W {
    let p = PRIOR_W;
    if momentum {
        [p, p, p, p, p, p, p, -p, p, -p, p, p, p]
    } else {
        [0.0, 0.0, 0.0, p, -p, p, 0.0, -p, p, -p, 0.0, -p, p]
    }
}

pub fn logistic(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

/// Weights, the feature means they are centred on (0 for the prior), and the graded trades
/// behind them (0 = the prior).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub w: W,
    pub mean: W,
    pub n: i64,
}

impl Model {
    pub fn prior(momentum: bool) -> Model {
        Model { w: prior(momentum), mean: [0.0; N], n: 0 }
    }
}

/// A scored candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scored {
    pub kind: String,
    pub score: f64,
    pub x: X,
    /// wᵢ·(xᵢ − meanᵢ) per feature (0 when missing).
    pub contrib: W,
    pub raw: Raw,
    /// The weights came from graded trades (else the prior), and how many.
    pub learned_n: i64,
}

/// The score of an encoded vector under a model (pure). A missing feature contributes 0.
pub fn score(x: &X, m: &Model) -> (f64, W) {
    let mut c = [0.0; N];
    let mut z = PRIOR_BIAS;
    for k in 0..N {
        if let Some(v) = x[k].filter(|v| v.is_finite()) {
            c[k] = m.w[k] * (v - m.mean[k]);
            z += c[k];
        }
    }
    (logistic(z), c)
}

impl Scored {
    /// The 3 features that moved the score most, e.g. "relvol +0.32, spread_r −0.20".
    pub fn top3(&self) -> String {
        let mut idx: Vec<usize> = (0..N).filter(|k| self.contrib[*k].abs() > 1e-6).collect();
        idx.sort_by(|a, b| self.contrib[*b].abs().total_cmp(&self.contrib[*a].abs()));
        let parts: Vec<String> = idx.iter().take(3).map(|k| format!("{} {:+.2}", FEATURES[*k], self.contrib[*k])).collect();
        if parts.is_empty() { "no readings".into() } else { parts.join(", ") }
    }

    /// One line for the trade note.
    pub fn note(&self) -> String {
        let missing = self.x.iter().filter(|v| v.is_none()).count();
        format!(
            "score {:.2} ({}; {} weights{}{})",
            self.score,
            self.top3(),
            if self.learned_n > 0 { "learned" } else { "prior" },
            if self.learned_n > 0 { format!(" n={}", self.learned_n) } else { String::new() },
            if missing > 0 { format!(", {missing} of {N} readings missing") } else { String::new() }
        )
    }
}

/// The share of the size to keep: 0 under the floor, 0.5..1.0 linearly in [floor, 0.6), 1.0
/// from 0.6 on. Never above 1.
pub fn size_factor(score: f64, cfg: &ScoreCfg) -> f64 {
    let floor = if cfg.score_floor.is_finite() { cfg.score_floor.clamp(0.0, FULL_SIZE_AT) } else { 0.35 };
    if !score.is_finite() {
        return 1.0;
    }
    if score < floor {
        return 0.0;
    }
    if score >= FULL_SIZE_AT || FULL_SIZE_AT - floor < 1e-9 {
        return 1.0;
    }
    (0.5 + 0.5 * (score - floor) / (FULL_SIZE_AT - floor)).clamp(0.5, 1.0)
}

/// Whole units to trade after the score: 0 under the floor (skip); otherwise
/// max(1, floor(qty × factor)), never more than `qty` (so a 1-share trade is kept, not skipped,
/// when the score only shrinks).
pub fn apply_qty(qty: f64, score: f64, cfg: &ScoreCfg) -> f64 {
    let whole = qty.floor();
    if !(whole >= 1.0) {
        return 0.0;
    }
    let f = size_factor(score, cfg);
    if f <= 0.0 {
        return 0.0;
    }
    ((qty * f) + 1e-9).floor().max(1.0).min(whole)
}

// ───────────────────────────── learning (pure) ─────────────────────────────

fn solve(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for col in 0..n {
        let piv = (col..n).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if a[piv][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, piv);
        b.swap(col, piv);
        for row in col + 1..n {
            let f = a[row][col] / a[col][col];
            if f != 0.0 {
                for k in col..n {
                    a[row][k] -= f * a[col][k];
                }
                b[row] -= f * b[col];
            }
        }
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let s: f64 = (i + 1..n).map(|k| a[i][k] * x[k]).sum();
        x[i] = (b[i] - s) / a[i][i];
    }
    x.iter().all(|v| v.is_finite()).then_some(x)
}

/// Each feature's mean over the vectors where it is present (0 where it never is).
pub fn feature_means(xs: &[X]) -> W {
    let mut m = [0.0; N];
    for k in 0..N {
        let v: Vec<f64> = xs.iter().filter_map(|x| x[k].filter(|f| f.is_finite())).collect();
        if !v.is_empty() {
            m[k] = v.iter().sum::<f64>() / v.len() as f64;
        }
    }
    m
}

/// The fitted model's gradient must fall under this (per trade, max norm) to count as converged.
pub const FIT_TOL: f64 = 1e-6;

/// Ridge logistic regression of `ys` on `xs` centred on `mean` (missing = 0 after centring),
/// penalised by `lambda`·‖w − prior‖²/2 (the intercept unpenalised), by Newton's method.
/// Returns (intercept, weights), or None when it did not converge.
pub fn fit(xs: &[X], ys: &[bool], mean: &W, prior: &W, lambda: f64) -> Option<(f64, W)> {
    if xs.len() != ys.len() || xs.is_empty() {
        return None;
    }
    let d = N + 1;
    let rows: Vec<Vec<f64>> = xs
        .iter()
        .map(|x| {
            let mut r = Vec::with_capacity(d);
            r.push(1.0);
            r.extend((0..N).map(|k| x[k].filter(|f| f.is_finite()).map(|v| v - mean[k]).unwrap_or(0.0)));
            r
        })
        .collect();
    let mut th = vec![0.0; d];
    th[1..].copy_from_slice(prior);
    let lam = lambda.max(1e-6);
    let grad = |th: &[f64]| -> (Vec<f64>, Vec<Vec<f64>>) {
        let mut g = vec![0.0; d];
        let mut h = vec![vec![0.0; d]; d];
        for (r, y) in rows.iter().zip(ys) {
            let z: f64 = r.iter().zip(th).map(|(a, b)| a * b).sum();
            let p = logistic(z);
            let e = p - if *y { 1.0 } else { 0.0 };
            let wgt = (p * (1.0 - p)).max(1e-9);
            for i in 0..d {
                g[i] += e * r[i];
                for j in 0..d {
                    h[i][j] += wgt * r[i] * r[j];
                }
            }
        }
        h[0][0] += 1e-6;
        for i in 1..d {
            g[i] += lam * (th[i] - prior[i - 1]);
            h[i][i] += lam;
        }
        (g, h)
    };
    for _ in 0..100 {
        let (g, h) = grad(&th);
        let gn = g.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        if gn <= FIT_TOL * xs.len() as f64 {
            let mut w = [0.0; N];
            w.copy_from_slice(&th[1..]);
            return th.iter().all(|v| v.is_finite()).then_some((th[0], w));
        }
        let step = solve(h, g)?;
        for i in 0..d {
            th[i] -= step[i];
        }
        if !th.iter().all(|v| v.is_finite()) {
            return None;
        }
    }
    None
}

/// The model to use for a kind with `n` graded trades: the prior under 10 or when the fit does
/// not converge; under `min_n`, the fit blended toward the prior by a = n / min_n (weights and
/// means both); from `min_n` on, the fit. Every |w| ≤ [`MAX_W`].
pub fn learned_model(xs: &[X], ys: &[bool], momentum: bool, min_n: usize) -> Model {
    let p = Model::prior(momentum);
    let n = xs.len().min(ys.len());
    if n < 10 {
        return p;
    }
    let mean = feature_means(&xs[..n]);
    let Some((_, w)) = fit(&xs[..n], &ys[..n], &mean, &p.w, ridge_lambda(n)) else { return p };
    let a = if n >= min_n.max(1) { 1.0 } else { n as f64 / min_n as f64 };
    let mut out = Model { w: p.w, mean: [0.0; N], n: n as i64 };
    for k in 0..N {
        out.w[k] = (p.w[k] + a * (w[k] - p.w[k])).clamp(-MAX_W, MAX_W);
        out.mean[k] = a * mean[k];
    }
    out
}

/// The share of `recent` entries a model would have skipped (score under the floor).
pub fn skip_share(m: &Model, recent: &[X], cfg: &ScoreCfg) -> f64 {
    if recent.is_empty() {
        return 0.0;
    }
    recent.iter().filter(|x| size_factor(score(x, m).0, cfg) <= 0.0).count() as f64 / recent.len() as f64
}

/// A stored feature vector from its JSON (an array of N numbers or nulls).
pub fn x_from_json(v: &serde_json::Value) -> Option<X> {
    let a = v.as_array()?;
    if a.len() != N {
        return None;
    }
    let mut x: X = [None; N];
    for (k, e) in a.iter().enumerate() {
        x[k] = e.as_f64();
    }
    Some(x)
}

// ───────────────────────────── stored weights ─────────────────────────────

/// The role a kind's weights are stored under in `agent_weights`.
pub fn role(kind: &str) -> String {
    format!("score:{kind}")
}

/// Is this setup kind trend-following (else a fade)? "daytrader:gap_fade" and the Algo's
/// mean-reversion strategies are fades.
pub fn momentum_kind(kind: &str) -> bool {
    let (engine, setup) = kind.split_once(':').unwrap_or(("", kind));
    match engine {
        "algo" => crate::algo::kind(setup) != crate::clock::StrategyKind::MeanReversion,
        _ => setup != "gap_fade",
    }
}

static MODELS: RwLock<Option<HashMap<String, Model>>> = RwLock::new(None);

/// The model of a kind from memory: the learned one when loaded, else the prior. Never reads
/// the database (the [`ScoreAgent`] loads it with [`reload`]).
pub fn model_for(kind: &str, momentum: bool) -> Model {
    MODELS.read().ok().and_then(|g| g.as_ref().and_then(|m| m.get(&role(kind)).copied())).unwrap_or_else(|| Model::prior(momentum))
}

/// Build the models from stored `agent_weights` rows (pure).
pub fn models_from_rows(rows: &[crate::store::AgentWeight]) -> HashMap<String, Model> {
    let mut m: HashMap<String, Model> = HashMap::new();
    for w in rows.iter().filter(|w| w.role.starts_with("score:")) {
        let (is_mean, name) = match w.context.strip_prefix("mean:") {
            Some(f) => (true, f),
            None => (false, w.context.as_str()),
        };
        let Some(k) = FEATURES.iter().position(|f| *f == name) else { continue };
        let kind = w.role.trim_start_matches("score:");
        let e = m.entry(w.role.clone()).or_insert_with(|| Model::prior(momentum_kind(kind)));
        if w.w.is_finite() {
            if is_mean {
                e.mean[k] = w.w;
            } else {
                e.w[k] = w.w.clamp(-MAX_W, MAX_W);
            }
        }
        e.n = e.n.max(w.n);
    }
    m
}

/// Re-read every stored score model into memory (blocking; best-effort: nothing stored = priors).
pub fn reload() {
    let m = models_from_rows(&crate::store::weights());
    *MODELS.write().unwrap_or_else(|e| e.into_inner()) = Some(m);
}

/// Fit and store every kind's model from the graded entries (blocking). Returns (kind, n, used)
/// per kind: `used` false when the skip guard kept the prior.
pub fn learn(cfg: &ScoreCfg, now: i64) -> Vec<(String, usize, bool)> {
    let mut by: HashMap<String, (Vec<X>, Vec<bool>)> = HashMap::new();
    for (kind, xj, r) in crate::store::graded_entries() {
        if let Some(x) = x_from_json(&xj) {
            let e = by.entry(kind).or_default();
            e.0.push(x);
            e.1.push(r > 0.0);
        }
    }
    let mut out = vec![];
    for (kind, (xs, ys)) in by {
        let momentum = momentum_kind(&kind);
        let mut m = learned_model(&xs, &ys, momentum, cfg.min_learn_n);
        let recent: Vec<X> = crate::store::recent_entry_x(&kind, SKIP_CHECK_N).iter().filter_map(x_from_json).collect();
        let share = skip_share(&m, &recent, cfg);
        let used = share <= MAX_SKIP_SHARE;
        if !used {
            crate::store::record("score_guard", "", "", &serde_json::json!({ "kind": kind, "n": xs.len(), "skip_share": share, "recent": recent.len(), "kept": "prior" }));
            m = Model::prior(momentum);
        }
        for k in 0..N {
            let n = if used { xs.len() as i64 } else { 0 };
            crate::store::set_weight(&crate::store::AgentWeight { role: role(&kind), context: FEATURES[k].into(), w: m.w[k], n, updated: now });
            crate::store::set_weight(&crate::store::AgentWeight { role: role(&kind), context: format!("mean:{}", FEATURES[k]), w: m.mean[k], n, updated: now });
        }
        out.push((kind, xs.len(), used));
    }
    reload();
    out
}

// ───────────────────────────── gathering (async) ─────────────────────────────

/// A candidate entry, as an engine knows it after the risk gate and the agents.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// "daytrader" or "algo".
    pub engine: String,
    pub setup: String,
    pub symbol: String,
    pub long: bool,
    /// Trend-following (else a fade).
    pub momentum: bool,
    pub entry: f64,
    pub stop: f64,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    /// The scanner's sector for the stock, when known.
    pub sector: Option<String>,
    pub regime: String,
}

impl Candidate {
    pub fn kind(&self) -> String {
        crate::agents::strategy_key(&self.engine, &self.setup)
    }
}

/// How much bar-fetching time is left in one engine pass (`score_pass_cap_s`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreClock {
    left: Duration,
}

impl ScoreClock {
    pub fn new(cfg: &ScoreCfg) -> Self {
        Self { left: Duration::from_secs(cfg.score_pass_cap_s) }
    }

    /// The wait for the next fetch: [`GATHER_WAIT`] cut to what is left; None under a second
    /// (then only cached bars are used).
    pub fn wait(&self) -> Option<Duration> {
        (self.left >= Duration::from_secs(1)).then(|| GATHER_WAIT.min(self.left))
    }

    pub fn spend(&mut self, d: Duration) {
        self.left = self.left.saturating_sub(d);
    }
}

impl Default for ScoreClock {
    fn default() -> Self {
        Self::new(&ScoreCfg::default())
    }
}

type BarCache = HashMap<String, (i64, Arc<Vec<Bar>>)>;
static BARS: Mutex<Option<BarCache>> = Mutex::new(None);
/// Bars, and failed or timed-out fetches (as no bars), are reused this long (seconds).
const BAR_TTL_S: i64 = 60;

fn cache_get(key: &str, now: i64) -> Option<Arc<Vec<Bar>>> {
    BARS.lock().ok().and_then(|g| g.as_ref().and_then(|m| m.get(key).filter(|(at, _)| now - at < BAR_TTL_S).map(|(_, b)| b.clone())))
}

fn cache_put(key: String, now: i64, b: Arc<Vec<Bar>>) {
    if let Ok(mut g) = BARS.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        m.retain(|_, (at, _)| now - *at < 10 * BAR_TTL_S);
        m.insert(key, (now, b));
    }
}

/// A symbol's 5-minute bars (one month), from the cache when fresh. `wait`: how long to wait
/// for Yahoo (None: cache only). A failure or timeout is cached as no bars for a minute, so a
/// slow symbol doesn't cost every candidate the full wait.
async fn bars_cached(http: &reqwest::Client, sym: &str, ext: bool, now: i64, wait: Option<Duration>) -> Arc<Vec<Bar>> {
    // Unit tests never touch the network: no bars, so those readings are missing.
    if cfg!(test) {
        return Arc::new(vec![]);
    }
    let key = format!("{sym}|{ext}");
    if let Some(hit) = cache_get(&key, now) {
        return hit;
    }
    let Some(wait) = wait else { return Arc::new(vec![]) };
    let fetch = async {
        if ext {
            crate::bars::fetch_range_ext(http, sym, "5m", "1mo").await
        } else {
            crate::bars::fetch_range(http, sym, "5m", "1mo").await
        }
    };
    let b = Arc::new(match tokio::time::timeout(wait, fetch).await {
        Ok(Ok(b)) => b,
        _ => vec![],
    });
    cache_put(key, now, b.clone());
    b
}

/// The longest wait for one round of bar fetches.
pub const GATHER_WAIT: Duration = Duration::from_secs(4);

/// Fetch, at once, the bars every candidate's score will need (the benchmarks, the sector
/// ETFs, the stocks), within the pass's time budget. `want`: (symbol, scanner sector).
pub async fn prefetch(http: &reqwest::Client, want: &[(String, Option<String>)], now: i64, clock: &mut ScoreClock) {
    let Some(wait) = clock.wait() else { return };
    let mut jobs: Vec<(String, bool)> = vec![];
    for (sym, sector) in want {
        let mk = Market::of(sym);
        jobs.push((benchmark(mk).to_string(), false));
        if let Some(e) = sector_etf(sym, sector.as_deref()) {
            jobs.push((e.to_string(), false));
        }
        jobs.push((sym.clone(), true));
    }
    jobs.sort();
    jobs.dedup();
    let t0 = std::time::Instant::now();
    futures::stream::iter(jobs)
        .map(|(s, ext)| async move {
            let _ = bars_cached(http, &s, ext, now, Some(wait)).await;
        })
        .buffer_unordered(6)
        .collect::<Vec<_>>()
        .await;
    clock.spend(t0.elapsed());
}

/// Score a candidate: the stock's, the benchmark's and the sector ETF's 5-minute bars (cached
/// a minute; fetched only while the pass's time budget lasts), the catalyst tag, the features,
/// and the kind's model. None when the score is off.
pub async fn evaluate(http: &reqwest::Client, c: &Candidate, cfg: &ScoreCfg, now: i64, clock: &mut ScoreClock) -> Option<Scored> {
    if !cfg.enabled {
        return None;
    }
    let mk = Market::of(&c.symbol);
    let etf = sector_etf(&c.symbol, c.sector.as_deref()).map(|s| s.to_string());
    let wait = clock.wait();
    let t0 = std::time::Instant::now();
    let (stock, bench, sector) = tokio::join!(bars_cached(http, &c.symbol, true, now, wait), bars_cached(http, benchmark(mk), false, now, wait), async {
        match &etf {
            Some(e) => bars_cached(http, e, false, now, wait).await,
            None => Arc::new(vec![]),
        }
    });
    clock.spend(t0.elapsed());
    let inputs = Inputs {
        stock: &stock,
        bench: &bench,
        sector: &sector,
        sector_etf: etf.clone(),
        catalyst: crate::agents::catalyst::tag_for(&c.symbol, now),
        regime: c.regime.clone(),
        price: c.entry,
        stop: c.stop,
        bid: c.bid,
        ask: c.ask,
    };
    let raw = readings(&inputs, mk, now);
    Some(score_raw(&c.kind(), raw, c.long, c.momentum))
}

/// Score raw readings with the kind's current model (from memory).
pub fn score_raw(kind: &str, raw: Raw, long: bool, momentum: bool) -> Scored {
    let x = encode(&raw, long, momentum);
    let m = model_for(kind, momentum);
    let (s, contrib) = score(&x, &m);
    Scored { kind: kind.to_string(), score: s, x, contrib, raw, learned_n: m.n }
}

/// Save a sent entry's features under `id` (the id its grade will use). Best-effort.
#[allow(clippy::too_many_arguments)]
pub fn persist(id: &str, engine: &str, symbol: &str, long: bool, entry: f64, stop: f64, s: &Scored, now: i64) {
    let row = crate::store::EntryFeatures {
        id: id.to_string(),
        ts: now,
        engine: engine.to_string(),
        kind: s.kind.clone(),
        symbol: symbol.to_string(),
        long,
        entry,
        risk: (entry - stop).abs(),
        score: s.score,
        x: serde_json::to_value(s.x).unwrap_or_default(),
        raw: serde_json::to_value(&s.raw).unwrap_or_default(),
    };
    let _ = std::thread::spawn(move || crate::store::insert_entry_features(&row));
}

/// Grade a scored entry by its R (Day Trader). Best-effort; nothing happens for an empty id.
pub fn grade(id: &str, r: f64, now: i64) {
    if id.is_empty() {
        return;
    }
    let id = id.to_string();
    let _ = std::thread::spawn(move || crate::store::grade_entry(&id, r, now));
}

/// Grade a scored entry from its entry and exit prices (Algo). Best-effort.
pub fn grade_px(id: &str, entry: f64, exit: f64, now: i64) {
    if id.is_empty() {
        return;
    }
    let id = id.to_string();
    let _ = std::thread::spawn(move || crate::store::grade_entry_px(&id, entry, exit, now));
}

// ───────────────────────────── the learning agent ─────────────────────────────

/// Loads the stored models into memory (at start and every 10 minutes) and refits them once
/// per New York day, after the US close (Clock phase Post), from every graded entry.
pub struct ScoreAgent {
    pub cfg: Arc<dyn Fn() -> Config + Send + Sync>,
}

impl Agent for ScoreAgent {
    fn name(&self) -> &'static str {
        "score"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(120));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut done = String::new();
            let mut loaded = 0i64;
            loop {
                tick.tick().await;
                let now = chrono::Utc::now().timestamp();
                if now - loaded >= 600 {
                    loaded = now;
                    let _ = tokio::task::spawn_blocking(reload).await;
                }
                let cfg = (self.cfg)().score;
                if !cfg.enabled || !cfg.learn || bus.phase(Market::Us) != crate::clock::SessionPhase::Post {
                    continue;
                }
                let day = Market::Us.at(now).format("%Y-%m-%d").to_string();
                if done == day {
                    continue;
                }
                done = day;
                let fitted = tokio::task::spawn_blocking(move || learn(&cfg, now)).await.unwrap_or_default();
                loaded = now;
                if !fitted.is_empty() {
                    crate::store::record("score_learned", "us", "", &serde_json::json!({ "kinds": fitted }));
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// A US regular-session 5-minute bar at New York `d` `h:m`.
    fn bar(d: u32, h: u32, m: u32, o: f64, c: f64, v: f64) -> Bar {
        let t = chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp();
        Bar { t, o, h: o.max(c) + 0.05, l: o.min(c) - 0.05, c, v }
    }

    /// `days` sessions from Dec 7: each opens at `open + k·step`, 12 bars from 9:30 drifting by
    /// `drift` per bar, volume `vol`. Weekends skipped.
    fn series(days: usize, open: f64, step: f64, drift: f64, vol: f64) -> Vec<Bar> {
        let mut out = vec![];
        let mut d = 7;
        for k in 0..days {
            while matches!(chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap().format("%a").to_string().as_str(), "Sat" | "Sun") {
                d += 1;
            }
            let mut px = open + k as f64 * step;
            for j in 0..12 {
                let (h, m) = (9 + (30 + 5 * j) / 60, (30 + 5 * j) % 60);
                out.push(bar(d, h, m, px, px + drift, vol));
                px += drift;
            }
            d += 1;
        }
        out
    }

    #[test]
    fn relative_strength_since_the_open_and_over_five_sessions() {
        let stock = series(7, 100.0, 1.0, 0.1, 1000.0);
        let spy = series(7, 500.0, 0.0, 0.0, 1000.0);
        let s = pct_since_open(&stock, Market::Us).unwrap();
        assert!((s - 1.2 / 106.0 * 100.0).abs() < 1e-9, "{s}");
        assert_eq!(pct_since_open(&spy, Market::Us), Some(0.0));
        let rs = relative_strength(Some(s), pct_since_open(&spy, Market::Us)).unwrap();
        assert!(rs > 1.0);
        // 5 sessions back: the close of session 1 (101 + 1.2) to the last (106 + 1.2).
        let five = pct_over_sessions(&stock, Market::Us, 5).unwrap();
        assert!((five - (107.2 / 102.2 - 1.0) * 100.0).abs() < 1e-9, "{five}");
        assert_eq!(pct_over_sessions(&stock, Market::Us, 7), None);
        assert_eq!(relative_strength(None, Some(1.0)), None);
    }

    #[test]
    fn sector_etfs_by_map_then_scanner_sector() {
        assert_eq!(sector_etf("NASDAQ:AAPL", None), Some("XLK"));
        assert_eq!(sector_etf("META", Some("Technology Services")), Some("XLC"), "static map wins");
        assert_eq!(sector_etf("XYZ", Some("Finance")), Some("XLF"));
        assert_eq!(sector_etf("XYZ", Some("Consumer Non-Durables")), Some("XLP"));
        assert_eq!(sector_etf("XYZ", Some("Miscellaneous")), None);
        assert_eq!(sector_etf("XYZ", None), None);
        assert_eq!(sector_etf("BHP.AX", Some("Non-Energy Minerals")), None, "no SPDR ETFs for the ASX");
    }

    #[test]
    fn relvol_gap_atr_and_level_room() {
        // Four quiet sessions, then a session at 3x volume.
        let mut b = series(4, 100.0, 0.0, 0.0, 1000.0);
        b.extend(series(5, 100.0, 0.0, 0.0, 3000.0).into_iter().skip(48));
        let rv = rel_volume(&b, Market::Us).unwrap();
        assert!((rv - 3.0).abs() < 1e-9, "{rv}");
        // Gap: session 2 opens 2% above session 1's close.
        let g = series(2, 100.0, 2.0, 0.0, 1.0);
        assert!((gap_pct(&g, Market::Us).unwrap() - 2.0).abs() < 1e-9);
        assert!(daily_atr(&series(5, 100.0, 0.0, 0.1, 1.0), Market::Us).unwrap() > 0.0);
        assert_eq!(level_room_atr(&[101.0, 99.0, 104.0], 100.0, 2.0, true), Some(0.5));
        assert_eq!(level_room_atr(&[101.0, 99.0], 100.0, 2.0, false), Some(0.5));
        assert_eq!(level_room_atr(&[99.0], 100.0, 2.0, true), Some(3.0), "nothing ahead: open room");
        assert_eq!(level_room_atr(&[], 100.0, 2.0, true), None);
        assert_eq!(minutes_since_open(Market::Us, bar(10, 10, 0, 1.0, 1.0, 1.0).t), Some(30.0));
        assert_eq!(minutes_since_open(Market::Us, bar(10, 8, 0, 1.0, 1.0, 1.0).t), None);
    }

    #[test]
    fn missing_features_contribute_nothing() {
        let x: X = [None; N];
        let (s, c) = score(&x, &Model::prior(true));
        assert!((s - FULL_SIZE_AT).abs() < 1e-9, "no readings: the full-size line");
        assert!(c.iter().all(|v| *v == 0.0));
        let sc = score_raw_with(&Raw::default(), true, true, &Model::prior(true));
        assert_eq!(sc.top3(), "no readings");
    }

    fn score_raw_with(raw: &Raw, long: bool, momentum: bool, m: &Model) -> Scored {
        let x = encode(raw, long, momentum);
        let (s, contrib) = score(&x, m);
        Scored { kind: "t".into(), score: s, x, contrib, raw: raw.clone(), learned_n: 0 }
    }

    #[test]
    fn prior_signs_reward_strength_and_punish_chasing_and_spread() {
        let w = Model::prior(true);
        let base = Raw::default();
        let strong = Raw { rs_bench_day: Some(1.5), relvol: Some(3.0), catalyst: Some(CatalystKind::EarningsBeat), catalyst_q: Some(0.9), regime: Some("trend".into()), ..base.clone() };
        let s_long = score_raw_with(&strong, true, true, &w).score;
        assert!(s_long > 0.8, "{s_long}");
        // The same readings for a short: strength against it, a bullish catalyst against it.
        let s_short = score_raw_with(&strong, false, true, &w).score;
        assert!(s_short < FULL_SIZE_AT && s_short < s_long, "{s_short}");
        // Chasing 3.5σ above VWAP costs more than sitting at +1σ.
        let at1 = score_raw_with(&Raw { vwap_z: Some(1.0), ..base.clone() }, true, true, &w).score;
        let chase = score_raw_with(&Raw { vwap_z: Some(3.5), ..base.clone() }, true, true, &w).score;
        assert!(chase < at1, "{chase} vs {at1}");
        // A wide spread (0.3R) pulls the score down.
        let wide = score_raw_with(&Raw { spread_r: Some(0.3), ..base.clone() }, true, true, &w);
        assert!(wide.score < FULL_SIZE_AT);
        assert!(wide.top3().starts_with("spread_r -"), "{}", wide.top3());
        // A fade wants no news: a catalyst lowers it, "no catalyst" raises it.
        let fade_news = score_raw_with(&Raw { catalyst: Some(CatalystKind::EarningsBeat), catalyst_q: Some(0.9), ..base.clone() }, true, false, &Model::prior(false)).score;
        let fade_none = score_raw_with(&Raw { catalyst: Some(CatalystKind::None), ..base.clone() }, true, false, &Model::prior(false)).score;
        assert!(fade_none > FULL_SIZE_AT && fade_news < FULL_SIZE_AT);
        // Unknown regime is missing, not negative.
        assert_eq!(encode(&Raw { regime: None, ..base }, true, true)[5], None);
    }

    #[test]
    fn the_score_only_skips_or_shrinks() {
        let cfg = ScoreCfg::default();
        assert_eq!(size_factor(0.34, &cfg), 0.0);
        assert!((size_factor(0.35, &cfg) - 0.5).abs() < 1e-9);
        assert!((size_factor(0.475, &cfg) - 0.75).abs() < 1e-9);
        assert_eq!(size_factor(0.6, &cfg), 1.0);
        assert_eq!(size_factor(0.99, &cfg), 1.0);
        assert_eq!(size_factor(f64::NAN, &cfg), 1.0, "no score: no change");
        for s in [0.0, 0.2, 0.36, 0.5, 0.59, 0.6, 1.0] {
            for q in [1.0, 3.0, 7.0, 100.0] {
                assert!(apply_qty(q, s, &cfg) <= q, "never above the risk gate's size");
            }
        }
        assert_eq!(apply_qty(100.0, 0.475, &cfg), 75.0);
        assert_eq!(apply_qty(1.0, 0.36, &cfg), 1.0, "a 1-share trade is shrunk to 1, not skipped");
        assert_eq!(apply_qty(3.0, 0.36, &cfg), 1.0);
        assert_eq!(apply_qty(1.0, 0.34, &cfg), 0.0, "under the floor: skipped");
        assert_eq!(apply_qty(0.5, 0.9, &cfg), 0.0, "under one unit: nothing to trade");
        assert_eq!(apply_qty(10.0, 0.9, &cfg), 10.0);
        // A floor above the full-size line is clamped to it.
        assert_eq!(size_factor(0.61, &ScoreCfg { score_floor: 0.9, ..cfg.clone() }), 1.0);
    }

    /// 400 synthetic trades: hits when relvol (x[3]) is high; spread (x[9]) has no effect.
    fn synthetic(n: usize, strength: f64) -> (Vec<X>, Vec<bool>) {
        let mut seed = 7u64;
        let mut rnd = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f64 / (1u64 << 31) as f64) * 2.0 - 1.0
        };
        let (mut xs, mut ys) = (vec![], vec![]);
        for _ in 0..n {
            let mut x: X = [None; N];
            x[3] = Some(rnd() * 2.0 + 0.5);
            x[9] = Some(rnd().abs() * 3.0);
            let noise = rnd();
            ys.push((x[3].unwrap() - 0.5) * strength + noise > 0.0);
            xs.push(x);
        }
        (xs, ys)
    }

    #[test]
    fn learning_finds_the_feature_that_predicts_hits_and_shrinks_to_the_prior() {
        let p = Model::prior(true);
        let (xs, ys) = synthetic(400, 1.5);
        let m = learned_model(&xs, &ys, true, 100);
        assert_eq!(m.n, 400);
        assert!(m.w[3] > 0.6 && m.w[3] <= MAX_W, "relvol learned positive, within the cap: {}", m.w[3]);
        assert!(m.w[9].abs() < 0.4, "spread had no effect: pulled toward 0 from the prior: {}", m.w[9]);
        assert!((m.w[0] - p.w[0]).abs() < 1e-6, "features never seen stay at the prior");
        assert!((m.mean[3] - feature_means(&xs)[3]).abs() < 1e-12 && m.mean[3] > 0.3, "centred on the training mean");
        // A candidate at the training mean scores the neutral line, whatever the weight.
        let mut at_mean: X = [None; N];
        at_mean[3] = Some(m.mean[3]);
        assert!((score(&at_mean, &m).0 - FULL_SIZE_AT).abs() < 1e-9);
        // Few trades: blended toward the prior (means too); under 10: the prior.
        let m50 = learned_model(&xs[..50], &ys[..50], true, 100);
        assert!((m50.mean[3] - 0.5 * feature_means(&xs[..50])[3]).abs() < 1e-12);
        assert_eq!(learned_model(&xs[..9], &ys[..9], true, 100), p);
        // A perfectly separating feature never takes a weight past the cap.
        let (xs2, ys2) = synthetic(400, 50.0);
        let m2 = learned_model(&xs2, &ys2, true, 100);
        assert!(m2.w.iter().all(|w| w.abs() <= MAX_W), "{:?}", m2.w);
        // JSON round trip of a stored vector.
        let j = serde_json::to_value(xs[0]).unwrap();
        assert_eq!(x_from_json(&j), Some(xs[0]));
        assert_eq!(x_from_json(&serde_json::json!([1.0])), None);
        assert!(ridge_lambda(400) > ridge_lambda(100) && ridge_lambda(0) == 2.0);
    }

    #[test]
    fn a_fit_that_does_not_converge_is_not_used() {
        // No usable data: no fit (the caller keeps the prior). A fit is returned only once the
        // gradient is under FIT_TOL per trade.
        assert_eq!(fit(&[], &[], &[0.0; N], &prior(true), 2.0), None);
        let (xs, ys) = synthetic(50, 1.5);
        assert_eq!(fit(&xs, &ys[..10], &[0.0; N], &prior(true), 2.0), None, "mismatched data");
        assert!(fit(&xs, &ys, &feature_means(&xs), &prior(true), 2.0).is_some());
    }

    #[test]
    fn the_skip_guard_measures_recent_entries() {
        let cfg = ScoreCfg::default();
        let mut harsh = Model::prior(true);
        harsh.w[9] = -1.0;
        let mut wide: X = [None; N];
        wide[9] = Some(3.0);
        let mut tight: X = [None; N];
        tight[9] = Some(0.0);
        let recent = vec![wide, wide, tight, tight, tight];
        assert!((skip_share(&harsh, &recent, &cfg) - 0.4).abs() < 1e-9, "2 of 5 under the floor");
        assert!(skip_share(&harsh, &recent, &cfg) > MAX_SKIP_SHARE, "the guard would keep the prior");
        assert_eq!(skip_share(&Model::prior(true), &[tight], &cfg), 0.0);
        assert_eq!(skip_share(&harsh, &[], &cfg), 0.0);
    }

    #[test]
    fn models_load_from_stored_rows() {
        let row = |ctx: &str, w: f64| crate::store::AgentWeight { role: "score:daytrader:orb".into(), context: ctx.into(), w, n: 120, updated: 1 };
        let m = models_from_rows(&[row("relvol", 0.9), row("mean:relvol", 0.7), row("spread_r", -5.0), row("bogus", 1.0)]);
        let o = m["score:daytrader:orb"];
        assert_eq!((o.w[3], o.mean[3], o.n), (0.9, 0.7, 120));
        assert_eq!(o.w[9], -MAX_W, "clamped on load");
        assert_eq!(o.w[0], prior(true)[0], "unstored features keep the prior");
        // Nothing loaded: the prior, without touching the database.
        assert_eq!(model_for("algo:nothing_here", true), Model::prior(true));
    }

    #[test]
    fn the_pass_budget_runs_out() {
        let mut c = ScoreClock::new(&ScoreCfg { score_pass_cap_s: 6, ..Default::default() });
        assert_eq!(c.wait(), Some(GATHER_WAIT));
        c.spend(Duration::from_secs(4));
        assert_eq!(c.wait(), Some(Duration::from_secs(2)));
        c.spend(Duration::from_millis(1500));
        assert_eq!(c.wait(), None, "cached bars only from here");
    }

    #[test]
    fn kinds_split_momentum_and_fades() {
        assert!(momentum_kind("daytrader:orb"));
        assert!(!momentum_kind("daytrader:gap_fade"));
        assert!(momentum_kind("algo:orb_1h"));
        assert_eq!(role("daytrader:orb"), "score:daytrader:orb");
    }

    #[test]
    fn readings_from_synthetic_bars() {
        let stock = series(7, 100.0, 1.0, 0.1, 1000.0);
        let spy = series(7, 500.0, 0.0, 0.0, 1000.0);
        let last = stock.last().unwrap();
        let i = Inputs { stock: &stock, bench: &spy, sector: &[], sector_etf: None, catalyst: None, regime: "unknown".into(), price: last.c, stop: last.c - 1.0, bid: Some(last.c - 0.01), ask: Some(last.c + 0.01), };
        let r = readings(&i, Market::Us, last.t);
        assert!(r.rs_bench_day.unwrap() > 1.0);
        assert!(r.rs_bench_5d.is_some());
        assert_eq!(r.rs_sector_day, None, "no sector ETF: missing");
        assert!((r.spread_r.unwrap() - 0.02).abs() < 1e-9);
        assert_eq!(r.regime, None);
        assert!(r.vwap_z.unwrap() > 0.0, "closing at the high of an up day: above VWAP");
        assert!(r.minutes_open.is_some() && r.gap_pct.is_some() && r.atr_pct.is_some());
        let x = encode(&r, true, true);
        assert_eq!(x[2], None);
        assert_eq!(x[5], None);
    }
}
