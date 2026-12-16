//! TradingView screener client (scanner.tradingview.com).

use crate::config::Profile;
use crate::market::Market;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const US_EXCHANGES: [&str; 5] = ["NASDAQ", "NYSE", "AMEX", "CBOE", "OTC"];

/// One result of a symbol search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolHit {
    /// EXCHANGE:SYMBOL
    pub ticker: String,
    pub symbol: String,
    /// Company or fund name.
    pub name: String,
    pub kind: String,
}

/// The global endpoint serves every market; each request names its markets.
const SCAN_URL: &str = "https://scanner.tradingview.com/global/scan";
pub const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

/// Fixed columns, in order. `Row::from_values` relies on these indexes.
const COLS: &[&str] = &[
    "name",                       // 0
    "description",                // 1
    "close",                      // 2
    "change",                     // 3
    "change_abs",                 // 4
    "volume",                     // 5
    "relative_volume_10d_calc",   // 6
    "market_cap_basic",           // 7
    "earnings_release_next_date", // 8
    "RSI",                        // 9
    "SMA50",                      // 10
    "SMA200",                     // 11
    "price_52_week_high",         // 12
    "price_52_week_low",          // 13
    "gap",                        // 14
    "premarket_change",           // 15
    "sector",                     // 16
    "Recommend.All",              // 17
    "price_earnings_ttm",         // 18
    "average_volume_10d_calc",    // 19
    "ATR",                        // 20
    "EMA20",                      // 21
    "earnings_release_next_time", // 22: -1 before the open, 1 after the close, 0 not confirmed
    "earnings_per_share_forecast_next_fq", // 23
    "revenue_forecast_next_fq",   // 24
    "price_target_average",       // 25
    "recommendation_mark",        // 26: analyst consensus 1 (strong buy) .. 5 (strong sell)
    "industry",                   // 27
    "postmarket_change",          // 28
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Row {
    pub ticker: String, // EXCHANGE:SYMBOL
    pub symbol: String,
    pub name: String,
    pub close: Option<f64>,
    pub change_pct: Option<f64>,
    pub change_abs: Option<f64>,
    pub volume: Option<f64>,
    pub rel_volume: Option<f64>,
    pub market_cap: Option<f64>,
    pub earnings_ts: Option<i64>,
    pub rsi: Option<f64>,
    pub sma50: Option<f64>,
    pub sma200: Option<f64>,
    pub high_52w: Option<f64>,
    pub low_52w: Option<f64>,
    pub gap_pct: Option<f64>,
    pub premarket_change_pct: Option<f64>,
    pub sector: String,
    pub rating: Option<f64>,
    pub pe: Option<f64>,
    pub avg_volume: Option<f64>,
    pub atr: Option<f64>,
    pub ema20: Option<f64>,
    /// -1 before the open, 1 after the close, 0 / None not confirmed.
    #[serde(default)]
    pub earnings_time: Option<i64>,
    #[serde(default)]
    pub eps_forecast: Option<f64>,
    #[serde(default)]
    pub revenue_forecast: Option<f64>,
    #[serde(default)]
    pub price_target: Option<f64>,
    /// Analyst consensus 1 (strong buy) .. 5 (strong sell).
    #[serde(default)]
    pub analyst_mark: Option<f64>,
    #[serde(default)]
    pub industry: String,
    /// After-hours move (%), from 4 pm to 8 pm New York time.
    #[serde(default)]
    pub postmarket_change_pct: Option<f64>,
    pub extra: Vec<(String, Value)>,
}

fn f(v: &Value) -> Option<f64> {
    v.as_f64()
}
fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

impl Row {
    fn from_values(ticker: &str, d: &[Value], extra_cols: &[String]) -> Self {
        let g = |i: usize| d.get(i).cloned().unwrap_or(Value::Null);
        let extra = extra_cols
            .iter()
            .enumerate()
            .map(|(i, c)| (c.clone(), g(COLS.len() + i)))
            .collect();
        Row {
            ticker: ticker.to_string(),
            symbol: s(&g(0)),
            name: s(&g(1)),
            close: f(&g(2)),
            change_pct: f(&g(3)),
            change_abs: f(&g(4)),
            volume: f(&g(5)),
            rel_volume: f(&g(6)),
            market_cap: f(&g(7)),
            earnings_ts: g(8).as_f64().map(|x| x as i64),
            rsi: f(&g(9)),
            sma50: f(&g(10)),
            sma200: f(&g(11)),
            high_52w: f(&g(12)),
            low_52w: f(&g(13)),
            gap_pct: f(&g(14)),
            premarket_change_pct: f(&g(15)),
            sector: s(&g(16)),
            rating: f(&g(17)),
            pe: f(&g(18)),
            avg_volume: f(&g(19)),
            atr: f(&g(20)),
            ema20: f(&g(21)),
            earnings_time: g(22).as_f64().map(|x| x as i64),
            eps_forecast: f(&g(23)),
            revenue_forecast: f(&g(24)),
            price_target: f(&g(25)),
            analyst_mark: f(&g(26)),
            industry: s(&g(27)),
            postmarket_change_pct: f(&g(28)),
            extra,
        }
    }
}

#[derive(Clone)]
pub struct Scanner {
    http: reqwest::Client,
}

fn universe_set(u: &str) -> Option<&'static str> {
    match u.to_ascii_lowercase().as_str() {
        "sp500" | "spx" | "s&p500" | "s&p" => Some("SYML:SP;SPX"),
        "ndx100" | "ndx" | "nasdaq100" | "nasdaq" => Some("SYML:NASDAQ;NDX"),
        "dow30" | "dow" | "dji" => Some("SYML:DJ;DJI"),
        "asx200" | "xjo" | "asx 200" => Some("SYML:ASX;XJO"),
        "asx300" | "xko" | "asx 300" => Some("SYML:ASX;XKO"),
        _ => None,
    }
}

