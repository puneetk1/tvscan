//! OHLCV price bars from Yahoo Finance's public chart endpoint.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Bar {
    pub t: i64, // unix seconds
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
}

/// Chart timeframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Timeframe {
    #[default]
    Daily,
    Hour1,
    Min15,
    Min5,
}

impl Timeframe {
    pub const ALL: [Timeframe; 4] = [Timeframe::Daily, Timeframe::Hour1, Timeframe::Min15, Timeframe::Min5];
    pub fn label(&self) -> &'static str {
        match self {
            Timeframe::Daily => "1D",
            Timeframe::Hour1 => "1H",
            Timeframe::Min15 => "15m",
            Timeframe::Min5 => "5m",
        }
    }
    fn query(&self) -> (&'static str, &'static str) {
        match self {
            Timeframe::Daily => ("1d", "2y"),
            Timeframe::Hour1 => ("60m", "6mo"),
            Timeframe::Min15 => ("15m", "1mo"),
            Timeframe::Min5 => ("5m", "5d"),
        }
    }
    /// TradingView interval code (for chart links / Pine).
    pub fn tv(&self) -> &'static str {
        match self {
            Timeframe::Daily => "D",
            Timeframe::Hour1 => "60",
            Timeframe::Min15 => "15",
            Timeframe::Min5 => "5",
        }
    }
}

/// "NASDAQ:BRK.B" -> "BRK-B", "ASX:BHP" / "BHP.AX" -> "BHP.AX" (Yahoo format)
pub fn yahoo_symbol(s: &str) -> String {
    // Futures: "NQ", "NQ1!", "CME_MINI:NQ1!" → "NQ=F".
    if let Some(f) = crate::futures::spec(s) {
        return f.key();
    }
    if crate::market::Market::of(s) == crate::market::Market::Asx {
        return crate::market::qsym(s);
    }
    let s = crate::market::canon(s);
    let b = s.rsplit(':').next().unwrap_or(&s).trim().to_string();
    b.replace('.', "-")
}

/// Latest price from Yahoo's chart metadata (futures trade nearly around the clock, so this is
/// live in the pre-market and after hours too).
pub async fn last_price(http: &reqwest::Client, symbol: &str) -> Result<f64> {
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}", yahoo_symbol(symbol));
    let v: Value = http
        .get(&url)
        .query(&[("interval", "1m"), ("range", "1d")])
        .send()
        .await
        .context("quote request failed")?
        .json()
        .await
        .context("bad quote response")?;
    if let Some(e) = v["chart"]["error"].as_object() {
        bail!("quote: {}", e.get("description").and_then(|d| d.as_str()).unwrap_or("error"));
    }
    v["chart"]["result"][0]["meta"]["regularMarketPrice"].as_f64().filter(|p| *p > 0.0).context("no price in quote")
}

pub async fn fetch(http: &reqwest::Client, symbol: &str, tf: Timeframe) -> Result<Vec<Bar>> {
    let (interval, range) = tf.query();
    fetch_range(http, symbol, interval, range).await
}

/// Bars for any Yahoo interval/range, e.g. ("1d", "5y") for model training.
pub async fn fetch_range(http: &reqwest::Client, symbol: &str, interval: &str, range: &str) -> Result<Vec<Bar>> {
    fetch_range_opt(http, symbol, interval, range, false).await
}

/// Like `fetch_range`, with pre-market and after-hours bars included (US 4:00-9:30 and
/// 16:00-20:00 New York). Yahoo reports no volume for those bars.
pub async fn fetch_range_ext(http: &reqwest::Client, symbol: &str, interval: &str, range: &str) -> Result<Vec<Bar>> {
    fetch_range_opt(http, symbol, interval, range, true).await
}

/// How far back backtests read the bar archive (days).
pub const ARCHIVE_DAYS: i64 = 365;

