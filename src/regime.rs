//! The Regime agent: what kind of tape the US market (and the ASX) is in, every 5 minutes of
//! each market's session.
//!
//! Inputs (all from Yahoo through src/bars.rs):
//! * VIX and VIX3M daily closes: fear level and term structure (VIX above VIX3M = backwardation,
//!   the market paying up for near-term protection);
//! * SPY and QQQ 5-minute bars: price against the session VWAP, ADX(14), Choppiness(14) and
//!   Kaufman's efficiency ratio over 20 bars;
//! * breadth: RSP's (equal-weight S&P 500) day move minus SPY's.
//!
//! [`classify`] is pure. The rules, in order:
//! 1. **Stress** when VIX/VIX3M > 1 or VIX > 30: size × 0.5, momentum allowed, mean reversion
//!    not (falling knives).
//! 2. **Trend** when ADX > 25, CHOP < 38.2 or ER > 0.35: momentum allowed, mean reversion not.
//! 3. **Chop** when CHOP > 61.8 and ADX < 20: mean reversion allowed, momentum not.
//! 4. Anything else, or missing data: **Unknown**, size 1.0 and nothing blocked.
//!
//! **ASX** ([`read_asx`]): the S&P/ASX 200 (Yahoo `^AXJO`) 5-minute bars for ADX, CHOP, ER and
//! VWAP, its daily bars for the day's move when the 5-minute bars lack the prior session, the
//! S&P/ASX 200 VIX (`^AXVI`) as the fear gauge (when Yahoo has no A-VIX, the US VIX and
//! VIX/VIX3M stand in), and breadth as the equal-weight ASX ETF (`MVW.AX`) day move minus the
//! index's (missing when either is). Same rules, same "missing → Unknown, size 1.0".
//!
//! The US reading is published on the bus's `Regime` watch, the ASX one in this module. The risk gate multiplies the risk per
//! trade by `size_mult` ([`size_mult_now`]); the Day Trader and the Algo skip the entries the
//! regime rules out ([`allows`]). A reading older than [`MAX_AGE_S`] counts as Unknown.

use crate::bars::{self, Bar};
use crate::bus::{Agent, Bus, Event};
use crate::clock::StrategyKind;
use crate::indicators as ind;
use crate::market::Market;
use anyhow::Result;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// A reading older than this (seconds) is ignored: 12 hours, so the last session's reading
/// does not carry into the next day.
pub const MAX_AGE_S: i64 = 12 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegimeLabel {
    Trend,
    Chop,
    Stress,
    #[default]
    Unknown,
}

impl RegimeLabel {
    pub fn key(self) -> &'static str {
        match self {
            RegimeLabel::Trend => "trend",
            RegimeLabel::Chop => "chop",
            RegimeLabel::Stress => "stress",
            RegimeLabel::Unknown => "unknown",
        }
    }
}

/// The market regime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Regime {
    pub label: RegimeLabel,
    /// Position-size multiplier (1.0 = normal; never above 1).
    pub size_mult: f64,
    /// Breakout / trend-following entries allowed.
    #[serde(default = "yes")]
    pub momentum_ok: bool,
    /// Fades and reversion-to-VWAP entries allowed.
    #[serde(default = "yes")]
    pub mean_rev_ok: bool,
    /// The readings behind the label, in plain words.
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Unix seconds of the reading (0 = never read).
    pub at: i64,
}

fn yes() -> bool {
    true
}

impl Default for Regime {
    fn default() -> Self {
        Self { label: RegimeLabel::Unknown, size_mult: 1.0, momentum_ok: true, mean_rev_ok: true, reasons: vec![], at: 0 }
    }
}

impl Regime {
    /// One line for logs and the UI.
    pub fn describe(&self) -> String {
        let mut s = format!("{} (size ×{:.2})", self.label.key(), self.size_mult);
        if !self.momentum_ok {
            s.push_str(", no momentum entries");
        }
        if !self.mean_rev_ok {
            s.push_str(", no mean-reversion entries");
        }
        if !self.reasons.is_empty() {
            s.push_str(": ");
            s.push_str(&self.reasons.join("; "));
        }
        s
    }
}

