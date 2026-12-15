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
    let (sym, tf, bars) = (yahoo_symbol(symbol), if prepost { format!("{interval}_ext") } else { interval.to_string() }, out.clone());
    // Archive off the async thread; a slow disk never delays a scan.
    let _ = tokio::task::spawn_blocking(move || crate::store::save_bars(&sym, &tf, &bars));
    Ok(out)
}