/// Market a universe name belongs to ("asx200", "asx" → ASX).
fn universe_market(u: &str) -> Option<Market> {
    let u = u.to_ascii_lowercase();
    if u.starts_with("asx") || u == "xjo" || u == "xko" {
        Some(Market::Asx)
    } else if universe_set(&u).is_some() {
        Some(Market::Us)
    } else {
        None
    }
}

/// Markets a profile scans: its `market` setting, else its universes, else the custom
/// symbols' own markets, else the US.
pub fn profile_markets(p: &Profile) -> Vec<Market> {
    let mut out: Vec<Market> = vec![];
    let mut add = |m: Market| {
        if !out.contains(&m) {
            out.push(m)
        }
    };
    if let Some(m) = p.market.as_deref().and_then(Market::from_key) {
        add(m);
    }
    for u in &p.universe {
        if let Some(m) = universe_market(u) {
            add(m);
        }
    }
    if p.universe.iter().any(|u| u.eq_ignore_ascii_case("custom")) {
        for s in &p.symbols {
            add(Market::of(s));
        }
    }
    if out.is_empty() {
        out.push(Market::Us);
    }
    out
}

/// Does a scanner row match one of the symbols the user listed? Prefixed tickers must
/// match exactly; bare ones match the US listing ("BHP" is the NYSE ADR, "ASX:BHP" or
/// "BHP.AX" the ASX share).
fn matches_custom(row_ticker: &str, row_symbol: &str, wanted: &[String]) -> bool {
    let rt = row_ticker.to_ascii_uppercase();
    wanted.iter().any(|q| {
        let q = q.trim().to_ascii_uppercase();
        if Market::of(&q) == Market::Asx {
            crate::market::qsym(&q) == crate::market::qsym(&rt)
        } else if q.contains(':') {
            q == rt
        } else {
            bare(&q) == row_symbol.to_ascii_uppercase() && Market::of(&rt) == Market::Us
        }
    })
}

pub fn sort_field(key: &str) -> &str {
    match key {
        "volume" => "volume",
        "change" => "change",
        "rel_volume" | "relvol" => "relative_volume_10d_calc",
        "gap" => "gap",
        "market_cap" | "mcap" => "market_cap_basic",
        "rsi" => "RSI",
        "price" => "close",
        "earnings" => "earnings_release_next_date",
        "rating" => "Recommend.All",
        "premarket" => "premarket_change",
        other => other,
    }
}