/// The bar length in seconds of an intraday interval ("5m", "60m", "1h", "5m_ext"); None for
/// daily and longer bars, whose timestamps are not on a fixed grid.
pub fn interval_secs(tf: &str) -> Option<i64> {
    let tf = tf.trim_end_matches("_ext");
    let (n, unit) = tf.split_at(tf.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = n.parse().ok().filter(|n| *n > 0)?;
    match unit {
        "m" => Some(n * 60),
        "h" => Some(n * 3600),
        _ => None,
    }
}

/// Is the bar on its interval's grid? Yahoo's last intraday point is the live trade (stamped
/// with the trade's time, O=H=L=C, no volume), not a bar: it is off the grid. Daily bars pass.
pub fn on_grid(b: &Bar, interval: Option<i64>) -> bool {
    interval.map_or(true, |s| b.t % s == 0)
}

/// Archived bars merged with a fresh fetch: one bar per timestamp, sorted oldest first.
/// * Where both have a bar for the same time, the fresh one wins (a bar still forming when it
///   was archived gets its final values).
/// * Bars off the interval's grid (live ticks) and bars with non-finite prices are dropped.
/// * A session only the archive has is kept only when it is complete: its last bar ends at
///   `mk`'s close (an archive of a day fetched mid-session would be a partial day). Sessions the
///   fresh fetch has, today's live one included, come from the fetch.
pub fn merge_archive(archived: &[Bar], fresh: &[Bar], interval: Option<i64>, mk: crate::market::Market) -> Vec<Bar> {
    use chrono::Timelike;
    let ok = |b: &Bar| b.o.is_finite() && b.h.is_finite() && b.l.is_finite() && b.c.is_finite() && on_grid(b, interval);
    let day = |b: &Bar| mk.at(b.t).date_naive();
    let fresh_days: std::collections::HashSet<chrono::NaiveDate> = fresh.iter().filter(|b| ok(b)).map(day).collect();
    // The last bar's end per archive-only session, local minutes.
    let mut ends: std::collections::HashMap<chrono::NaiveDate, u32> = std::collections::HashMap::new();
    if let Some(sec) = interval {
        for b in archived.iter().filter(|b| ok(b)) {
            let d = mk.at(b.t + sec);
            let e = ends.entry(day(b)).or_insert(0);
            *e = (*e).max(d.hour() * 60 + d.minute());
        }
    }
    let complete = |b: &Bar| interval.is_none() || ends.get(&day(b)).is_some_and(|e| *e >= mk.close_on(day(b)));
    let mut m: std::collections::BTreeMap<i64, Bar> = std::collections::BTreeMap::new();
    for b in archived.iter().filter(|b| ok(b) && !fresh_days.contains(&day(b)) && complete(b)) {
        m.insert(b.t, *b);
    }
    for b in fresh.iter().filter(|b| ok(b)) {
        m.insert(b.t, *b);
    }
    m.into_values().collect()
}

/// Like [`fetch_range`], with up to `archive_days` of earlier bars from the history archive
/// (`store::save_bars` keeps every fetch) merged in ([`merge_archive`]), so a backtest is not
/// capped at what Yahoo still serves (60 days of 5-minute bars). The archive read is
/// best-effort: without it this is the plain fetch.
pub async fn fetch_with_archive(http: &reqwest::Client, symbol: &str, interval: &str, range: &str, archive_days: i64) -> Result<Vec<Bar>> {
    let fresh = fetch_range(http, symbol, interval, range).await?;
    if archive_days <= 0 {
        return Ok(fresh);
    }
    let (sym, tf) = (yahoo_symbol(symbol), interval.to_string());
    let to = chrono::Utc::now().timestamp();
    let from = to - archive_days * 86_400;
    let archived = tokio::task::spawn_blocking(move || crate::store::load_bars(&sym, &tf, from, to)).await.unwrap_or_default();
    Ok(merge_archive(&archived, &fresh, interval_secs(interval), crate::market::Market::of(symbol)))
}

async fn fetch_range_opt(http: &reqwest::Client, symbol: &str, interval: &str, range: &str, prepost: bool) -> Result<Vec<Bar>> {
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}", yahoo_symbol(symbol));
    let v: Value = http
        .get(&url)
        .query(&[("interval", interval), ("range", range), ("includePrePost", if prepost { "true" } else { "false" })])
        .send()
        .await
        .context("price history request failed")?
        .json()
        .await
        .context("bad price history response")?;
    if let Some(e) = v["chart"]["error"].as_object() {
        bail!("price history: {}", e.get("description").and_then(|d| d.as_str()).unwrap_or("error"));
    }
    let r = &v["chart"]["result"][0];
    let ts = r["timestamp"].as_array().context("no bars returned")?;
    let q = &r["indicators"]["quote"][0];
    let col = |k: &str| q[k].as_array().cloned().unwrap_or_default();
    let (o, h, l, c, vol) = (col("open"), col("high"), col("low"), col("close"), col("volume"));
    let mut out = Vec::with_capacity(ts.len());
    for i in 0..ts.len() {
        let g = |a: &Vec<Value>| a.get(i).and_then(|x| x.as_f64());
        if let (Some(t), Some(o), Some(h), Some(l), Some(c)) = (ts[i].as_i64(), g(&o), g(&h), g(&l), g(&c)) {
            out.push(Bar { t, o, h, l, c, v: g(&vol).unwrap_or(0.0) });
        }
    }
    if out.len() < 5 {
        bail!("not enough price history for {symbol} ({} bars)", out.len());
    }
    // The live trade Yahoo appends (off the bar grid) is not a bar: never archived.
    let grid = interval_secs(interval);
    let keep: Vec<Bar> = out.iter().filter(|b| on_grid(b, grid)).copied().collect();
    let (sym, tf, bars) = (yahoo_symbol(symbol), if prepost { format!("{interval}_ext") } else { interval.to_string() }, keep);
    // Archive off the async thread; a slow disk never delays a scan.
    let _ = tokio::task::spawn_blocking(move || crate::store::save_bars(&sym, &tf, &bars));
    Ok(out)
}