/// What the classifier reads. Every field is optional: missing data never blocks anything.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    pub vix: Option<f64>,
    pub vix3m: Option<f64>,
    pub adx: Option<f64>,
    pub chop: Option<f64>,
    pub er: Option<f64>,
    /// Index price against its session VWAP, %.
    pub vwap_pct: Option<f64>,
    /// RSP's day move minus SPY's, percentage points.
    pub breadth: Option<f64>,
}

/// Label the regime from its inputs (see the module rules).
pub fn classify(i: &Inputs, at: i64) -> Regime {
    let mut r = Regime { at, ..Default::default() };
    let f = |x: Option<f64>| x.filter(|v| v.is_finite());
    let (vix, vix3m, adx, chop, er) = (f(i.vix), f(i.vix3m), f(i.adx), f(i.chop), f(i.er));
    if let Some(v) = vix {
        r.reasons.push(format!("VIX {v:.1}"));
    }
    let ratio = match (vix, vix3m) {
        (Some(a), Some(b)) if b > 0.0 => Some(a / b),
        _ => None,
    };
    if let Some(x) = ratio {
        r.reasons.push(format!("VIX/VIX3M {x:.2}{}", if x > 1.0 { " (backwardation)" } else { "" }));
    }
    if let Some(x) = adx {
        r.reasons.push(format!("ADX {x:.0}"));
    }
    if let Some(x) = chop {
        r.reasons.push(format!("CHOP {x:.0}"));
    }
    if let Some(x) = er {
        r.reasons.push(format!("ER {x:.2}"));
    }
    if let Some(x) = f(i.vwap_pct) {
        r.reasons.push(format!("SPY/QQQ {x:+.2}% vs VWAP"));
    }
    if let Some(x) = f(i.breadth) {
        r.reasons.push(format!("breadth (RSP−SPY) {x:+.2} pts{}", if x < -0.3 { ", narrow" } else { "" }));
    }
    if ratio.is_some_and(|x| x > 1.0) || vix.is_some_and(|v| v > 30.0) {
        r.label = RegimeLabel::Stress;
        r.size_mult = 0.5;
        r.mean_rev_ok = false;
        return r;
    }
    if adx.is_none() && chop.is_none() && er.is_none() {
        r.reasons.push("no index bars".into());
        return r;
    }
    if adx.is_some_and(|x| x > 25.0) || chop.is_some_and(|x| x < 38.2) || er.is_some_and(|x| x > 0.35) {
        r.label = RegimeLabel::Trend;
        r.mean_rev_ok = false;
    } else if chop.is_some_and(|x| x > 61.8) && adx.is_some_and(|x| x < 20.0) {
        r.label = RegimeLabel::Chop;
        r.momentum_ok = false;
    }
    r
}

/// Kaufman efficiency ratio over the last `n` closes: net move ÷ total path (0 = noise, 1 = a
/// straight line).
pub fn efficiency_ratio(c: &[f64], n: usize) -> Option<f64> {
    if n == 0 || c.len() <= n {
        return None;
    }
    let w = &c[c.len() - n - 1..];
    let path: f64 = w.windows(2).map(|x| (x[1] - x[0]).abs()).sum();
    (path > 0.0).then(|| (w[n] - w[0]).abs() / path)
}

/// The trend readings of one index from its 5-minute bars (regular session, oldest first).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Trendiness {
    pub adx: Option<f64>,
    pub chop: Option<f64>,
    pub er: Option<f64>,
    /// Last close against today's session VWAP, %.
    pub vwap_pct: Option<f64>,
    /// Last close against the prior session's close, %.
    pub day_pct: Option<f64>,
}

fn last_finite(x: &[f64]) -> Option<f64> {
    x.last().copied().filter(|v| v.is_finite())
}