fn push(filters: &mut Vec<Value>, left: &str, op: &str, right: Value) {
    filters.push(json!({ "left": left, "operation": op, "right": right }));
}

impl Scanner {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(UA)
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(8))
            // Drop idle connections quickly and probe live ones, so a sleep/wake or a VPN
            // switch doesn't leave the app reusing dead sockets until they time out.
            .pool_idle_timeout(std::time::Duration::from_secs(20))
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .gzip(true)
            .build()?;
        Ok(Self { http })
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// TradingView symbol search by ticker or company name: US listings first, then ASX.
    pub async fn search(&self, text: &str) -> Result<Vec<SymbolHit>> {
        let resp = self
            .http
            .get("https://symbol-search.tradingview.com/symbol_search/v3/")
            .query(&[("text", text), ("hl", "0"), ("exchange", ""), ("lang", "en"), ("search_type", "undefined"), ("domain", "production"), ("sort_by_country", "US")])
            .header("Origin", "https://www.tradingview.com")
            .header("Referer", "https://www.tradingview.com/")
            .send()
            .await
            .context("TradingView symbol search failed")?;
        let v: Value = resp.json().await.context("bad symbol search response")?;
        let mut out = vec![];
        for h in v["symbols"].as_array().cloned().unwrap_or_default() {
            let g = |k: &str| h[k].as_str().unwrap_or("").to_string();
            let exchange = h["prefix"].as_str().map(str::to_string).unwrap_or_else(|| g("exchange"));
            let us = g("country") == "US" && US_EXCHANGES.contains(&exchange.as_str());
            if (us || exchange == "ASX") && matches!(g("type").as_str(), "stock" | "fund" | "dr") {
                out.push(SymbolHit { ticker: format!("{exchange}:{}", g("symbol")), symbol: g("symbol"), name: g("description"), kind: g("type") });
            }
        }
        // US listings first: a bare "BHP" means the NYSE listing unless the user says ASX.
        out.sort_by_key(|h| Market::of(&h.ticker) == Market::Asx);
        Ok(out)
    }

    /// Turn what the user typed ("ant", "NASDAQ:ANT", "Anthropic", "berkshire", "ASX:BHP",
    /// "BHP.AX") into one listing.
    /// An exact ticker match wins; otherwise the top search hit for the name.
    pub async fn resolve(&self, text: &str) -> Result<SymbolHit> {
        let t = text.trim().trim_start_matches('$');
        if t.is_empty() {
            anyhow::bail!("nothing to look up");
        }
        // "BHP.AX" is Yahoo's way of writing ASX:BHP.
        let t_owned = if t.to_ascii_uppercase().ends_with(".AX") { crate::market::tv_ticker(t) } else { t.to_string() };
        let t = t_owned.as_str();
        if t.contains(':') {
            let ticker = t.to_uppercase();
            let name = self.quotes(&[ticker.clone()]).await.ok().and_then(|r| r.into_iter().next()).map(|r| r.name).unwrap_or_default();
            return Ok(SymbolHit { symbol: bare(&ticker), ticker, name, kind: String::new() });
        }
        let up = t.to_uppercase();
        let hits = self.search(t).await.unwrap_or_default();
        let norm = |s: &str| s.replace(['.', '/', '-'], "");
        if let Some(h) = hits.iter().find(|h| norm(&h.symbol) == norm(&up)) {
            return Ok(h.clone());
        }
        let looks_like_ticker = up.len() <= 6 && up.chars().all(|c| c.is_ascii_alphanumeric() || c == '.');
        if looks_like_ticker {
            // Search may be down: fall back to the scanner's exact-name lookup.
            if let Some(r) = self.quotes(&[up.clone()]).await.ok().and_then(|r| r.into_iter().next()) {
                return Ok(SymbolHit { ticker: r.ticker.clone(), symbol: r.symbol.clone(), name: r.name.clone(), kind: String::new() });
            }
        }
        // No listing has exactly that ticker: take the best name match ("apple" -> AAPL).
        if let Some(h) = hits.into_iter().next() {
            return Ok(h);
        }
        anyhow::bail!("no US or ASX stock found for \"{t}\" (for an ASX stock type e.g. ASX:BHP or BHP.AX)")
    }

    /// Build the TradingView request body for a profile.
    pub fn build_request(p: &Profile) -> Value {
        let mut filters: Vec<Value> = Vec::new();
        let mut sets: Vec<&str> = Vec::new();
        let mut use_all = p.universe.is_empty();
        let mut custom = false;
        for u in &p.universe {
            match u.to_ascii_lowercase().as_str() {
                "all" => use_all = true,
                "custom" => custom = true,
                other => {
                    if let Some(set) = universe_set(other) {
                        sets.push(set)
                    }
                }
            }
        }

        if custom && !p.symbols.is_empty() {
            let names: Vec<String> = p.symbols.iter().map(|s| bare(s).trim_end_matches(".AX").to_string()).collect();
            push(&mut filters, "name", "in_range", json!(names));
            push(&mut filters, "is_primary", "equal", json!(true));
        }
        if !sets.is_empty() || use_all || custom {
            push(&mut filters, "type", "in_range", json!(["stock", "dr", "fund"]));
        }

        let opt = |filters: &mut Vec<Value>, field: &str, op: &str, v: Option<f64>| {
            if let Some(v) = v {
                push(filters, field, op, json!(v));
            }
        };
        opt(&mut filters, "close", "egreater", p.min_price);
        opt(&mut filters, "close", "eless", p.max_price);
        opt(&mut filters, "volume", "egreater", p.min_volume);
        opt(&mut filters, "average_volume_10d_calc", "egreater", p.min_avg_volume);
        opt(&mut filters, "relative_volume_10d_calc", "egreater", p.min_rel_volume);
        opt(&mut filters, "change", "egreater", p.min_change_pct);
        opt(&mut filters, "change", "eless", p.max_change_pct);
        opt(&mut filters, "gap", "egreater", p.min_gap_pct);
        opt(&mut filters, "gap", "eless", p.max_gap_pct);
        opt(&mut filters, "premarket_change", "egreater", p.min_premarket_change_pct);
        opt(&mut filters, "premarket_change", "eless", p.max_premarket_change_pct);
        opt(&mut filters, "market_cap_basic", "egreater", p.min_market_cap_b.map(|b| b * 1e9));
        opt(&mut filters, "market_cap_basic", "eless", p.max_market_cap_b.map(|b| b * 1e9));
        opt(&mut filters, "price_earnings_ttm", "egreater", p.min_pe);
        opt(&mut filters, "price_earnings_ttm", "eless", p.max_pe);
        opt(&mut filters, "RSI", "egreater", p.min_rsi);
        opt(&mut filters, "RSI", "eless", p.max_rsi);
        opt(&mut filters, "Recommend.All", "egreater", p.min_rating);
        opt(&mut filters, "Recommend.All", "eless", p.max_rating);

        for (flag, field) in [
            (p.above_sma50, "SMA50"),
            (p.above_sma200, "SMA200"),
            (p.above_ema20, "EMA20"),
        ] {
            if let Some(above) = flag {
                push(&mut filters, "close", if above { "greater" } else { "less" }, json!(field));
            }
        }

        if let Some(days) = p.earnings_within_days {
            let now = chrono::Utc::now().timestamp();
            let start = now - now % 86_400; // today 00:00 UTC
            push(
                &mut filters,
                "earnings_release_next_date",
                "in_range",
                json!([start, now + days as i64 * 86_400]),
            );
        }
        if !p.sectors.is_empty() {
            push(&mut filters, "sector", "in_range", json!(p.sectors));
        }
        if !p.exclude.is_empty() {
            let ex: Vec<String> = p.exclude.iter().map(|s| bare(s)).collect();
            push(&mut filters, "name", "not_in_range", json!(ex));
        }
        for rf in &p.extra_filters {
            push(&mut filters, &rf.left, &rf.operation, rf.right.clone());
        }

        let mut columns: Vec<String> = COLS.iter().map(|s| s.to_string()).collect();
        columns.extend(p.extra_columns.iter().cloned());

        let sort_key = p.sort_by.clone().unwrap_or_else(|| "volume".into());
        // abs_change is sorted client-side; ask TV for volume order meanwhile.
        let tv_sort = if sort_key == "abs_change" { "volume".to_string() } else { sort_field(&sort_key).to_string() };

        let mut body = json!({
            "columns": columns,
            "filter": filters,
            "markets": profile_markets(p).iter().map(|m| m.tv_market()).collect::<Vec<_>>(),
            "sort": { "sortBy": tv_sort, "sortOrder": if p.sort_desc.unwrap_or(true) { "desc" } else { "asc" } },
            // Index universes are < 600 names: fetch all and post-filter locally.
            "range": [0, 1000],
            "options": { "lang": "en" }
        });
        if !sets.is_empty() && !use_all && !custom {
            body["symbols"] = json!({ "symbolset": sets });
        } else if !sets.is_empty() && custom {
            // custom + index: union handled by running symbolset; custom names added in a 2nd query
            body["symbols"] = json!({ "symbolset": sets });
        }
        body
    }

    pub async fn scan(&self, p: &Profile) -> Result<(usize, Vec<Row>)> {
        let mut rows = self.run(Self::build_request(p), &p.extra_columns).await?;

        // custom symbols combined with index universes -> second query, union
        let has_index = p.universe.iter().any(|u| universe_set(u).is_some());
        let has_custom = p.universe.iter().any(|u| u.eq_ignore_ascii_case("custom"));
        // Custom symbols alone: keep only the listings asked for (a bare "BHP" also
        // matches ASX:BHP and other markets' namesakes).
        if has_custom && !has_index && !p.symbols.is_empty() {
            rows.retain(|r| matches_custom(&r.ticker, &r.symbol, &p.symbols));
        }
        if has_index && has_custom && !p.symbols.is_empty() {
            let mut cp = p.clone();
            cp.universe = vec!["custom".into()];
            let mut req = Self::build_request(&cp);
            req.as_object_mut().unwrap().remove("symbols");
            for r in self.run(req, &p.extra_columns).await? {
                if matches_custom(&r.ticker, &r.symbol, &p.symbols) && !rows.iter().any(|x| x.ticker == r.ticker) {
                    rows.push(r);
                }
            }
        }

        // Local post-filters TradingView can't express directly.
        rows.retain(|r| {
            if let (Some(pct), Some(c), Some(h)) = (p.within_pct_of_52w_high, r.close, r.high_52w) {
                if c < h * (1.0 - pct / 100.0) {
                    return false;
                }
            }
            if let (Some(pct), Some(c), Some(l)) = (p.within_pct_of_52w_low, r.close, r.low_52w) {
                if c > l * (1.0 + pct / 100.0) {
                    return false;
                }
            }
            if let Some(m) = p.min_abs_change_pct {
                if r.change_pct.map(|c| c.abs() < m).unwrap_or(true) {
                    return false;
                }
            }
            if (p.within_pct_of_52w_high.is_some() && r.high_52w.is_none())
                || (p.within_pct_of_52w_low.is_some() && r.low_52w.is_none())
            {
                return false;
            }
            true
        });

        if p.sort_by.as_deref() == Some("abs_change") {
            let desc = p.sort_desc.unwrap_or(true);
            rows.sort_by(|a, b| {
                let (x, y) = (a.change_pct.unwrap_or(0.0).abs(), b.change_pct.unwrap_or(0.0).abs());
                let o = x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
                if desc { o.reverse() } else { o }
            });
        }
        let matched = rows.len();
        rows.truncate(p.limit.unwrap_or(25));
        Ok((matched, rows))
    }

    /// Fetch full rows for specific tickers (bare "AAPL" or "NASDAQ:AAPL").
    pub async fn quotes(&self, symbols: &[String]) -> Result<Vec<Row>> {
        if symbols.is_empty() {
            return Ok(vec![]);
        }
        // "BHP.AX" (Yahoo style) is ASX:BHP.
        let symbols: Vec<String> = symbols.iter().map(|s| if Market::of(s) == Market::Asx { crate::market::tv_ticker(s) } else { s.clone() }).collect();
        let tickers: Vec<&String> = symbols.iter().filter(|s| s.contains(':')).collect();
        let bares: Vec<String> = symbols.iter().filter(|s| !s.contains(':')).cloned().collect();
        let mut out = Vec::new();
        let columns: Vec<&str> = COLS.to_vec();
        if !tickers.is_empty() {
            let body = json!({ "columns": columns, "symbols": { "tickers": tickers }, "range": [0, 500] });
            out.extend(self.run(body, &[]).await?);
        }
        if !bares.is_empty() {
            let body = json!({
                "columns": columns,
                "markets": ["america"],
                "filter": [
                    { "left": "name", "operation": "in_range", "right": bares },
                    { "left": "type", "operation": "in_range", "right": ["stock", "dr", "fund"] },
                    { "left": "is_primary", "operation": "equal", "right": true }
                ],
                "sort": { "sortBy": "market_cap_basic", "sortOrder": "desc" },
                "range": [0, 500]
            });
            out.extend(self.run(body, &[]).await?);
        }
        Ok(out)
    }

    async fn run(&self, body: Value, extra_cols: &[String]) -> Result<Vec<Row>> {
        let resp = self
            .http
            .post(SCAN_URL)
            .header("Origin", "https://www.tradingview.com")
            .header("Referer", "https://www.tradingview.com/")
            .json(&body)
            .send()
            .await
            .context("TradingView scanner request failed")?;
        let status = resp.status();
        let v: Value = resp.json().await.context("bad scanner response")?;
        if !status.is_success() || v.get("error").map(|e| !e.is_null()).unwrap_or(false) {
            anyhow::bail!("scanner error ({status}): {}", v.get("error").cloned().unwrap_or(v.clone()));
        }
        let data = v["data"].as_array().cloned().unwrap_or_default();
        Ok(data
            .iter()
            .filter_map(|item| {
                let t = item["s"].as_str()?;
                let d = item["d"].as_array()?;
                Some(Row::from_values(t, d, extra_cols))
            })
            .collect())
    }
}