#[cfg(test)]
mod archive_tests {
    use super::*;
    use crate::market::Market;
    use chrono::TimeZone;

    fn ny(d: u32, h: u32, m: u32) -> i64 {
        chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp()
    }

    fn b(t: i64, c: f64) -> Bar {
        Bar { t, o: c, h: c, l: c, c, v: 1.0 }
    }

    /// A full regular session (9:30-15:55 bars) on December `d`.
    fn full(d: u32, c: f64) -> Vec<Bar> {
        (0..78).map(|k| b(ny(d, 9, 30) + k * 300, c)).collect()
    }

    #[test]
    fn intervals_and_the_grid() {
        assert_eq!(interval_secs("5m"), Some(300));
        assert_eq!(interval_secs("5m_ext"), Some(300));
        assert_eq!(interval_secs("60m"), Some(3600));
        assert_eq!(interval_secs("1h"), Some(3600));
        assert_eq!(interval_secs("1d"), None);
        assert_eq!(interval_secs("1mo"), None);
        assert!(on_grid(&b(ny(8, 10, 5), 1.0), Some(300)));
        assert!(!on_grid(&b(ny(8, 10, 5) + 37, 1.0), Some(300)), "a live tick");
        assert!(on_grid(&b(123, 1.0), None));
    }

    #[test]
    fn merge_dedups_by_time_and_prefers_the_fresh_fetch() {
        let mut archived = full(8, 1.0);
        archived[77].c = 2.0;
        let mut fresh = full(8, 1.0);
        fresh[77].c = 3.5;
        fresh.reverse();
        let m = merge_archive(&archived, &fresh, Some(300), Market::Us);
        assert_eq!(m.len(), 78);
        assert!(m.windows(2).all(|w| w[0].t < w[1].t));
        assert_eq!(m[77].c, 3.5, "the newest fetch wins");
        assert!(merge_archive(&[], &[], Some(300), Market::Us).is_empty());
        let bad = Bar { t: ny(9, 9, 30), o: f64::NAN, h: 1.0, l: 1.0, c: 1.0, v: 0.0 };
        assert_eq!(merge_archive(&[bad], &fresh, Some(300), Market::Us).len(), 78, "non-finite bars dropped");
    }

    #[test]
    fn merge_drops_live_ticks_and_partial_archive_days() {
        // Archive: a complete Dec 7, a partial Dec 8 (fetched at 11:00) with its live tick.
        let mut archived = full(7, 1.0);
        archived.extend((0..18).map(|k| b(ny(8, 9, 30) + k * 300, 1.0)));
        archived.push(b(ny(8, 11, 0) + 42, 1.0));
        // Fresh: today (Dec 9) so far, with its own live tick.
        let mut fresh: Vec<Bar> = (0..10).map(|k| b(ny(9, 9, 30) + k * 300, 2.0)).collect();
        fresh.push(b(ny(9, 10, 20) + 13, 2.0));
        let m = merge_archive(&archived, &fresh, Some(300), Market::Us);
        assert!(m.iter().all(|x| x.t % 300 == 0), "no off-grid bars");
        let days: std::collections::BTreeSet<u32> = m.iter().map(|x| chrono::Datelike::day(&Market::Us.at(x.t))).collect();
        assert_eq!(days.into_iter().collect::<Vec<_>>(), vec![7, 9], "the partial archive day is dropped; today's live session kept");
        assert_eq!(m.len(), 78 + 10);
        // Christmas Eve closes at 13:00: a session to 12:55 is complete.
        let eve: Vec<Bar> = (0..42).map(|k| b(ny(24, 9, 30) + k * 300, 1.0)).collect();
        assert_eq!(merge_archive(&eve, &[], Some(300), Market::Us).len(), 42);
    }
}
