//! Headline catalyst tagging, headline tone, and analyst consensus ("what investors think").

use crate::news::NewsItem;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub enum Catalyst {
    Earnings,
    Debt,
    Deal,
    Analyst,
    Regulatory,
    Guidance,
    Product,
    Insider,
    Macro,
    Other,
}

impl Catalyst {
    pub fn label(&self) -> &'static str {
        match self {
            Catalyst::Earnings => "Earnings",
            Catalyst::Debt => "Debt / financing",
            Catalyst::Deal => "Deal / M&A",
            Catalyst::Analyst => "Analyst",
            Catalyst::Regulatory => "Regulatory / Legal",
            Catalyst::Guidance => "Guidance",
            Catalyst::Product => "Product / Contract",
            Catalyst::Insider => "Insider",
            Catalyst::Macro => "Macro",
            Catalyst::Other => "News",
        }
    }
    /// How likely this kind of news is to move a stock today (0..1).
    pub fn weight(&self) -> f64 {
        match self {
            Catalyst::Earnings => 1.0,
            Catalyst::Debt => 0.8,
            Catalyst::Deal => 0.9,
            Catalyst::Guidance => 0.8,
            Catalyst::Regulatory => 0.7,
            Catalyst::Analyst => 0.5,
            Catalyst::Product => 0.5,
            Catalyst::Insider => 0.3,
            Catalyst::Macro => 0.3,
            Catalyst::Other => 0.2,
        }
    }
}

// Checked in order; specific phrases first. Matched on word boundaries.
const RULES: &[(Catalyst, &[&str])] = &[
    (Catalyst::Earnings, &["earnings", "quarterly results", "q1", "q2", "q3", "q4", "eps", "beats estimates", "misses estimates", "fiscal results", "10-k", "10-q", "results"]),
    (Catalyst::Debt, &["debt", "bankruptcy", "chapter 11", "default", "defaults", "credit rating", "junk", "going concern", "restructuring", "liquidity", "share offering", "stock offering", "public offering", "convertible", "notes offering", "dilution", "dilutive", "refinancing", "covenant", "creditors", "delisting", "delisted"]),
    (Catalyst::Analyst, &["upgrade", "upgrades", "upgraded", "downgrade", "downgrades", "downgraded", "price target", "initiates", "initiated", "reiterates", "overweight", "underweight", "outperform", "underperform"]),
    (Catalyst::Guidance, &["guidance", "outlook", "forecast", "raises forecast", "cuts forecast", "warns", "profit warning"]),
    (Catalyst::Regulatory, &["fda", "approval", "approves", "sec", "probe", "investigation", "lawsuit", "antitrust", "doj", "ftc", "settlement", "recall", "sanctions", "tariff", "tariffs", "ban", "coverage proposal", "trial"]),
    (Catalyst::Deal, &["acquire", "acquires", "acquisition", "merger", "merge", "buyout", "takeover", "to buy", "deal", "bid for", "spin-off", "spinoff", "joint venture", "agrees to buy", "to acquire"]),
    (Catalyst::Product, &["launch", "launches", "unveils", "contract", "wins", "awarded", "partnership", "partners with", "order"]),
    (Catalyst::Insider, &["insider", "sold shares", "bought shares", "13f", "stake in"]),
    (Catalyst::Macro, &["fed", "inflation", "cpi", "jobs report", "rate cut", "treasury", "recession", "gdp"]),
];

const POS: &[&str] = &[
    "beat", "beats", "surge", "surges", "soar", "soars", "jump", "jumps", "rally", "rallies", "record", "upgrade", "upgrades",
    "raises", "raised", "strong", "growth", "wins", "win", "approval", "approved", "approves", "outperform", "bullish", "gain",
    "gains", "rebound", "higher", "boost", "boosts", "buy", "tops", "exceeds", "expands", "profit", "breakout", "accelerat",
];
const NEG: &[&str] = &[
    "miss", "misses", "plunge", "plunges", "sink", "sinks", "slump", "slumps", "fall", "falls", "drop", "drops", "downgrade",
    "downgrades", "cut", "cuts", "lowers", "weak", "probe", "lawsuit", "investigation", "recall", "warns", "warning", "bearish",
    "loss", "losses", "decline", "declines", "lower", "sell", "selloff", "layoffs", "fraud", "halt", "delay", "crash", "tumble",
    "bankrupt", "default", "dilut", "delist", "subpoena", "fined", "rejects", "rejected", "disappoint", "slash", "suspend",
    "sues", "sued", "charged",
];

pub fn classify(title: &str) -> Catalyst {
    // Normalise to " word word " so phrases match on word boundaries.
    let norm: String = title.to_lowercase().chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { ' ' }).collect();
    let t = format!(" {} ", norm.split_whitespace().collect::<Vec<_>>().join(" "));
    for (cat, words) in RULES {
        if words.iter().any(|w| t.contains(&format!(" {w} "))) {
            return *cat;
        }
    }
    Catalyst::Other
}

/// Most important catalyst across headlines: weight x how often it appears.
pub fn dominant(cats: &[Catalyst]) -> Option<Catalyst> {
    let mut best: Option<(Catalyst, f64)> = None;
    for c in cats {
        if *c == Catalyst::Other {
            continue;
        }
        let n = cats.iter().filter(|x| *x == c).count() as f64;
        let s = c.weight() * (1.0 + n.ln());
        if best.map(|(_, b)| s > b).unwrap_or(true) {
            best = Some((*c, s));
        }
    }
    best.map(|(c, _)| c)
}

