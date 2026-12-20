//! Catalyst Analyst (plan section 2, agent 5): what, if anything, is moving each name today.
//!
//! * Items: the company's recent SEC EDGAR 8-K filings (the public per-company submissions
//!   feed, with the User-Agent from `[agents] edgar_user_agent`; nothing personal is sent) and
//!   its headlines from the configured news sources (plus any `Headline` event on the bus).
//! * Each item is classified into a [`CatalystKind`] with a quality 0..1 by the LLM (cached
//!   forever per headline id or filing accession). When the LLM is off or gives no usable
//!   answer, the keyword classifier ([`classify_keywords`], built on `sentiment::classify` and
//!   `sentiment::tone`) and the 8-K item numbers decide.
//! * The per-symbol [`CatalystTag`] is kept for the day ([`tag_for`]) and published on the bus.
//! * [`gate`] turns a tag into a [`Verdict`]: momentum and gap entries on a name with no
//!   catalyst get the configured conviction (or a veto), and an offering / dilution vetoes
//!   longs. The analyst can never create a trade.

use super::Verdict;
use crate::bus::{Agent, Bus, Event};
use crate::clock::SessionPhase;
use crate::config::{AgentsCfg, Config};
use crate::llm_gateway::{CacheFor, LlmRequest};
use crate::market::Market;
use anyhow::Result;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalystKind {
    EarningsBeat,
    EarningsMiss,
    GuidanceUp,
    GuidanceDown,
    MAndA,
    AnalystUp,
    AnalystDown,
    OfferingDilution,
    LegalRegulatory,
    Other,
    None,
}

impl CatalystKind {
    pub fn key(self) -> &'static str {
        match self {
            CatalystKind::EarningsBeat => "earnings_beat",
            CatalystKind::EarningsMiss => "earnings_miss",
            CatalystKind::GuidanceUp => "guidance_up",
            CatalystKind::GuidanceDown => "guidance_down",
            CatalystKind::MAndA => "m_and_a",
            CatalystKind::AnalystUp => "analyst_up",
            CatalystKind::AnalystDown => "analyst_down",
            CatalystKind::OfferingDilution => "offering_dilution",
            CatalystKind::LegalRegulatory => "legal_regulatory",
            CatalystKind::Other => "other",
            CatalystKind::None => "none",
        }
    }

    /// A real catalyst (anything but none / other).
    pub fn real(self) -> bool {
        !matches!(self, CatalystKind::Other | CatalystKind::None)
    }
}

/// One headline or filing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalystItem {
    /// Headline id or filing accession number (the classification cache key).
    pub id: String,
    /// "edgar" or "news".
    pub source: String,
    pub title: String,
    /// Unix seconds (0 = unknown).
    pub ts: i64,
    /// 8-K item numbers ("2.02"), for the deterministic fallback.
    #[serde(default)]
    pub items: Vec<String>,
}

/// An item's class.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Classified {
    pub kind: CatalystKind,
    pub quality: f64,
}

/// The analyst's verdict on one symbol for the day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalystTag {
    pub symbol: String,
    pub kind: CatalystKind,
    pub quality: f64,
    /// "llm", "keywords" or "mixed".
    pub source: String,
    /// The item behind the tag.
    pub headline: String,
    pub items: usize,
    /// New York date.
    pub day: String,
    pub ts: i64,
}

// ───────────────────────────── classification ─────────────────────────────

