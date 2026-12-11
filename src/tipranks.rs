//! TipRanks data through TipRanks' official API (https://mcp.tipranks.com).
//!
//! You create your own API key in your TipRanks account (https://mcp.tipranks.com/dev/keys;
//! Premium and Ultimate subscribers get a larger free allowance) and paste it into Settings,
//! where it is kept in the macOS Keychain. tvscan then asks TipRanks for:
//!
//! * analyst consensus (all analysts and the best-performing ones), average price target and
//!   upside, Smart Score, news / hedge-fund / insider signals and the next earnings date
//!   (`get_assets_data`, one call for many tickers);
//! * quarterly earnings, actual vs estimate, and the next quarter's consensus
//!   (`get_earnings_history`);
//! * stock ideas: top-rated by the best analysts, trending, perfect-10 Smart Scores.
//!
//! TipRanks' API terms allow showing the data in your own app with attribution ("Data by
//! TipRanks") and only transient caching, and they do not allow using it to train or evaluate
//! models. So tvscan keeps answers in memory for a few hours, never writes them to disk, and the
//! agent pool and its learning never see them. Every tool call counts against your monthly
//! allowance; `get_my_usage` is free and is used to show what is left.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MCP_URL: &str = "https://mcp.tipranks.com/mcp/";
pub const KEYS_URL: &str = "https://mcp.tipranks.com/dev/keys";
const KEYCHAIN_SERVICE: &str = "tvscan";
const KEYCHAIN_USER: &str = "tipranks-api-key";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TipranksCfg {
    /// Fetch TipRanks data automatically whenever you open a stock (2 calls per stock).
    pub auto_on_analyze: bool,
    /// Keep answers in memory this long (they are never written to disk).
    pub cache_hours: f64,
}

impl Default for TipranksCfg {
    fn default() -> Self {
        Self { auto_on_analyze: false, cache_hours: 6.0 }
    }
}

pub fn keychain_get() -> Option<String> {
    keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER).ok()?.get_password().ok().filter(|s| !s.is_empty())
}

pub fn keychain_set(key: &str) -> Result<()> {
    let e = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)?;
    if key.trim().is_empty() {
        let _ = e.delete_credential();
    } else {
        e.set_password(key.trim())?;
    }
    Ok(())
}

/// The key from TIPRANKS_API_KEY or the Keychain.
pub fn api_key() -> Option<String> {
    std::env::var("TIPRANKS_API_KEY").ok().filter(|s| !s.trim().is_empty()).or_else(keychain_get)
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    key: String,
}

/// Pull the JSON-RPC message out of a plain JSON or a server-sent-events body.
fn rpc_body(text: &str) -> Result<Value> {
    let t = text.trim_start();
    if t.starts_with('{') {
        return serde_json::from_str(t).context("bad TipRanks response");
    }
    let data: String = text.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).collect::<Vec<_>>().join("");
    serde_json::from_str(&data).context("bad TipRanks event-stream response")
}

impl Client {
    pub fn new(http: reqwest::Client) -> Option<Self> {
        api_key().map(|key| Self { http, key })
    }