/// Headline tone: -1 (negative) .. +1 (positive).
pub fn tone(title: &str) -> f64 {
    let t = title.to_lowercase();
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let p = words.iter().filter(|w| POS.iter().any(|x| w.starts_with(x))).count() as f64;
    let n = words.iter().filter(|w| NEG.iter().any(|x| w.starts_with(x))).count() as f64;
    if p + n == 0.0 { 0.0 } else { (p - n) / (p + n) }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Analyst {
    /// TradingView consensus: 1 = strong buy .. 5 = strong sell
    pub mark: Option<f64>,
    pub buy: u32,
    pub hold: u32,
    pub sell: u32,
    pub target_avg: Option<f64>,
    pub target_high: Option<f64>,
    pub target_low: Option<f64>,
    pub close: Option<f64>,
}

impl Analyst {
    pub fn label(&self) -> &'static str {
        match self.mark {
            Some(m) if m <= 1.5 => "Strong Buy",
            Some(m) if m <= 2.5 => "Buy",
            Some(m) if m <= 3.5 => "Hold",
            Some(m) if m <= 4.5 => "Sell",
            Some(_) => "Strong Sell",
            None => "n/a",
        }
    }
    pub fn upside_pct(&self) -> Option<f64> {
        match (self.target_avg, self.close) {
            (Some(t), Some(c)) if c > 0.0 => Some((t / c - 1.0) * 100.0),
            _ => None,
        }
    }
}

/// Analyst consensus + price targets for one or more tickers (EXCHANGE:SYM).
pub async fn analysts(http: &reqwest::Client, tickers: &[String]) -> Result<Vec<(String, Analyst)>> {
    if tickers.is_empty() {
        return Ok(vec![]);
    }
    let body = json!({
        "columns": ["recommendation_mark", "recommendation_buy", "recommendation_hold", "recommendation_sell",
                    "price_target_average", "price_target_high", "price_target_low", "close"],
        "symbols": { "tickers": tickers.iter().map(|t| crate::market::tv_ticker(t)).collect::<Vec<_>>() },
        "range": [0, 600]
    });
    let v: Value = http
        .post("https://scanner.tradingview.com/global/scan")
        .header("Origin", "https://www.tradingview.com")
        .json(&body)
        .send()
        .await?
        .json()
        .await?;
    let mut out = vec![];
    for item in v["data"].as_array().cloned().unwrap_or_default() {
        let d = item["d"].as_array().cloned().unwrap_or_default();
        let f = |i: usize| d.get(i).and_then(|x| x.as_f64());
        out.push((
            item["s"].as_str().unwrap_or_default().to_string(),
            Analyst {
                mark: f(0),
                buy: f(1).unwrap_or(0.0) as u32,
                hold: f(2).unwrap_or(0.0) as u32,
                sell: f(3).unwrap_or(0.0) as u32,
                target_avg: f(4),
                target_high: f(5),
                target_low: f(6),
                close: f(7),
            },
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Mood {
    /// -100 (very bearish) .. +100 (very bullish)
    pub score: f64,
    pub label: String,
    pub headline_tone: f64,
    pub headlines: usize,
    pub summary: String,
}

/// Blend headline tone, analyst consensus and today's move into one "investor mood".
pub fn mood(news: &[&NewsItem], analyst: Option<&Analyst>, change_pct: Option<f64>) -> Mood {
    let tones: Vec<f64> = news.iter().map(|n| tone(&n.title)).collect();
    let ht = if tones.is_empty() { 0.0 } else { tones.iter().sum::<f64>() / tones.len() as f64 };
    let an = analyst.and_then(|a| a.mark).map(|m| (3.0 - m) / 2.0).unwrap_or(0.0); // +1 strong buy .. -1 strong sell
    let mv = change_pct.map(|c| (c / 5.0).clamp(-1.0, 1.0)).unwrap_or(0.0);
    let w_news = if tones.is_empty() { 0.0 } else { 0.45 };
    let score = ((ht * w_news + an * 0.35 + mv * 0.2) / (w_news + 0.55) * 100.0).clamp(-100.0, 100.0);
    let label = match score {
        s if s >= 40.0 => "Bullish",
        s if s >= 12.0 => "Leaning bullish",
        s if s > -12.0 => "Mixed",
        s if s > -40.0 => "Leaning bearish",
        _ => "Bearish",
    };
    let mut parts = vec![];
    if !tones.is_empty() {
        let pos = tones.iter().filter(|t| **t > 0.0).count();
        let neg = tones.iter().filter(|t| **t < 0.0).count();
        parts.push(format!("{} headlines ({pos} positive, {neg} negative)", tones.len()));
    }
    if let Some(a) = analyst {
        let up = a.upside_pct().map(|u| format!(", avg target {u:+.0}%")).unwrap_or_default();
        parts.push(format!("analysts {} ({} buy / {} hold / {} sell{up})", a.label(), a.buy, a.hold, a.sell));
    }
    if let Some(c) = change_pct {
        parts.push(format!("price {c:+.1}% today"));
    }
    Mood { score: score.round(), label: label.into(), headline_tone: ht, headlines: tones.len(), summary: parts.join("; ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tags() {
        assert_eq!(classify("Biogen to acquire rival in $5B deal"), Catalyst::Deal);
        assert_eq!(classify("DexCom Price Target Cut to $98"), Catalyst::Analyst);
        assert_eq!(classify("Car dealer sales rise"), Catalyst::Other);
        assert_eq!(classify("Apple Q4 earnings beat estimates"), Catalyst::Earnings);
        assert_eq!(classify("Morgan Stanley upgrades NVDA"), Catalyst::Analyst);
        assert_eq!(classify("Retailer warns of going concern as debt piles up"), Catalyst::Debt);
        assert_eq!(classify("Company prices $500M stock offering"), Catalyst::Debt);
        assert!(tone("Stock surges to record after earnings beat") > 0.5);
        assert!(tone("Shares plunge as company misses and cuts outlook") < -0.5);
    }
}