/// "NASDAQ:AAPL" -> "AAPL"
pub fn bare(s: &str) -> String {
    let s = crate::market::canon(s);
    s.rsplit(':').next().unwrap_or(&s).trim().to_string()
}

/// "before the open" / "after the close" / "time not confirmed" for TradingView's earnings time code.
pub fn earnings_timing(code: Option<i64>) -> &'static str {
    match code {
        Some(-1) => "before the open",
        Some(1) => "after the close",
        _ => "time not confirmed",
    }
}

/// Analyst consensus label for TradingView's recommendation mark (1 strong buy .. 5 strong sell).
pub fn analyst_label(mark: f64) -> &'static str {
    match mark {
        m if m < 1.5 => "Strong Buy",
        m if m < 2.2 => "Buy",
        m if m < 3.0 => "Hold",
        m if m < 4.0 => "Sell",
        _ => "Strong Sell",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_symbols_pick_the_right_listing() {
        let want = vec!["BHP".to_string(), "ASX:CBA".to_string(), "XRO.AX".to_string()];
        assert!(matches_custom("NYSE:BHP", "BHP", &want));
        assert!(!matches_custom("ASX:BHP", "BHP", &want));
        assert!(matches_custom("ASX:CBA", "CBA", &want));
        assert!(matches_custom("ASX:XRO", "XRO", &want));
        assert!(!matches_custom("NASDAQ:XRO", "XRO", &want));
    }

    #[test]
    fn profile_markets_follow_universe_and_symbols() {
        let p = Profile { universe: vec!["asx200".into()], ..Default::default() };
        assert_eq!(profile_markets(&p), vec![Market::Asx]);
        let p = Profile { universe: vec!["sp500".into()], ..Default::default() };
        assert_eq!(profile_markets(&p), vec![Market::Us]);
        let p = Profile { universe: vec!["custom".into()], symbols: vec!["NVDA".into(), "ASX:BHP".into()], ..Default::default() };
        assert_eq!(profile_markets(&p), vec![Market::Us, Market::Asx]);
        let p = Profile { universe: vec!["all".into()], market: Some("asx".into()), ..Default::default() };
        assert_eq!(Scanner::build_request(&p)["markets"], serde_json::json!(["australia"]));
        assert_eq!(universe_set("asx200"), Some("SYML:ASX;XJO"));
    }
}