    /// Call one TipRanks tool and return its JSON result.
    pub async fn call(&self, tool: &str, args: Value) -> Result<Value> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } });
        let resp = self
            .http
            .post(MCP_URL)
            .bearer_auth(&self.key)
            .header("Accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await
            .context("could not reach TipRanks")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        match status.as_u16() {
            401 | 403 => bail!("TipRanks did not accept the API key (check it in Settings)"),
            429 => bail!("TipRanks rate limit: wait a minute and try again"),
            s if s >= 400 => bail!("TipRanks error {s}: {}", text.chars().take(200).collect::<String>()),
            _ => {}
        }
        let v = rpc_body(&text)?;
        if let Some(e) = v.get("error") {
            bail!("TipRanks: {}", e["message"].as_str().unwrap_or("error"));
        }
        let r = &v["result"];
        let content_text: String = r["content"].as_array().map(|a| a.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default();
        if r["isError"].as_bool() == Some(true) {
            bail!("TipRanks: {}", content_text.chars().take(300).collect::<String>());
        }
        if let Some(sc) = r.get("structuredContent").filter(|x| !x.is_null()) {
            // Some servers wrap plain results as {"result": ...}.
            return Ok(sc.get("result").cloned().filter(|_| sc.as_object().map(|o| o.len() == 1).unwrap_or(false)).unwrap_or_else(|| sc.clone()));
        }
        Ok(serde_json::from_str(&content_text).unwrap_or(Value::String(content_text)))
    }

    pub async fn assets(&self, tickers: &[String]) -> Result<Vec<Asset>> {
        // TipRanks covers US listings: never ask it about an ASX code (it would answer for a US namesake).
        let list: Vec<String> = tickers.iter().filter(|t| crate::market::Market::of(t) == crate::market::Market::Us).map(|t| crate::scanner::bare(t)).collect();
        if list.is_empty() {
            anyhow::bail!("TipRanks covers US stocks only");
        }
        let v = self.call("get_assets_data", json!({ "tickers": list.join(",") })).await?;
        let arr = v["assetsData"].as_array().cloned().or_else(|| v.as_array().cloned()).unwrap_or_default();
        Ok(arr.iter().map(Asset::from_json).collect())
    }

    pub async fn earnings(&self, ticker: &str) -> Result<Earnings> {
        if crate::market::Market::of(ticker) != crate::market::Market::Us {
            anyhow::bail!("TipRanks covers US stocks only");
        }
        let v = self.call("get_earnings_history", json!({ "ticker": crate::scanner::bare(ticker), "quarters": 8 })).await?;
        Ok(Earnings::from_json(&v))
    }

    /// Stock ideas: "top_rated" (best analysts), "trending" (best-rated, last 7 days) or "smart_score" (perfect 10s).
    pub async fn ideas(&self, list: &str, sector: &str) -> Result<Vec<Idea>> {
        let v = match list {
            "trending" => self.call("get_trending_stocks", json!({ "num": 25, "filter": "analysts", "daysAgo": if sector.is_empty() { 7 } else { 30 }, "trendingType": "best-rated", "sector": sector })).await?,
            "smart_score" => self.call("get_top_smart_score_stocks", json!({ "num": 10, "sector": sector, "country": "US" })).await?,
            _ => self.call("get_top_rated_stocks", json!({ "num": 25, "sector": sector, "country": "US" })).await?,
        };
        Ok(first_array(&v).iter().map(Idea::from_json).filter(|i| !i.ticker.is_empty()).collect())
    }

    /// Calls used / allowed this month and the plan. Free: never counts against the quota.
    pub async fn usage(&self) -> Result<Usage> {
        let v = self.call("get_my_usage", json!({})).await?;
        let n = |keys: &[&str]| keys.iter().find_map(|k| num(&v, k)).map(|x| x as u64);
        Ok(Usage {
            used: n(&["calls_used", "callsUsed", "used"]),
            limit: n(&["monthly_limit", "monthlyLimit", "limit"]),
            remaining: n(&["remaining", "calls_remaining", "callsRemaining"]),
            plan: ["tier", "plan", "plan_tier"].iter().find_map(|k| v[*k].as_str()).unwrap_or("").to_string(),
            resets: ["resets_at", "reset_at", "resetsAt", "reset"].iter().find_map(|k| v[*k].as_str()).unwrap_or("").to_string(),
        })
    }
}

/// The first array found in a result (the lists come back under different keys).
fn first_array(v: &Value) -> Vec<Value> {
    if let Some(a) = v.as_array() {
        return a.clone();
    }
    if let Some(o) = v.as_object() {
        for x in o.values() {
            if let Some(a) = x.as_array() {
                if a.iter().any(|e| e.is_object()) {
                    return a.clone();
                }
            }
        }
    }
    vec![]
}

fn num(v: &Value, k: &str) -> Option<f64> {
    match &v[k] {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().trim_end_matches('%').replace(',', "").parse().ok(),
        _ => None,
    }
}

fn st(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn first_num(v: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| num(v, k))
}