/// ADX(14), CHOP(14), ER(20), price vs VWAP and the day's move from 5-minute bars.
pub fn trendiness(bars: &[Bar], mk: Market) -> Trendiness {
    let reg: Vec<Bar> = bars
        .iter()
        .filter(|b| {
            // Bad data (non-finite prices, high below low) is left out.
            if !(b.o.is_finite() && b.h.is_finite() && b.l.is_finite() && b.c.is_finite() && b.h >= b.l) {
                return false;
            }
            let d = mk.at(b.t);
            let m = chrono::Timelike::hour(&d) * 60 + chrono::Timelike::minute(&d);
            m >= mk.open_min() && m < mk.close_on(d.date_naive())
        })
        .copied()
        .collect();
    let Some(last) = reg.last() else { return Trendiness::default() };
    let day = mk.at(last.t).date_naive();
    let today: Vec<Bar> = reg.iter().filter(|b| mk.at(b.t).date_naive() == day).copied().collect();
    let prev_close = reg.iter().rev().find(|b| mk.at(b.t).date_naive() < day).map(|b| b.c);
    let c = ind::closes(&reg);
    Trendiness {
        adx: last_finite(&ind::adx(&reg, 14)),
        chop: last_finite(&ind::chop(&reg, 14)),
        er: efficiency_ratio(&c, 20),
        vwap_pct: crate::levels::vwap_sd(&today).filter(|(v, _)| *v > 0.0).map(|(v, _)| (last.c / v - 1.0) * 100.0),
        day_pct: prev_close.filter(|p| *p > 0.0).map(|p| (last.c / p - 1.0) * 100.0),
    }
}

fn mean(v: &[Option<f64>]) -> Option<f64> {
    let x: Vec<f64> = v.iter().flatten().copied().collect();
    (!x.is_empty()).then(|| x.iter().sum::<f64>() / x.len() as f64)
}

/// Build the classifier's inputs from the raw readings (SPY and QQQ averaged).
pub fn inputs(vix: Option<f64>, vix3m: Option<f64>, spy: &Trendiness, qqq: &Trendiness, rsp_day_pct: Option<f64>) -> Inputs {
    Inputs {
        vix,
        vix3m,
        adx: mean(&[spy.adx, qqq.adx]),
        chop: mean(&[spy.chop, qqq.chop]),
        er: mean(&[spy.er, qqq.er]),
        vwap_pct: mean(&[spy.vwap_pct, qqq.vwap_pct]),
        breadth: match (rsp_day_pct, spy.day_pct) {
            (Some(a), Some(b)) => Some(a - b),
            _ => None,
        },
    }
}

// ───────────────────────────── reading it ─────────────────────────────

/// The current regime of `mk` (the US from the global bus, the ASX from the ASX reading), or
/// Unknown when there is none or it is stale.
pub fn current(mk: Market, now: i64) -> Regime {
    match mk {
        Market::Asx => fresh(asx_reading(), now),
        Market::Us => match crate::bus::global() {
            Some(b) => fresh(b.regime(), now),
            None => Regime::default(),
        },
    }
}

static ASX: std::sync::Mutex<Option<Regime>> = std::sync::Mutex::new(None);

