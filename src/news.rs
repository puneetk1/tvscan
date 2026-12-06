//! TradingView news headlines (news-headlines.tradingview.com).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const NEWS_URL: &str = "https://news-headlines.tradingview.com/v2/headlines";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NewsItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub published: i64,
    #[serde(default)]
    pub urgency: i64,
    #[serde(default, rename = "relatedSymbols")]
    pub related: Vec<Related>,
    #[serde(default, rename = "storyPath")]
    pub story_path: String,
    /// Direct article link (RSS sources); TradingView items use story_path.
    #[serde(default)]
    pub link: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Related {
    pub symbol: String,
}

#[derive(Deserialize)]
struct Resp {
    #[serde(default)]
    items: Vec<NewsItem>,
}

impl NewsItem {
    pub fn url(&self) -> String {
        if !self.link.is_empty() {
            return self.link.clone();
        }
        format!("https://www.tradingview.com{}", self.story_path)
    }
    pub fn symbols(&self) -> Vec<String> {
        self.related.iter().map(|r| r.symbol.clone()).collect()
    }
    pub fn age_min(&self) -> i64 {
        (chrono::Utc::now().timestamp() - self.published) / 60
    }
}

/// Market-wide US stock headlines.
pub async fn market(http: &reqwest::Client) -> Result<Vec<NewsItem>> {
    fetch(http, &[("category", "stock"), ("market_country", "US")]).await
}

/// Headlines for many symbols at once (concurrent), merged, de-duplicated, newest first.
pub async fn for_symbols(http: &reqwest::Client, tickers: &[String]) -> Vec<NewsItem> {
    let mut set = tokio::task::JoinSet::new();
    for t in tickers {
        let (h, t) = (http.clone(), t.clone());
        set.spawn(async move { symbol(&h, &t).await.unwrap_or_default() });
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    while let Some(Ok(items)) = set.join_next().await {
        for n in items {
            if seen.insert(n.id.clone()) {
                out.push(n);
            }
        }
    }
    out.sort_by(|a, b| b.published.cmp(&a.published));
    out
}

/// Headlines for one symbol ("NASDAQ:AAPL" preferred; bare tickers work for most).
pub async fn symbol(http: &reqwest::Client, ticker: &str) -> Result<Vec<NewsItem>> {
    // "BHP.AX" → "ASX:BHP": never let an ASX stock fall back to a US namesake's news.
    let t = crate::market::tv_ticker(ticker);
    fetch(http, &[("symbol", t.as_str())]).await
}

async fn fetch(http: &reqwest::Client, q: &[(&str, &str)]) -> Result<Vec<NewsItem>> {
    let mut params = vec![("client", "web"), ("lang", "en"), ("streaming", "false")];
    params.extend_from_slice(q);
    let r: Resp = http
        .get(NEWS_URL)
        .query(&params)
        .header("Origin", "https://www.tradingview.com")
        .send()
        .await
        .context("news request failed")?
        .json()
        .await
        .context("bad news response")?;
    let mut items = r.items;
    for n in &mut items {
        n.title = unescape(&n.title);
    }
    items.sort_by(|a, b| b.published.cmp(&a.published));
    Ok(items)
}

/// Decode the few HTML entities TradingView leaves in titles.
pub fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}