fn first_str(v: &Value, keys: &[&str]) -> String {
    keys.iter().map(|k| st(v, k)).find(|s| !s.is_empty()).unwrap_or_default()
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Usage {
    pub used: Option<u64>,
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub plan: String,
    pub resets: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Asset {
    pub ticker: String,
    pub company: String,
    pub sector: String,
    pub url: String,
    pub price: Option<f64>,
    /// 1..10
    pub smart_score: Option<f64>,
    pub consensus: String,
    pub best_consensus: String,
    pub price_target: Option<f64>,
    /// Percent (12.5 = +12.5%).
    pub upside_pct: Option<f64>,
    /// 0..1
    pub news_sentiment: Option<f64>,
    pub hedge_funds: Option<f64>,
    pub insiders: Option<f64>,
    pub next_earnings: String,
    pub days_to_earnings: Option<f64>,
    pub pe: Option<f64>,
    pub ytd_pct: Option<f64>,
}

impl Asset {
    fn from_json(v: &Value) -> Self {
        Asset {
            ticker: st(v, "ticker"),
            company: st(v, "companyName"),
            sector: st(v, "sector"),
            url: st(v, "url"),
            price: num(v, "price"),
            smart_score: num(v, "smartScore"),
            consensus: st(v, "analystConsensus"),
            best_consensus: st(v, "bestAnalystConsensus"),
            price_target: num(v, "priceTarget"),
            upside_pct: num(v, "priceTargetUpside").map(|x| x * 100.0),
            news_sentiment: num(v, "newsSentiment"),
            hedge_funds: num(v, "hedgeFundsScore"),
            insiders: num(v, "insiderScore"),
            next_earnings: st(v, "nextEarningsDate").chars().take(10).collect(),
            days_to_earnings: num(v, "daysUntilEarnings"),
            pe: num(v, "peRatio"),
            ytd_pct: num(v, "ytdGainPct"),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Quarter {
    pub period: String,
    pub report_date: String,
    pub eps: Option<f64>,
    pub eps_est: Option<f64>,
    pub eps_surprise_pct: Option<f64>,
    pub revenue: Option<f64>,
    pub revenue_est: Option<f64>,
    pub revenue_surprise_pct: Option<f64>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Earnings {
    /// Oldest first.
    pub quarters: Vec<Quarter>,
    pub next_date: String,
    pub next_eps: Option<f64>,
    pub next_eps_low: Option<f64>,
    pub next_eps_high: Option<f64>,
    pub next_revenue: Option<f64>,
    /// Every field of next_quarter, for anything the named ones miss (e.g. the report time).
    pub next_raw: Vec<(String, String)>,
}

impl Earnings {
    fn from_json(v: &Value) -> Self {
        let rows = v["quarters"].as_array().cloned().unwrap_or_else(|| first_array(v));
        let quarters = rows
            .iter()
            .map(|q| Quarter {
                period: first_str(q, &["period", "fiscal_quarter", "quarter"]),
                report_date: first_str(q, &["report_date", "reportDate", "date"]).chars().take(10).collect(),
                eps: first_num(q, &["actual_eps", "actualEps"]),
                eps_est: first_num(q, &["estimate_eps", "estimateEps"]),
                eps_surprise_pct: first_num(q, &["eps_surprise_pct", "epsSurprisePct"]),
                revenue: first_num(q, &["actual_revenue", "actualRevenue"]),
                revenue_est: first_num(q, &["estimate_revenue", "estimateRevenue"]),
                revenue_surprise_pct: first_num(q, &["revenue_surprise_pct", "revenueSurprisePct"]),
            })
            .collect();
        let n = &v["next_quarter"];
        let next_raw = n
            .as_object()
            .map(|o| o.iter().filter(|(_, x)| !x.is_null() && !x.is_object() && !x.is_array()).map(|(k, x)| (k.replace('_', " "), x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))).collect())
            .unwrap_or_default();
        Earnings {
            quarters,
            next_date: first_str(n, &["report_date", "expected_report_date", "date", "reportDate"]).chars().take(16).collect(),
            next_eps: first_num(n, &["consensus_eps", "estimate_eps", "eps_estimate", "consensusEps"]),
            next_eps_low: first_num(n, &["low_eps", "eps_low", "low_estimate", "lowEstimate"]),
            next_eps_high: first_num(n, &["high_eps", "eps_high", "high_estimate", "highEstimate"]),
            next_revenue: first_num(n, &["consensus_revenue", "estimate_revenue", "revenue_estimate"]),
            next_raw,
        }
    }

    /// (beats, quarters with a result, average EPS surprise %).
    pub fn beat_record(&self) -> (usize, usize, Option<f64>) {
        let s: Vec<f64> = self.quarters.iter().filter_map(|q| q.eps_surprise_pct.or_else(|| match (q.eps, q.eps_est) {
            (Some(a), Some(e)) if e.abs() > 1e-9 => Some((a - e) / e.abs() * 100.0),
            _ => None,
        })).collect();
        let beats = s.iter().filter(|x| **x > 0.0).count();
        let avg = (!s.is_empty()).then(|| s.iter().sum::<f64>() / s.len() as f64);
        (beats, s.len(), avg)
    }
}

/// Average absolute price move over each past report (close before → close after), from daily bars.
pub fn typical_move(report_dates: &[String], bars: &[crate::bars::Bar]) -> Option<(f64, usize)> {
    let day = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono_tz::America::New_York).format("%Y-%m-%d").to_string()).unwrap_or_default();
    let days: Vec<String> = bars.iter().map(|b| day(b.t)).collect();
    let mut moves = vec![];
    for d in report_dates.iter().filter(|d| d.len() >= 10) {
        let d = &d[..10];
        let before = days.iter().rposition(|x| x.as_str() < d);
        let after = days.iter().position(|x| x.as_str() > d);
        if let (Some(b), Some(a)) = (before, after) {
            if a > b && a - b <= 3 && bars[b].c > 0.0 {
                moves.push((bars[a].c / bars[b].c - 1.0).abs() * 100.0);
            }
        }
    }
    (!moves.is_empty()).then(|| (moves.iter().sum::<f64>() / moves.len() as f64, moves.len()))
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Idea {
    pub ticker: String,
    pub company: String,
    pub sector: String,
    pub smart_score: Option<f64>,
    pub consensus: String,
    pub price: Option<f64>,
    pub price_target: Option<f64>,
    pub upside_pct: Option<f64>,
    pub buys: Option<f64>,
    pub holds: Option<f64>,
    pub sells: Option<f64>,
}

impl Idea {
    fn from_json(v: &Value) -> Self {
        let price = first_num(v, &["price", "lastPrice", "close"]);
        let pt = first_num(v, &["priceTarget", "price_target", "averagePriceTarget"]);
        let up = first_num(v, &["priceTargetUpside", "upside"]).map(|x| if x.abs() < 5.0 { x * 100.0 } else { x }).or_else(|| match (pt, price) {
            (Some(t), Some(p)) if p > 0.0 => Some((t / p - 1.0) * 100.0),
            _ => None,
        });
        Idea {
            ticker: first_str(v, &["ticker", "symbol"]),
            company: first_str(v, &["companyName", "company", "name"]),
            sector: first_str(v, &["sector"]),
            smart_score: first_num(v, &["smartScore", "SmartScore", "smart_score"]),
            consensus: first_str(v, &["analystConsensus", "consensus", "rating", "analystRating"]),
            price,
            price_target: pt,
            upside_pct: up,
            buys: first_num(v, &["buy", "buys", "numBuy", "buyCount"]),
            holds: first_num(v, &["hold", "holds", "numHold", "holdCount"]),
            sells: first_num(v, &["sell", "sells", "numSell", "sellCount"]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_sse_and_assets() {
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"assetsData\\\":[{\\\"ticker\\\":\\\"NVDA\\\",\\\"smartScore\\\":8,\\\"analystConsensus\\\":\\\"Strong Buy\\\",\\\"priceTarget\\\":250.5,\\\"priceTargetUpside\\\":0.12}]}\"}]}}\n\n";
        let v = rpc_body(sse).unwrap();
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        let inner: Value = serde_json::from_str(text).unwrap();
        let a = Asset::from_json(&inner["assetsData"][0]);
        assert_eq!(a.ticker, "NVDA");
        assert_eq!(a.smart_score, Some(8.0));
        assert!((a.upside_pct.unwrap() - 12.0).abs() < 1e-9);
    }
    #[test]
    fn beat_record() {
        let e = Earnings::from_json(&json!({"quarters":[{"actual_eps":1.1,"estimate_eps":1.0},{"actual_eps":0.9,"estimate_eps":1.0,"eps_surprise_pct":-10.0}],"next_quarter":{"report_date":"2027-02-20","consensus_eps":1.3}}));
        let (b, n, avg) = e.beat_record();
        assert_eq!((b, n), (1, 2));
        assert!(avg.unwrap().abs() < 1e-6);
        assert_eq!(e.next_eps, Some(1.3));
    }
}
