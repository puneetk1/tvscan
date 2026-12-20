//! The Stocks-in-Play Scout (Zarattini, Barbon and Aziz): after the first five minutes of the
//! US session, rank the universe by opening relative volume × ATR% and keep the top N.
//!
//! * Opening relative volume = the first 5-minute bar's volume today ÷ the average first
//!   5-minute volume of the prior 14 sessions.
//! * ATR% = the 14-session daily ATR ÷ the price.
//! * Liquidity floors: price ≥ $5, 14-session average volume ≥ 1M shares, ATR ≥ $0.50.
//!
//! [`rank`] and [`input_from_bars`] are pure. [`scan`] runs them on the scanner's universe;
//! the [`ScoutAgent`] does that every 5 minutes from 9:35 to 10:00 New York, publishes each pick
//! as `ScanHit { profile: "in_play" }` and keeps the list for the Day Trader ([`latest_for`]).

use crate::bars::{self, Bar};
use crate::bus::{Agent, Bus, Event};
use crate::market::Market;
use crate::scanner::Scanner;
use anyhow::Result;
use chrono::{NaiveDate, Timelike};
use futures::future::BoxFuture;
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::RwLock;
use std::time::Duration;

/// Sessions in the averages.
pub const LOOKBACK: usize = 14;

#[derive(Debug, Clone, PartialEq)]
pub struct ScoutCfg {
    pub min_price: f64,
    pub min_avg_volume: f64,
    pub min_atr: f64,
    pub top_n: usize,
    /// Most symbols whose 5-minute bars are fetched per scan (the most active first).
    pub max_fetch: usize,
}

impl Default for ScoutCfg {
    fn default() -> Self {
        Self { min_price: 5.0, min_avg_volume: 1_000_000.0, min_atr: 0.5, top_n: 20, max_fetch: 150 }
    }
}

/// What the ranking needs about one stock.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoutInput {
    pub symbol: String,
    pub price: f64,
    /// Average daily (regular-session) volume over the prior sessions.
    pub avg_volume: f64,
    /// Daily ATR over the prior sessions, in price.
    pub atr: f64,
    /// Today's first 5-minute bar volume.
    pub first5: f64,
    /// Average first 5-minute volume over the prior sessions.
    pub first5_avg: f64,
}

/// A stock in play.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InPlay {
    pub symbol: String,
    pub price: f64,
    /// Opening relative volume.
    pub rvol: f64,
    /// ATR as % of the price.
    pub atr_pct: f64,
    /// rvol × ATR%.
    pub score: f64,
}

/// Rank by opening relative volume × ATR%, after the liquidity floors; best first, top N.
pub fn rank(inputs: &[ScoutInput], cfg: &ScoutCfg) -> Vec<InPlay> {
    let mut out: Vec<InPlay> = inputs
        .iter()
        .filter(|x| x.price >= cfg.min_price && x.avg_volume >= cfg.min_avg_volume && x.atr >= cfg.min_atr && x.first5_avg > 0.0 && x.first5 >= 0.0)
        .map(|x| {
            let rvol = x.first5 / x.first5_avg;
            let atr_pct = x.atr / x.price * 100.0;
            InPlay { symbol: x.symbol.clone(), price: x.price, rvol, atr_pct, score: rvol * atr_pct }
        })
        .filter(|x| x.score.is_finite())
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.symbol.cmp(&b.symbol)));
    out.truncate(cfg.top_n);
    out
}