/// 8-K item numbers that say what the filing is about.
fn edgar_item(item: &str) -> Option<(CatalystKind, f64, &'static str)> {
    Some(match item {
        "1.01" => (CatalystKind::MAndA, 0.5, "Entry into a material agreement"),
        "1.03" => (CatalystKind::LegalRegulatory, 0.8, "Bankruptcy or receivership"),
        "2.01" => (CatalystKind::MAndA, 0.7, "Completion of an acquisition or disposition"),
        "2.02" => (CatalystKind::Other, 0.6, "Results of operations (earnings)"),
        "2.05" | "2.06" => (CatalystKind::Other, 0.5, "Restructuring or impairment"),
        "3.01" => (CatalystKind::LegalRegulatory, 0.7, "Delisting notice"),
        "3.02" => (CatalystKind::OfferingDilution, 0.7, "Unregistered sale of equity"),
        "4.02" => (CatalystKind::LegalRegulatory, 0.7, "Non-reliance on financial statements"),
        "5.02" => (CatalystKind::Other, 0.4, "Officer or director change"),
        "7.01" => (CatalystKind::Other, 0.3, "Regulation FD disclosure"),
        "8.01" => (CatalystKind::Other, 0.3, "Other events"),
        _ => return None,
    })
}

/// The deterministic classifier: 8-K item numbers when there are any, else the keyword
/// catalyst and headline tone from `sentiment`. Its qualities are lower than the LLM's.
pub fn classify_keywords(item: &CatalystItem) -> Classified {
    if !item.items.is_empty() {
        let best = item.items.iter().filter_map(|i| edgar_item(i)).max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        return match best {
            Some((kind, quality, _)) => Classified { kind, quality },
            None => Classified { kind: CatalystKind::None, quality: 0.0 },
        };
    }
    use crate::sentiment::Catalyst as C;
    let t = item.title.to_lowercase();
    if ["offering", "dilut", "at-the-market", "priced public", "secondary"].iter().any(|w| t.contains(w)) && !t.contains("initial public") {
        return Classified { kind: CatalystKind::OfferingDilution, quality: 0.6 };
    }
    let tone = crate::sentiment::tone(&item.title);
    let dir = |up: CatalystKind, down: CatalystKind, q: f64| {
        if tone > 0.0 {
            Classified { kind: up, quality: q }
        } else if tone < 0.0 {
            Classified { kind: down, quality: q }
        } else {
            Classified { kind: CatalystKind::Other, quality: 0.4 }
        }
    };
    match crate::sentiment::classify(&item.title) {
        C::Earnings => dir(CatalystKind::EarningsBeat, CatalystKind::EarningsMiss, 0.6),
        C::Guidance => dir(CatalystKind::GuidanceUp, CatalystKind::GuidanceDown, 0.6),
        C::Analyst => dir(CatalystKind::AnalystUp, CatalystKind::AnalystDown, 0.4),
        C::Deal => Classified { kind: CatalystKind::MAndA, quality: 0.5 },
        C::Regulatory => Classified { kind: CatalystKind::LegalRegulatory, quality: 0.5 },
        C::Debt | C::Product | C::Insider | C::Macro => Classified { kind: CatalystKind::Other, quality: 0.3 },
        C::Other => Classified { kind: CatalystKind::Other, quality: 0.1 },
    }
}

const SYSTEM: &str = "You classify one news headline or SEC filing about a US-listed stock. Use only the text given; \
do not invent facts. Answer with one JSON object and nothing else: {\"kind\": K, \"quality\": Q}. K is exactly one of \
earnings_beat, earnings_miss, guidance_up, guidance_down, m_and_a, analyst_up, analyst_down, offering_dilution, \
legal_regulatory, other, none. Q is a number from 0 to 1: how clearly this is a real, company-specific catalyst likely \
to move the stock today (0 = noise or not about the company, 1 = unambiguous and material).";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LlmClass {
    kind: CatalystKind,
    quality: f64,
}

/// Classify with the LLM (cached forever per item id); None when it has no usable answer.
async fn classify_llm(g: &crate::llm_gateway::Gateway, symbol: &str, item: &CatalystItem) -> Option<Classified> {
    let user = format!("Symbol: {symbol}\nSource: {}\nItem: {}", item.source, item.title);
    let req = LlmRequest { cache: CacheFor::Forever, ..LlmRequest::tag("catalyst", symbol, json!({ "id": item.id, "title": item.title }), SYSTEM, user) };
    let c = g.ask_json::<LlmClass>(&req, |c| c.quality.is_finite() && (0.0..=1.0).contains(&c.quality)).await?;
    Some(Classified { kind: c.kind, quality: c.quality })
}

