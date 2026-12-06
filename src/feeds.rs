//! User-configurable news sources: TradingView headlines plus any RSS / Atom feed.

use crate::news::{self, NewsItem, Related};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Source {
    pub name: String,
    /// "tradingview" or "rss"
    #[serde(default = "rss")]
    pub kind: String,
    /// Feed URL. May contain {symbol} for per-symbol feeds (used when analysing one stock).
    #[serde(default)]
    pub url: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn rss() -> String {
    "rss".into()
}
fn yes() -> bool {
    true
}

pub fn default_sources() -> Vec<Source> {
    let s = |name: &str, kind: &str, url: &str| Source { name: name.into(), kind: kind.into(), url: url.into(), enabled: true };
    vec![
        s("TradingView", "tradingview", ""),
        s("Yahoo Finance (per stock)", "rss", "https://feeds.finance.yahoo.com/rss/2.0/headline?s={symbol}&region=US&lang=en-US"),
        s("CNBC Top News", "rss", "https://www.cnbc.com/id/100003114/device/rss/rss.html"),
        s("MarketWatch Top Stories", "rss", "https://feeds.content.dowjones.io/public/rss/mw_topstories"),
        s("Nasdaq Stocks", "rss", "https://www.nasdaq.com/feed/rssoutbound?category=Stocks"),
    ]
}

/// Find tickers mentioned like "(NASDAQ: AAPL)", "$AAPL", "NYSE:IBM" or "(AAPL)" that are in `known`.
pub fn tickers_in(text: &str, known: &HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let cleaned: String = text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { ' ' }).collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if w.len() > 5 || !w.chars().all(|c| c.is_ascii_uppercase() || c == '.') || !known.contains(*w) {
            continue;
        }
        let prev = if i > 0 { words[i - 1] } else { "" };
        let raw_has_marker = text.contains(&format!("${w}"))
            || text.contains(&format!("({w})"))
            || text.contains(&format!(": {w})"))
            || text.contains(&format!(":{w}"))
            || matches!(prev, "NASDAQ" | "NYSE" | "AMEX" | "Nasdaq");
        // Short tickers that are common words (e.g. "A", "IT", "ON") need an explicit marker.
        if (raw_has_marker || w.len() >= 3) && !out.iter().any(|o| o == w) {
            out.push(w.to_string());
        }
    }
    out
}

/// Fetch an RSS/Atom feed and convert it to headlines.
pub async fn fetch_feed(http: &reqwest::Client, src: &Source, symbol: Option<&str>, known: &HashSet<String>) -> Result<Vec<NewsItem>> {
    let url = match symbol {
        // Yahoo-style code: "BHP.AX" for ASX stocks, so a US namesake's feed is never used.
        Some(s) if crate::market::Market::of(s) == crate::market::Market::Asx => src.url.replace("{symbol}", &crate::market::qsym(s)),
        Some(s) => src.url.replace("{symbol}", &crate::scanner::bare(s)),
        None if src.url.contains("{symbol}") => return Ok(vec![]),
        None => src.url.clone(),
    };
    let bytes = http.get(&url).send().await.with_context(|| format!("{}: request failed", src.name))?.bytes().await?;
    let feed = feed_rs::parser::parse(&bytes[..]).with_context(|| format!("{}: not a valid RSS/Atom feed", src.name))?;
    let mut out = vec![];
    for e in feed.entries.into_iter().take(60) {
        let title = e.title.map(|t| news::unescape(&t.content)).unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let summary = e.summary.map(|s| s.content).unwrap_or_default();
        let link = e.links.first().map(|l| l.href.clone()).unwrap_or_default();
        let published = e.published.or(e.updated).map(|d| d.timestamp()).unwrap_or(0);
        let mut syms = tickers_in(&format!("{title} {summary}"), known);
        if let (Some(s), true) = (symbol, src.url.contains("{symbol}")) {
            let b = crate::scanner::bare(s);
            if !syms.contains(&b) {
                syms.insert(0, b);
            }
        }
        out.push(NewsItem {
            id: format!("{}:{}", src.name, if e.id.is_empty() { link.clone() } else { e.id }),
            title,
            source: src.name.clone(),
            published,
            urgency: 2,
            related: syms.into_iter().map(|s| Related { symbol: s }).collect(),
            story_path: String::new(),
            link,
        });
    }
    Ok(out)
}

/// Pull headlines from every enabled source, merged and newest first. Errors are returned per source.
pub async fn gather(
    http: &reqwest::Client,
    sources: &[Source],
    symbol: Option<&str>,
    known: &HashSet<String>,
) -> (Vec<NewsItem>, Vec<String>) {
    let mut set = tokio::task::JoinSet::new();
    for src in sources.iter().filter(|s| s.enabled).cloned() {
        let (h, sym, known) = (http.clone(), symbol.map(|s| s.to_string()), known.clone());
        set.spawn(async move {
            let r = if src.kind == "tradingview" {
                match &sym {
                    Some(s) => news::symbol(&h, s).await,
                    None => news::market(&h).await,
                }
            } else {
                let r = fetch_feed(&h, &src, sym.as_deref(), &known).await;
                // A market-wide feed asked about one stock: keep only headlines that name it.
                match (&sym, src.url.contains("{symbol}")) {
                    (Some(s), false) => {
                        let want = crate::scanner::bare(s);
                        r.map(|v| v.into_iter().filter(|n| n.symbols().iter().any(|x| crate::scanner::bare(x) == want)).collect())
                    }
                    _ => r,
                }
            };
            (src.name.clone(), r)
        });
    }
    let (mut items, mut errors) = (vec![], vec![]);
    let mut seen = HashSet::new();
    while let Some(Ok((name, r))) = set.join_next().await {
        match r {
            Ok(v) => {
                for n in v {
                    if seen.insert(n.title.to_lowercase()) {
                        items.push(n);
                    }
                }
            }
            Err(e) => errors.push(format!("{name}: {e:#}")),
        }
    }
    items.sort_by(|a, b| b.published.cmp(&a.published));
    (items, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_tickers() {
        let known: HashSet<String> = ["AAPL", "IBM", "A", "ON"].iter().map(|s| s.to_string()).collect();
        assert_eq!(tickers_in("Apple (NASDAQ: AAPL) beats; IBM rises", &known), vec!["AAPL", "IBM"]);
        assert!(tickers_in("Turn ON the lights. A big day", &known).is_empty());
        assert_eq!(tickers_in("Agilent (A) jumps", &known), vec!["A"]);
    }
}