/// The scout's inputs from 5-minute bars (oldest first): today = the last bar's session, which
/// must have its opening bar; the averages use up to [`LOOKBACK`] complete earlier sessions.
pub fn input_from_bars(symbol: &str, bars: &[Bar], mk: Market) -> Option<ScoutInput> {
    // Regular-session bars grouped by local date.
    let mut days: Vec<(NaiveDate, Vec<Bar>)> = vec![];
    // Bad data (non-finite prices or volume, high below low) is left out.
    for b in bars.iter().filter(|b| b.h.is_finite() && b.l.is_finite() && b.c.is_finite() && b.v.is_finite() && b.v >= 0.0 && b.h >= b.l) {
        let d = mk.at(b.t);
        let (day, m) = (d.date_naive(), d.hour() * 60 + d.minute());
        if m < mk.open_min() || m >= mk.close_on(day) {
            continue;
        }
        match days.last_mut() {
            Some((x, v)) if *x == day => v.push(*b),
            _ => days.push((day, vec![*b])),
        }
    }
    let (_, today) = days.last()?;
    let opens_at = |v: &[Bar]| v.first().map(|b| mk.at(b.t)).map(|d| d.hour() * 60 + d.minute()) == Some(mk.open_min());
    if !opens_at(today) {
        return None;
    }
    let prior: Vec<&Vec<Bar>> = days[..days.len() - 1].iter().map(|(_, v)| v).filter(|v| opens_at(v)).collect();
    let prior = &prior[prior.len().saturating_sub(LOOKBACK)..];
    if prior.len() < 5 {
        return None;
    }
    let n = prior.len() as f64;
    let first5_avg = prior.iter().map(|v| v[0].v).sum::<f64>() / n;
    let avg_volume = prior.iter().map(|v| v.iter().map(|b| b.v).sum::<f64>()).sum::<f64>() / n;
    // Daily true range of each prior session (against the session before it).
    let mut tr = vec![];
    let all: Vec<&Vec<Bar>> = days.iter().map(|(_, v)| v).collect();
    for (k, v) in all.iter().enumerate().take(all.len() - 1) {
        if !prior.iter().any(|p| std::ptr::eq(*p, *v)) {
            continue;
        }
        let h = v.iter().map(|b| b.h).fold(f64::MIN, f64::max);
        let l = v.iter().map(|b| b.l).fold(f64::MAX, f64::min);
        let pc = if k > 0 { all[k - 1].last().map(|b| b.c) } else { None };
        tr.push(match pc {
            Some(pc) => (h - l).max((h - pc).abs()).max((l - pc).abs()),
            None => h - l,
        });
    }
    let atr = tr.iter().sum::<f64>() / tr.len().max(1) as f64;
    Some(ScoutInput { symbol: symbol.to_string(), price: today.last()?.c, avg_volume, atr, first5: today[0].v, first5_avg })
}

/// Scan the universe: the scanner's most active liquid names, their 5-minute bars, then
/// [`rank`]. Symbols without usable bars are skipped.
pub async fn scan(sc: &Scanner, universe: &[String], cfg: &ScoutCfg) -> Result<Vec<InPlay>> {
    let p = crate::config::Profile {
        universe: universe.to_vec(),
        min_price: Some(cfg.min_price),
        min_avg_volume: Some(cfg.min_avg_volume),
        limit: Some(cfg.max_fetch.max(cfg.top_n)),
        sort_by: Some("volume".into()),
        sort_desc: Some(true),
        ..Default::default()
    };
    let (_, rows) = sc.scan(&p).await?;
    let syms: Vec<String> = rows.into_iter().filter(|r| r.atr.map(|a| a >= cfg.min_atr).unwrap_or(true)).map(|r| crate::scanner::bare(&r.symbol)).take(cfg.max_fetch).collect();
    let http = sc.http();
    let inputs: Vec<ScoutInput> = stream::iter(syms)
        .map(|s| async move {
            let b = bars::fetch_range(http, &s, "5m", "1mo").await.ok()?;
            input_from_bars(&s, &b, Market::Us)
        })
        .buffer_unordered(8)
        .filter_map(|x| async move { x })
        .collect()
        .await;
    Ok(rank(&inputs, cfg))
}

// ───────────────────────────── the latest list ─────────────────────────────

static LATEST: RwLock<Option<(String, Vec<InPlay>)>> = RwLock::new(None);

/// Keep today's list (New York date).
pub fn set_latest(day: &str, list: Vec<InPlay>) {
    *LATEST.write().unwrap_or_else(|e| e.into_inner()) = Some((day.to_string(), list));
}

/// The in-play list for New York date `day`, empty when the scout has not run that day.
pub fn latest_for(day: &str) -> Vec<InPlay> {
    match &*LATEST.read().unwrap_or_else(|e| e.into_inner()) {
        Some((d, v)) if d == day => v.clone(),
        _ => vec![],
    }
}

/// Is `t` inside the scout's window (9:35 to 10:00 New York on a trading day)?
pub fn window(t: i64) -> bool {
    let mk = Market::Us;
    let d = mk.at(t);
    let m = d.hour() * 60 + d.minute();
    mk.trading_day(d.date_naive()) && m >= mk.open_min() + 5 && m < 10 * 60
}

/// Runs [`scan`] every 5 minutes inside [`window`].
pub struct ScoutAgent {
    pub sc: Scanner,
    pub universe: Vec<String>,
    pub cfg: ScoutCfg,
}

impl ScoutAgent {
    pub fn new(sc: Scanner) -> Self {
        Self { sc, universe: Market::Us.default_universe(), cfg: ScoutCfg::default() }
    }
}

impl Agent for ScoutAgent {
    fn name(&self) -> &'static str {
        "scout"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last = 0i64;
            loop {
                tick.tick().await;
                let now = chrono::Utc::now().timestamp();
                if !window(now) || now - last < 300 {
                    continue;
                }
                last = now;
                let list = match scan(&self.sc, &self.universe, &self.cfg).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing_note(&format!("scout: {e:#}"));
                        continue;
                    }
                };
                for x in &list {
                    bus.emit("scout", Some(&x.symbol), Event::ScanHit { profile: "in_play".into(), score: (x.score * 100.0).round() / 100.0 });
                }
                set_latest(&Market::Us.at(now).format("%Y-%m-%d").to_string(), list);
            }
        })
    }
}