/// The day's tag from the classified items: an offering / dilution of quality ≥ 0.5 always
/// shows; otherwise the real catalyst with the best quality, else the best "other", else none.
pub fn aggregate(symbol: &str, items: &[(CatalystItem, Classified, bool)], day: &str, now: i64) -> CatalystTag {
    let llm = items.iter().filter(|x| x.2).count();
    let source = match (llm, items.len()) {
        (0, _) => "keywords",
        (a, b) if a == b => "llm",
        _ => "mixed",
    };
    let by_q = |a: &&(CatalystItem, Classified, bool), b: &&(CatalystItem, Classified, bool)| a.1.quality.partial_cmp(&b.1.quality).unwrap_or(std::cmp::Ordering::Equal);
    let pick = items
        .iter()
        .filter(|x| x.1.kind == CatalystKind::OfferingDilution && x.1.quality >= 0.5)
        .max_by(by_q)
        .or_else(|| items.iter().filter(|x| x.1.kind.real()).max_by(by_q))
        .or_else(|| items.iter().filter(|x| x.1.kind == CatalystKind::Other).max_by(by_q));
    match pick {
        Some((it, c, _)) => CatalystTag { symbol: symbol.into(), kind: c.kind, quality: super::clamp01(c.quality), source: source.into(), headline: it.title.clone(), items: items.len(), day: day.into(), ts: now },
        None => CatalystTag { symbol: symbol.into(), kind: CatalystKind::None, quality: 0.0, source: source.into(), headline: String::new(), items: items.len(), day: day.into(), ts: now },
    }
}

// ───────────────────────────── the gate ─────────────────────────────

/// No catalyst: none, or "other" below quality 0.3.
pub fn no_catalyst(t: &CatalystTag) -> bool {
    match t.kind {
        CatalystKind::None => true,
        CatalystKind::Other => t.quality < 0.3,
        _ => false,
    }
}

/// The analyst's verdict on an entry. No tag (the analyst has not looked at the name) is no
/// input. Only ever vetoes or shrinks.
pub fn gate(tag: Option<&CatalystTag>, long: bool, momentum: bool, cfg: &AgentsCfg) -> Verdict {
    let Some(t) = tag else { return Verdict::proceed() };
    if long && t.kind == CatalystKind::OfferingDilution && t.quality >= 0.5 {
        return Verdict::veto(format!("offering / dilution: {}", t.headline));
    }
    if momentum && no_catalyst(t) {
        return match cfg.no_catalyst.as_str() {
            "veto" => Verdict::veto("momentum entry with no catalyst"),
            "off" => Verdict::proceed(),
            _ => Verdict::shrink(cfg.no_catalyst_conviction, format!("no catalyst: conviction {:.2}", super::clamp01(cfg.no_catalyst_conviction))),
        };
    }
    Verdict::proceed()
}

// ───────────────────────────── today's tags ─────────────────────────────

static TAGS: RwLock<Option<HashMap<String, CatalystTag>>> = RwLock::new(None);

fn norm(symbol: &str) -> String {
    crate::market::qsym(symbol)
}

fn ny_day(now: i64) -> String {
    Market::Us.at(now).format("%Y-%m-%d").to_string()
}

pub fn set_tag(t: CatalystTag) {
    TAGS.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(norm(&t.symbol), t);
}

/// Today's tag for a symbol (New York day), if the analyst has one.
pub fn tag_for(symbol: &str, now: i64) -> Option<CatalystTag> {
    let day = ny_day(now);
    TAGS.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(&norm(symbol)).filter(|t| t.day == day).cloned()
}

// ───────────────────────────── SEC EDGAR ─────────────────────────────

