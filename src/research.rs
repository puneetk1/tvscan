//! Everything known about one stock, gathered concurrently: quote snapshot, price bars,
//! breakout signal, headlines from all sources, analyst consensus and investor mood.

use crate::bars::{self, Bar, Timeframe};
use crate::feeds::{self, Source};
use crate::news::NewsItem;
use crate::scanner::{bare, Row, Scanner};
use crate::sentiment::{self, Analyst, Mood};
use crate::signals::{self, Params, Series, Signal};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(serde::Serialize)]
pub struct Research {
    pub ticker: String,
    pub row: Option<Row>,
    pub bars: Vec<Bar>,
    pub signal: Signal,
    pub series: Series,
    pub news: Vec<NewsItem>,
    pub news_errors: Vec<String>,
    pub analyst: Option<Analyst>,
    pub mood: Mood,
    /// Company or fund name.
    pub company: String,
}

pub async fn run(sc: &Scanner, sources: &[Source], symbol: &str, tf: Timeframe) -> Result<Research> {
    // Resolve tickers and company names ("ant", "Anthropic", "ASX:BHP") to one listing first.
    let hit = sc.resolve(symbol).await?;
    let quote = sc.quotes(&[hit.ticker.clone()]).await.ok().and_then(|v| v.into_iter().next());
    let ticker = quote.as_ref().map(|r| r.ticker.clone()).unwrap_or_else(|| hit.ticker.clone());
    let company = if hit.name.is_empty() { quote.as_ref().map(|r| r.name.clone()).unwrap_or_default() } else { hit.name.clone() };
    let known: HashSet<String> = [bare(&ticker)].into_iter().collect();
    // ASX stocks are labelled "BHP.AX" so nothing downstream (tickets, plans) mistakes them
    // for a US listing with the same code.
    let label = crate::market::qsym(&ticker);
    let tick = [ticker.clone()];
    let (bars_r, (news, news_errors), analysts) = tokio::join!(
        bars::fetch(sc.http(), &ticker, tf),
        feeds::gather(sc.http(), sources, Some(&ticker), &known),
        sentiment::analysts(sc.http(), &tick),
    );
    let bars = bars_r.with_context(|| format!("no price history for {ticker}"))?;
    let (signal, series) = signals::analyze(&label, tf, &bars, quote.as_ref().and_then(|r| r.earnings_ts), &Params::default());
    let analyst = analysts.ok().and_then(|v| v.into_iter().next()).map(|(_, a)| a);
    let recent: Vec<&NewsItem> = news.iter().filter(|n| n.age_min() <= 72 * 60).collect();
    let mood = sentiment::mood(&recent, analyst.as_ref(), Some(signal.ind.change_pct));
    Ok(Research { ticker, row: quote, bars, signal, series, news, news_errors, analyst, mood, company })
}

impl Research {
    /// Compact JSON context handed to Claude. `as_of` and the headline ages are for the
    /// prompt only: the AI cache keys on [`crate::llm_gateway::feature_hash`], which leaves
    /// them out, so the same features hit the cache whatever the clock says.
    pub fn context(&self) -> Value {
        let heads: Vec<Value> = self
            .news
            .iter()
            .take(12)
            .map(|n| json!({ "minutes_ago": n.age_min(), "source": n.source, "title": n.title,
                             "catalyst": sentiment::classify(&n.title).label(), "url": n.url() }))
            .collect();
        let last: Vec<Value> = self
            .bars
            .iter()
            .rev()
            .take(10)
            .rev()
            .map(|b| json!({ "t": chrono::DateTime::from_timestamp(b.t, 0).map(|d| d.format("%Y-%m-%d %H:%M").to_string()),
                             "o": b.o, "h": b.h, "l": b.l, "c": b.c, "v": b.v }))
            .collect();
        json!({
            "ticker": self.ticker,
            "as_of": chrono::Local::now().to_rfc3339(),
            "quote": self.row,
            "signal": self.signal,
            "recent_bars": last,
            "headlines": heads,
            "analyst_consensus": self.analyst.as_ref().map(|a| json!({
                "rating": a.label(), "buy": a.buy, "hold": a.hold, "sell": a.sell,
                "target_avg": a.target_avg, "target_high": a.target_high, "target_low": a.target_low,
                "upside_pct": a.upside_pct() })),
            "investor_mood": self.mood,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_cache_key_ignores_the_time_of_asking() {
        let a = serde_json::json!({ "ticker": "AAPL", "as_of": "2026-12-20T09:00:00+11:00", "headlines": [{ "title": "t", "minutes_ago": 3 }] });
        let b = serde_json::json!({ "ticker": "AAPL", "as_of": "2026-12-20T09:20:00+11:00", "headlines": [{ "title": "t", "minutes_ago": 23 }] });
        assert_eq!(crate::llm_gateway::feature_hash(&a), crate::llm_gateway::feature_hash(&b));
    }
}