/// Errors from the agent go to the history (the supervisor restarts only on a crash).
fn tracing_note(msg: &str) {
    crate::store::record("scout_error", "us", "", &serde_json::json!({ "error": msg }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn inp(sym: &str, price: f64, avg_vol: f64, atr: f64, first5: f64, first5_avg: f64) -> ScoutInput {
        ScoutInput { symbol: sym.into(), price, avg_volume: avg_vol, atr, first5, first5_avg }
    }

    #[test]
    fn ranks_by_rvol_times_atr_pct_with_floors() {
        let v = vec![
            inp("AAA", 50.0, 2e6, 2.0, 300_000.0, 100_000.0), // rvol 3 × 4% = 12
            inp("BBB", 20.0, 5e6, 1.0, 100_000.0, 100_000.0), // 1 × 5% = 5
            inp("CCC", 100.0, 3e6, 8.0, 500_000.0, 100_000.0), // 5 × 8% = 40
            inp("PENNY", 4.0, 9e6, 0.6, 900_000.0, 100_000.0),
            inp("THIN", 30.0, 500_000.0, 2.0, 900_000.0, 10_000.0),
            inp("CALM", 30.0, 2e6, 0.3, 900_000.0, 10_000.0),
        ];
        let r = rank(&v, &ScoutCfg::default());
        assert_eq!(r.iter().map(|x| x.symbol.as_str()).collect::<Vec<_>>(), vec!["CCC", "AAA", "BBB"]);
        assert!((r[0].score - 40.0).abs() < 1e-9 && (r[1].rvol - 3.0).abs() < 1e-9);
        let top1 = rank(&v, &ScoutCfg { top_n: 1, ..Default::default() });
        assert_eq!(top1.len(), 1);
    }

    #[test]
    fn bad_bars_give_no_input() {
        let t0 = Market::Us.tz().with_ymd_and_hms(2026, 12, 16, 9, 30, 0).single().unwrap().timestamp();
        let bars: Vec<Bar> = (0..10).map(|k| Bar { t: t0 + k * 300, o: 1.0, h: 0.5, l: 1.0, c: f64::NAN, v: f64::NAN }).collect();
        assert!(input_from_bars("X", &bars, Market::Us).is_none());
        assert!(input_from_bars("X", &[], Market::Us).is_none());
        assert!(rank(&[inp("NAN", f64::NAN, 2e6, 1.0, 1.0, 1.0)], &ScoutCfg::default()).is_empty());
    }

    #[test]
    fn inputs_from_five_minute_bars() {
        let mk = Market::Us;
        let mut bars = vec![];
        // 16 trading days from Mon 30 Nov 2026 (no holidays or early closes).
        let mut day = chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let mut n = 0;
        while n < 16 {
            if mk.trading_day(day) {
                let open = mk.tz().from_local_datetime(&day.and_hms_opt(9, 30, 0).unwrap()).single().unwrap().timestamp();
                let last_day = n == 15;
                let slots = if last_day { 3 } else { 78 };
                for k in 0..slots {
                    let first = if k == 0 { if last_day { 40_000.0 } else { 10_000.0 } } else { 1_000.0 };
                    // Each session ranges 2.00 (99-101).
                    let (h, l) = if k == 5 { (101.0, 99.0) } else { (100.2, 99.8) };
                    bars.push(Bar { t: open + k * 300, o: 100.0, h, l, c: 100.0, v: first });
                }
                n += 1;
            }
            day = day.succ_opt().unwrap();
        }
        let x = input_from_bars("XYZ", &bars, mk).unwrap();
        assert!((x.first5 - 40_000.0).abs() < 1e-9);
        assert!((x.first5_avg - 10_000.0).abs() < 1e-9);
        assert!((x.avg_volume - (10_000.0 + 77.0 * 1_000.0)).abs() < 1e-6);
        assert!((x.atr - 2.0).abs() < 1e-9, "{x:?}");
        // A day that started late (no opening bar) gives nothing.
        let late: Vec<Bar> = bars.iter().copied().filter(|b| b.t != bars[bars.len() - 3].t).collect();
        assert!(input_from_bars("XYZ", &late, mk).is_none());
        set_latest("2026-12-14", rank(&[x], &ScoutCfg::default()));
        assert_eq!(latest_for("2026-12-14").len(), 0, "avg volume 87K is under the 1M floor");
        assert!(latest_for("2026-12-15").is_empty());
    }
}