/// 8-K filings in a company's submissions JSON filed on or after `since` (YYYY-MM-DD), newest
/// first. Also prospectus filings for offerings (424B*, S-1, S-3) as dilution items.
pub fn parse_filings(v: &Value, since: &str) -> Vec<CatalystItem> {
    let r = &v["filings"]["recent"];
    let col = |k: &str| r[k].as_array().cloned().unwrap_or_default();
    let (acc, date, form, items) = (col("accessionNumber"), col("filingDate"), col("form"), col("items"));
    let mut out = vec![];
    for i in 0..acc.len().min(date.len()).min(form.len()) {
        let d = date[i].as_str().unwrap_or("");
        if d < since {
            continue;
        }
        let f = form[i].as_str().unwrap_or("");
        let ts = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok().and_then(|x| x.and_hms_opt(12, 0, 0)).map(|x| x.and_utc().timestamp()).unwrap_or(0);
        let id = acc[i].as_str().unwrap_or("").to_string();
        if f == "8-K" || f == "8-K/A" {
            let its: Vec<String> = items.get(i).and_then(|x| x.as_str()).unwrap_or("").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            let names: Vec<String> = its.iter().map(|x| match edgar_item(x) {
                Some((_, _, n)) => format!("{x} {n}"),
                None => x.clone(),
            }).collect();
            out.push(CatalystItem { id, source: "edgar".into(), title: format!("{f} filed {d}: {}", names.join("; ")), ts, items: its });
        } else if f.starts_with("424B") || f == "S-1" || f == "S-3" {
            out.push(CatalystItem { id, source: "edgar".into(), title: format!("{f} filed {d}: prospectus (securities offering)"), ts, items: vec!["3.02".into()] });
        }
    }
    out.sort_by(|a, b| b.ts.cmp(&a.ts));
    out
}

/// Ticker → CIK from SEC's company_tickers.json.
pub fn parse_tickers(v: &Value) -> HashMap<String, u64> {
    let mut m = HashMap::new();
    if let Some(o) = v.as_object() {
        for x in o.values() {
            if let (Some(t), Some(c)) = (x["ticker"].as_str(), x["cik_str"].as_u64()) {
                m.insert(t.to_ascii_uppercase(), c);
            }
        }
    }
    m
}

struct Edgar {
    http: reqwest::Client,
    ua: String,
    tickers: Option<(String, HashMap<String, u64>)>,
}

impl Edgar {
    async fn get(&self, url: &str) -> Result<Value> {
        let r = self.http.get(url).header(reqwest::header::USER_AGENT, &self.ua).timeout(Duration::from_secs(20)).send().await?.error_for_status()?;
        // SEC allows 10 requests a second; stay well under.
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(r.json().await?)
    }

    async fn filings(&mut self, symbol: &str, since: &str, day: &str) -> Result<Vec<CatalystItem>> {
        if self.ua.trim().is_empty() || Market::of(symbol) != Market::Us {
            return Ok(vec![]);
        }
        if self.tickers.as_ref().map(|(d, _)| d != day).unwrap_or(true) {
            let v = self.get("https://www.sec.gov/files/company_tickers.json").await?;
            self.tickers = Some((day.to_string(), parse_tickers(&v)));
        }
        let t = crate::scanner::bare(symbol).replace('.', "-");
        let Some(cik) = self.tickers.as_ref().and_then(|(_, m)| m.get(&t.to_ascii_uppercase()).copied()) else { return Ok(vec![]) };
        let v = self.get(&format!("https://data.sec.gov/submissions/CIK{cik:010}.json")).await?;
        Ok(parse_filings(&v, since))
    }
}

// ───────────────────────────── the agent ─────────────────────────────