/// The last ASX reading (Unknown before the first).
pub fn asx_reading() -> Regime {
    ASX.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Store a new ASX reading.
pub fn set_asx(r: Regime) {
    *ASX.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
}

/// `r`, or Unknown when it is older than [`MAX_AGE_S`].
pub fn fresh(r: Regime, now: i64) -> Regime {
    if r.at > 0 && now - r.at <= MAX_AGE_S { r } else { Regime::default() }
}

/// The size multiplier for new risk in `mk` now: in (0, 1], 1.0 without a fresh reading.
pub fn size_mult_now(mk: Market) -> f64 {
    clamp_mult(current(mk, chrono::Utc::now().timestamp()).size_mult)
}

/// Keep a multiplier in (0, 1]: the regime can only shrink risk.
pub fn clamp_mult(m: f64) -> f64 {
    if m.is_finite() && m > 0.0 { m.min(1.0) } else { 1.0 }
}

/// Does the regime allow an entry of this kind? `r` is `mk`'s own reading ([`current`]); an
/// Unknown reading blocks nothing. Err carries the reason.
pub fn allows(mk: Market, r: &Regime, kind: StrategyKind) -> std::result::Result<(), String> {
    let _ = mk;
    match kind {
        StrategyKind::Momentum | StrategyKind::LastHalfHour if !r.momentum_ok => Err(format!("the market regime is {}: no momentum entries", r.label.key())),
        StrategyKind::MeanReversion if !r.mean_rev_ok => Err(format!("the market regime is {}: no mean-reversion entries", r.label.key())),
        _ => Ok(()),
    }
}

// ───────────────────────────── the agent ─────────────────────────────

async fn last_close(http: &reqwest::Client, sym: &str) -> Option<f64> {
    bars::fetch_range(http, sym, "1d", "5d").await.ok()?.last().map(|b| b.c).filter(|c| *c > 0.0)
}

async fn trend_of(http: &reqwest::Client, sym: &str) -> Trendiness {
    match bars::fetch_range(http, sym, "5m", "5d").await {
        Ok(b) => trendiness(&b, Market::Us),
        Err(_) => Trendiness::default(),
    }
}

/// Read every input and classify.
pub async fn read(http: &reqwest::Client, now: i64) -> Regime {
    let (vix, vix3m, spy, qqq, rsp) = tokio::join!(last_close(http, "^VIX"), last_close(http, "^VIX3M"), trend_of(http, "SPY"), trend_of(http, "QQQ"), trend_of(http, "RSP"));
    classify(&inputs(vix, vix3m, &spy, &qqq, rsp.day_pct), now)
}

/// The ASX classifier's inputs. `axvi`: the S&P/ASX 200 VIX; without it the US VIX and VIX3M
/// stand in (the US fear ratio). `axjo`: the index's 5-minute readings; `axjo_daily_pct`: its day
/// move from daily bars, used when the 5-minute bars have no prior session; `mvw_day_pct`: the
/// equal-weight ETF's day move (breadth = it minus the index's; missing when either is).
pub fn asx_inputs(axvi: Option<f64>, us_vix: Option<f64>, us_vix3m: Option<f64>, axjo: &Trendiness, axjo_daily_pct: Option<f64>, mvw_day_pct: Option<f64>) -> Inputs {
    let (vix, vix3m) = match axvi.filter(|v| v.is_finite() && *v > 0.0) {
        Some(a) => (Some(a), None),
        None => (us_vix, us_vix3m),
    };
    let idx_day = axjo.day_pct.or(axjo_daily_pct);
    Inputs {
        vix,
        vix3m,
        adx: axjo.adx,
        chop: axjo.chop,
        er: axjo.er,
        vwap_pct: axjo.vwap_pct,
        breadth: match (mvw_day_pct, idx_day) {
            (Some(a), Some(b)) => Some(a - b),
            _ => None,
        },
    }
}

/// Classify the ASX: [`classify`] on [`asx_inputs`], with the reasons naming the ASX sources.
pub fn classify_asx(i: &Inputs, axvi_used: bool, at: i64) -> Regime {
    let mut r = classify(i, at);
    for x in r.reasons.iter_mut() {
        if axvi_used && x.starts_with("VIX ") {
            *x = format!("A-VIX {}", &x[4..]);
        } else if x.starts_with("SPY/QQQ") {
            *x = x.replacen("SPY/QQQ", "ASX 200", 1);
        } else if x.starts_with("breadth (RSP−SPY)") {
            *x = x.replacen("breadth (RSP−SPY)", "breadth (MVW−ASX 200)", 1);
        }
    }
    if !axvi_used && r.reasons.iter().any(|x| x.starts_with("VIX")) {
        r.reasons.push("no A-VIX: US VIX used".into());
    }
    r.reasons.insert(0, "ASX".into());
    r
}

async fn day_pct_daily(http: &reqwest::Client, sym: &str) -> Option<f64> {
    let b = bars::fetch_range(http, sym, "1d", "1mo").await.ok()?;
    let n = b.len();
    (n >= 2 && b[n - 2].c > 0.0).then(|| (b[n - 1].c / b[n - 2].c - 1.0) * 100.0)
}

async fn trend_of_asx(http: &reqwest::Client, sym: &str) -> Trendiness {
    match bars::fetch_range(http, sym, "5m", "5d").await {
        Ok(b) => trendiness(&b, Market::Asx),
        Err(_) => Trendiness::default(),
    }
}

/// Read every ASX input and classify.
pub async fn read_asx(http: &reqwest::Client, now: i64) -> Regime {
    let (axvi, axjo, axjo_d, mvw) = tokio::join!(last_close(http, "^AXVI"), trend_of_asx(http, "^AXJO"), day_pct_daily(http, "^AXJO"), trend_of_asx(http, "MVW.AX"));
    let (vix, vix3m) = if axvi.is_some() { (None, None) } else { tokio::join!(last_close(http, "^VIX"), last_close(http, "^VIX3M")) };
    classify_asx(&asx_inputs(axvi, vix, vix3m, &axjo, axjo_d, mvw.day_pct), axvi.is_some(), now)
}

/// Refreshes the regime every `every` while the US regular session is open, and the ASX
/// regime every `every` while the ASX regular session is open.
pub struct RegimeAgent {
    pub http: reqwest::Client,
    pub every: Duration,
}

impl RegimeAgent {
    pub fn new(http: reqwest::Client) -> Self {
        Self { http, every: Duration::from_secs(300) }
    }
}

impl Agent for RegimeAgent {
    fn name(&self) -> &'static str {
        "regime"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last = 0i64;
            let mut last_asx = 0i64;
            loop {
                tick.tick().await;
                let now = chrono::Utc::now().timestamp();
                if bus.phase(Market::Asx).regular() && now - last_asx >= self.every.as_secs() as i64 {
                    last_asx = now;
                    let r = read_asx(&self.http, now).await;
                    let before = asx_reading();
                    if before.label != r.label || (before.size_mult - r.size_mult).abs() > 1e-9 {
                        bus.emit("regime", Some("ASX"), Event::RegimeChanged { label: r.label.key().into(), size_mult: r.size_mult, reasons: r.reasons.clone() });
                    }
                    set_asx(r);
                }
                if !bus.phase(Market::Us).regular() || now - last < self.every.as_secs() as i64 {
                    continue;
                }
                last = now;
                let r = read(&self.http, now).await;
                let before = bus.regime();
                if before.label != r.label || (before.size_mult - r.size_mult).abs() > 1e-9 {
                    bus.emit("regime", None, Event::RegimeChanged { label: r.label.key().into(), size_mult: r.size_mult, reasons: r.reasons.clone() });
                }
                bus.set_regime(r);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn inp(vix: f64, vix3m: f64, adx: f64, chop: f64, er: f64) -> Inputs {
        Inputs { vix: Some(vix), vix3m: Some(vix3m), adx: Some(adx), chop: Some(chop), er: Some(er), ..Default::default() }
    }

    #[test]
    fn classifies_by_the_rules() {
        let s = classify(&inp(22.0, 20.0, 30.0, 30.0, 0.5), 1);
        assert_eq!(s.label, RegimeLabel::Stress);
        assert_eq!(s.size_mult, 0.5);
        assert!(s.momentum_ok && !s.mean_rev_ok);
        assert_eq!(classify(&inp(31.0, 33.0, 15.0, 70.0, 0.1), 1).label, RegimeLabel::Stress);
        let t = classify(&inp(15.0, 17.0, 28.0, 50.0, 0.2), 1);
        assert_eq!((t.label, t.size_mult, t.momentum_ok, t.mean_rev_ok), (RegimeLabel::Trend, 1.0, true, false));
        assert_eq!(classify(&inp(15.0, 17.0, 18.0, 35.0, 0.2), 1).label, RegimeLabel::Trend);
        assert_eq!(classify(&inp(15.0, 17.0, 18.0, 50.0, 0.4), 1).label, RegimeLabel::Trend);
        let c = classify(&inp(15.0, 17.0, 15.0, 65.0, 0.1), 1);
        assert_eq!((c.label, c.momentum_ok, c.mean_rev_ok), (RegimeLabel::Chop, false, true));
        // In between: unknown, nothing blocked.
        let m = classify(&inp(15.0, 17.0, 22.0, 50.0, 0.2), 1);
        assert_eq!((m.label, m.size_mult, m.momentum_ok, m.mean_rev_ok), (RegimeLabel::Unknown, 1.0, true, true));
    }

    #[test]
    fn missing_data_is_unknown_and_blocks_nothing() {
        let r = classify(&Inputs::default(), 5);
        assert_eq!(r, Regime { at: 5, reasons: vec!["no index bars".into()], ..Default::default() });
        assert!(allows(Market::Us, &r, StrategyKind::Momentum).is_ok() && allows(Market::Us, &r, StrategyKind::MeanReversion).is_ok());
        // VIX alone can still say stress.
        assert_eq!(classify(&Inputs { vix: Some(35.0), ..Default::default() }, 5).label, RegimeLabel::Stress);
        // Stale readings are ignored.
        let s = classify(&inp(31.0, 20.0, 30.0, 30.0, 0.5), 100);
        assert_eq!(fresh(s.clone(), 100 + MAX_AGE_S).label, RegimeLabel::Stress);
        assert_eq!(fresh(s, 101 + MAX_AGE_S).label, RegimeLabel::Unknown);
        assert_eq!(clamp_mult(2.0), 1.0);
        assert_eq!(clamp_mult(0.0), 1.0);
        assert_eq!(clamp_mult(0.5), 0.5);
    }

    #[test]
    fn bad_index_bars_never_panic() {
        let t0 = Market::Us.tz().with_ymd_and_hms(2026, 12, 16, 9, 30, 0).single().unwrap().timestamp();
        let bars: Vec<Bar> = (0..30).map(|k| Bar { t: t0 + k * 300, o: f64::NAN, h: if k % 2 == 0 { 1.0 } else { 2.0 }, l: 1.5, c: 1.2, v: f64::INFINITY }).collect();
        let t = trendiness(&bars, Market::Us);
        assert_eq!(t, Trendiness::default());
        assert!(trendiness(&[], Market::Us).adx.is_none());
        assert_eq!(efficiency_ratio(&[f64::NAN; 25], 20), None);
    }

    #[test]
    fn allows_by_kind() {
        let chop = classify(&inp(15.0, 17.0, 15.0, 65.0, 0.1), 1);
        assert!(allows(Market::Us, &chop, StrategyKind::Momentum).is_err());
        assert!(allows(Market::Us, &chop, StrategyKind::LastHalfHour).is_err());
        assert!(allows(Market::Us, &chop, StrategyKind::MeanReversion).is_ok());
        let trend = classify(&inp(15.0, 17.0, 30.0, 30.0, 0.5), 1);
        assert!(allows(Market::Us, &trend, StrategyKind::MeanReversion).is_err());
        assert!(allows(Market::Us, &trend, StrategyKind::ExtendedHours).is_ok());
        // The reading is of the US tape: nothing is blocked or shrunk on the ASX.
        assert!(allows(Market::Asx, &chop, StrategyKind::Momentum).is_err(), "the ASX reading is the ASX's own: its rules apply");
        // No ASX reading yet (or a stale one): Unknown, size 1.0.
        assert_eq!(fresh(Regime::default(), 0), Regime::default());
    }

    #[test]
    fn trendiness_on_synthetic_bars() {
        let mk = Market::Us;
        let t0 = mk.tz().with_ymd_and_hms(2026, 12, 16, 9, 30, 0).single().unwrap().timestamp();
        let t1 = mk.tz().with_ymd_and_hms(2026, 12, 17, 9, 30, 0).single().unwrap().timestamp();
        // A clean uptrend: higher highs every bar.
        let mut up = vec![];
        let mut p = 100.0;
        for (start, n) in [(t0, 78), (t1, 40)] {
            for k in 0..n {
                let o = p;
                p += 0.1;
                up.push(Bar { t: start + k * 300, o, h: p + 0.02, l: o - 0.02, c: p, v: 1000.0 });
            }
        }
        let tr = trendiness(&up, mk);
        assert!(tr.adx.unwrap() > 25.0 && tr.er.unwrap() > 0.9 && tr.chop.unwrap() < 38.2, "{tr:?}");
        assert!(tr.vwap_pct.unwrap() > 0.0 && tr.day_pct.unwrap() > 0.0);
        // A sawtooth: no progress.
        let mut saw = vec![];
        for k in 0..78 {
            let c = if k % 2 == 0 { 100.0 } else { 100.5 };
            let odd = (k % 2) as f64;
            saw.push(Bar { t: t0 + k * 300, o: 100.25, h: 100.6 + 0.02 * odd, l: 99.88 + 0.02 * odd, c, v: 1000.0 });
        }
        let s = trendiness(&saw, mk);
        assert!(s.er.unwrap() < 0.1 && s.chop.unwrap() > 61.8 && s.adx.unwrap() < 20.0, "{s:?}");
        let r = classify(&inputs(Some(15.0), Some(17.0), &s, &s, None), 1);
        assert_eq!(r.label, RegimeLabel::Chop);
        assert_eq!(efficiency_ratio(&[1.0, 2.0, 3.0], 2), Some(1.0));
        assert_eq!(efficiency_ratio(&[1.0, 2.0], 2), None);
    }
    #[test]
    fn asx_inputs_use_the_a_vix_or_fall_back_to_the_us_ratio() {
        let ax = Trendiness { adx: Some(30.0), chop: Some(45.0), er: Some(0.2), vwap_pct: Some(0.3), day_pct: Some(0.5) };
        let i = asx_inputs(Some(14.0), Some(40.0), Some(20.0), &ax, None, Some(0.2));
        assert_eq!((i.vix, i.vix3m), (Some(14.0), None), "A-VIX used, no US ratio");
        assert!((i.breadth.unwrap() + 0.3).abs() < 1e-9, "MVW +0.2% vs ASX 200 +0.5%");
        let r = classify_asx(&i, true, 100);
        assert_eq!(r.label, RegimeLabel::Trend);
        assert_eq!(r.reasons[0], "ASX");
        assert!(r.reasons.iter().any(|x| x.starts_with("A-VIX 14")), "{:?}", r.reasons);
        // No A-VIX: the US VIX in backwardation makes it stress.
        let i = asx_inputs(None, Some(25.0), Some(20.0), &ax, None, None);
        assert_eq!(i.breadth, None, "breadth missing without the ETF");
        let r = classify_asx(&i, false, 100);
        assert_eq!((r.label, r.size_mult), (RegimeLabel::Stress, 0.5));
        assert!(r.reasons.iter().any(|x| x == "no A-VIX: US VIX used"));
        // Daily bars fill the index's day move when the 5-minute bars lack it.
        let ax2 = Trendiness { day_pct: None, ..ax };
        assert!((asx_inputs(None, None, None, &ax2, Some(1.0), Some(1.5)).breadth.unwrap() - 0.5).abs() < 1e-9);
        // Nothing at all: Unknown, size 1.0, nothing blocked.
        let r = classify_asx(&asx_inputs(None, None, None, &Trendiness::default(), None, None), false, 100);
        assert_eq!((r.label, r.size_mult, r.momentum_ok, r.mean_rev_ok), (RegimeLabel::Unknown, 1.0, true, true));
    }

    #[test]
    fn the_asx_reading_is_kept_apart_from_the_us_one() {
        let now = 1_000_000;
        set_asx(Regime { label: RegimeLabel::Chop, momentum_ok: false, at: now, ..Default::default() });
        assert_eq!(current(Market::Asx, now + 60).label, RegimeLabel::Chop);
        assert_eq!(current(Market::Asx, now + MAX_AGE_S + 1), Regime::default(), "stale: Unknown");
        set_asx(Regime::default());
    }
}