/// Symbols the analyst follows: the Day Trader's watch list, the Algo's symbols, your stocks
/// and today's stocks in play.
pub fn followed(cfg: &Config, now: i64) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let ip: Vec<String> = crate::scout::latest_for(&ny_day(now)).into_iter().map(|x| x.symbol).collect();
    for s in cfg.daytrade.watch.iter().chain(cfg.algo.symbols.iter()).chain(cfg.my_stocks().iter()).chain(ip.iter()) {
        let s = s.trim().to_ascii_uppercase();
        if !s.is_empty() && !crate::futures::is_future(&s) && !out.iter().any(|o| norm(o) == norm(&s)) {
            out.push(s);
        }
    }
    out.truncate(60);
    out
}

pub struct CatalystAgent {
    pub http: reqwest::Client,
    /// The current settings (read on every pass).
    pub cfg: Arc<dyn Fn() -> Config + Send + Sync>,
}

impl CatalystAgent {
    async fn items(&self, edgar: &mut Edgar, cfg: &Config, symbol: &str, extra: &[CatalystItem], now: i64) -> Vec<CatalystItem> {
        let since = (Market::Us.at(now).date_naive() - chrono::Duration::days(cfg.agents.edgar_days.max(1) as i64)).format("%Y-%m-%d").to_string();
        let mut out = match edgar.filings(symbol, &since, &ny_day(now)).await {
            Ok(v) => v,
            Err(e) => {
                crate::store::record("catalyst_error", "us", symbol, &json!({ "edgar": format!("{e:#}") }));
                vec![]
            }
        };
        let known: HashSet<String> = [crate::scanner::bare(symbol)].into_iter().collect();
        let (news, _) = crate::feeds::gather(&self.http, &cfg.news_sources, Some(symbol), &known).await;
        for n in news.iter().filter(|n| n.age_min() <= 24 * 60).take(10) {
            let id = if n.id.is_empty() { crate::llm_gateway::feature_hash(&json!(n.title)) } else { n.id.clone() };
            out.push(CatalystItem { id, source: "news".into(), title: n.title.clone(), ts: n.published, items: vec![] });
        }
        out.extend(extra.iter().cloned());
        let mut seen = HashSet::new();
        out.retain(|x| seen.insert(x.id.clone()));
        out.truncate(12);
        out
    }

    async fn tag(&self, edgar: &mut Edgar, cfg: &Config, symbol: &str, extra: &[CatalystItem], now: i64) -> CatalystTag {
        let items = self.items(edgar, cfg, symbol, extra, now).await;
        let g = if cfg.agents.catalyst_llm { crate::llm_gateway::global() } else { None };
        let classes = futures::future::join_all(items.iter().map(|it| {
            let g = g.clone();
            async move {
                // EDGAR filings with item numbers are classified by the numbers; the LLM reads
                // headlines (and filings without known items).
                let by_items = !it.items.is_empty() && it.items.iter().any(|i| edgar_item(i).is_some());
                match (&g, by_items) {
                    (Some(g), false) => match classify_llm(g, symbol, it).await {
                        Some(c) => (c, true),
                        None => (classify_keywords(it), false),
                    },
                    _ => (classify_keywords(it), false),
                }
            }
        }))
        .await;
        let rows: Vec<(CatalystItem, Classified, bool)> = items.into_iter().zip(classes).map(|(i, (c, l))| (i, c, l)).collect();
        aggregate(symbol, &rows, &ny_day(now), now)
    }
}

impl Agent for CatalystAgent {
    fn name(&self) -> &'static str {
        "catalyst"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut rx = bus.subscribe();
            let mut edgar = Edgar { http: self.http.clone(), ua: String::new(), tickers: None };
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_full = 0i64;
            let mut fresh: HashMap<String, Vec<CatalystItem>> = HashMap::new();
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    ev = rx.recv() => {
                        if let Ok(env) = ev {
                            if let (Event::Headline { title, url, .. }, Some(sym)) = (&env.event, &env.symbol) {
                                let id = if url.is_empty() { crate::llm_gateway::feature_hash(&json!(title)) } else { url.clone() };
                                fresh.entry(sym.clone()).or_default().push(CatalystItem { id, source: "news".into(), title: title.clone(), ts: env.ts, items: vec![] });
                            }
                        }
                        continue;
                    }
                }
                let cfg = (self.cfg)();
                if !cfg.agents.catalyst {
                    continue;
                }
                edgar.ua = cfg.agents.edgar_user_agent.clone();
                let ph = bus.phase(Market::Us);
                if !(ph == SessionPhase::Premarket || ph.regular()) {
                    continue;
                }
                let now = chrono::Utc::now().timestamp();
                let every = if ph == SessionPhase::Premarket { 600 } else { 900 };
                let syms: Vec<String> = if now - last_full >= every {
                    last_full = now;
                    followed(&cfg, now)
                } else {
                    fresh.keys().cloned().collect()
                };
                for sym in syms {
                    let extra = fresh.remove(&sym).unwrap_or_default();
                    let t = self.tag(&mut edgar, &cfg, &sym, &extra, now).await;
                    let changed = tag_for(&sym, now).map(|o| o.kind != t.kind || (o.quality - t.quality).abs() > 1e-6).unwrap_or(true);
                    if changed {
                        bus.emit("catalyst", Some(&sym), Event::CatalystTag { kind: t.kind.key().into(), quality: t.quality, source: t.source.clone(), headline: t.headline.clone() });
                    }
                    set_tag(t);
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str) -> CatalystItem {
        CatalystItem { id: title.into(), source: "news".into(), title: title.into(), ts: 0, items: vec![] }
    }

    #[test]
    fn kinds_serialise_as_the_plan_names() {
        assert_eq!(serde_json::to_value(CatalystKind::MAndA).unwrap(), "m_and_a");
        assert_eq!(serde_json::from_str::<CatalystKind>("\"offering_dilution\"").unwrap(), CatalystKind::OfferingDilution);
        assert!(serde_json::from_str::<CatalystKind>("\"moon\"").is_err());
    }

    #[test]
    fn keyword_fallback_and_8k_items() {
        assert_eq!(classify_keywords(&item("XYZ announces $200 million public offering of common stock")).kind, CatalystKind::OfferingDilution);
        let ed = CatalystItem { id: "0001".into(), source: "edgar".into(), title: "8-K".into(), ts: 0, items: vec!["2.02".into(), "9.01".into()] };
        let c = classify_keywords(&ed);
        assert_eq!((c.kind, c.quality), (CatalystKind::Other, 0.6));
        let only_exhibits = CatalystItem { items: vec!["9.01".into()], ..ed };
        assert_eq!(classify_keywords(&only_exhibits).kind, CatalystKind::None);
    }

    #[test]
    fn edgar_feeds_parse() {
        let v = json!({ "filings": { "recent": {
            "accessionNumber": ["0000320193-26-000101", "0000320193-26-000090", "0000320193-26-000050"],
            "filingDate": ["2026-12-18", "2026-12-17", "2026-11-01"],
            "form": ["8-K", "424B5", "8-K"],
            "items": ["2.02,9.01", "", "5.02"],
        }}});
        let f = parse_filings(&v, "2026-12-15");
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].id, "0000320193-26-000101");
        assert_eq!(f[0].items, vec!["2.02", "9.01"]);
        assert!(f[0].title.contains("Results of operations"));
        assert_eq!(classify_keywords(&f[1]).kind, CatalystKind::OfferingDilution);
        let t = parse_tickers(&json!({ "0": { "cik_str": 320193, "ticker": "AAPL", "title": "Apple Inc." } }));
        assert_eq!(t.get("AAPL"), Some(&320193));
    }

    #[test]
    fn aggregate_prefers_dilution_then_real_catalysts() {
        let rows = vec![
            (item("a"), Classified { kind: CatalystKind::Other, quality: 0.9 }, true),
            (item("b"), Classified { kind: CatalystKind::AnalystUp, quality: 0.5 }, true),
        ];
        let t = aggregate("AAPL", &rows, "2026-12-18", 1);
        assert_eq!((t.kind, t.headline.as_str(), t.source.as_str()), (CatalystKind::AnalystUp, "b", "llm"));
        let mut rows2 = rows.clone();
        rows2.push((item("c"), Classified { kind: CatalystKind::OfferingDilution, quality: 0.6 }, false));
        let t2 = aggregate("AAPL", &rows2, "2026-12-18", 1);
        assert_eq!((t2.kind, t2.source.as_str()), (CatalystKind::OfferingDilution, "mixed"));
        assert_eq!(aggregate("AAPL", &[], "d", 1).kind, CatalystKind::None);
    }

    #[test]
    fn gate_only_vetoes_or_shrinks() {
        let cfg = AgentsCfg::default();
        let tag = |kind, quality| CatalystTag { symbol: "X".into(), kind, quality, source: "llm".into(), headline: "h".into(), items: 1, day: "d".into(), ts: 0 };
        assert_eq!(gate(None, true, true, &cfg), Verdict::proceed(), "no tag = no input");
        let none = tag(CatalystKind::None, 0.0);
        let v = gate(Some(&none), true, true, &cfg);
        assert_eq!((v.veto, v.conviction), (false, 0.5));
        assert_eq!(gate(Some(&none), true, false, &cfg), Verdict::proceed(), "mean reversion needs no catalyst");
        assert!(gate(Some(&tag(CatalystKind::Other, 0.2)), false, true, &AgentsCfg { no_catalyst: "veto".into(), ..cfg.clone() }).veto);
        assert!(gate(Some(&tag(CatalystKind::Other, 0.2)), true, true, &AgentsCfg { no_catalyst: "off".into(), ..cfg.clone() }).changes_nothing());
        assert!(gate(Some(&tag(CatalystKind::Other, 0.5)), true, true, &cfg).changes_nothing(), "other with quality ≥ 0.3 counts");
        let dil = tag(CatalystKind::OfferingDilution, 0.7);
        assert!(gate(Some(&dil), true, false, &cfg).veto);
        assert!(!gate(Some(&dil), false, true, &cfg).veto, "shorts are not vetoed by dilution");
        let shrink_up = gate(Some(&none), true, true, &AgentsCfg { no_catalyst_conviction: 3.0, ..cfg });
        assert_eq!(shrink_up.conviction, 1.0, "a bad setting can't raise size");
    }

    #[test]
    fn tags_are_kept_for_the_new_york_day() {
        let now = 1_797_000_000; // a fixed instant
        set_tag(CatalystTag { symbol: "ZZTEST".into(), kind: CatalystKind::GuidanceUp, quality: 0.8, source: "llm".into(), headline: "h".into(), items: 1, day: ny_day(now), ts: now });
        assert_eq!(tag_for("zztest", now).unwrap().kind, CatalystKind::GuidanceUp);
        assert!(tag_for("ZZTEST", now + 3 * 86_400).is_none());
    }

    #[tokio::test]
    async fn llm_classification_is_strict() {
        use std::sync::atomic::AtomicUsize;
        let ag = AgentsCfg::default();
        let good = crate::llm_gateway::tests::mock("{\"kind\": \"guidance_up\", \"quality\": 0.8}", 0, Arc::new(AtomicUsize::new(0)), &ag);
        let c = classify_llm(&good, "AAPL", &item("Apple raises outlook")).await.unwrap();
        assert_eq!((c.kind, c.quality), (CatalystKind::GuidanceUp, 0.8));
        let bad = crate::llm_gateway::tests::mock("{\"kind\": \"guidance_up\", \"quality\": 7}", 0, Arc::new(AtomicUsize::new(0)), &ag);
        assert!(classify_llm(&bad, "AAPL", &item("x")).await.is_none());
        let junk = crate::llm_gateway::tests::mock("{\"kind\": \"to_the_moon\", \"quality\": 0.9}", 0, Arc::new(AtomicUsize::new(0)), &ag);
        assert!(classify_llm(&junk, "AAPL", &item("x")).await.is_none());
    }
}
