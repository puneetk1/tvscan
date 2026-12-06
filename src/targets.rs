//! Today's targets: intraday BUY / SHORT / WATCH signals for the stocks most likely to move,
//! from the news and catalysts behind the move (earnings beats and misses, analyst calls,
//! regulators, debt and financing worries, deals, guidance), the pre-market or after-hours
//! move and volume. Picks are spread across sectors, not only tech, and can be added to
//! My stocks automatically before the open and again after the close.
//!
//! These are rule-based signals to look at, not advice: confirm on the chart before trading.

use crate::movers::{Headline, Mover, MoversReport};
use crate::sectors::{self, Category};
use crate::sentiment::Catalyst;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Bias {
    Long,
    Short,
    Watch,
}

impl Bias {
    pub fn label(&self) -> &'static str {
        match self {
            Bias::Long => "BUY signal",
            Bias::Short => "SHORT signal",
            Bias::Watch => "WATCH",
        }
    }
    pub fn short_label(&self) -> &'static str {
        match self {
            Bias::Long => "BUY",
            Bias::Short => "SHORT",
            Bias::Watch => "WATCH",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    pub ticker: String,
    pub symbol: String,
    pub name: String,
    pub sector: String,
    pub industry: String,
    pub bias: Bias,
    /// 0..100: how strong and how clear the signal is.
    pub strength: f64,
    pub catalyst: Catalyst,
    /// Plain reasons, most important first.
    pub reasons: Vec<String>,
    /// How to use it during the day.
    pub how: String,
    pub price: Option<f64>,
    /// The move the signal is based on (pre-market, after-hours, gap or today's change), in %.
    pub move_pct: Option<f64>,
    pub move_label: String,
    pub headline: Option<Headline>,
    /// One of the user's own stocks (not picked automatically).
    pub mine: bool,
}

impl Target {
    pub fn category(&self) -> Category {
        sectors::of_sector(&self.sector)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TargetsReport {
    pub generated: i64,
    /// "pre-market" or "after close"
    pub session: String,
    /// Signals for every stock looked at (My stocks included).
    pub all: Vec<Target>,
    /// The sector-balanced picks for today (not including your own stocks).
    pub picks: Vec<String>,
}

impl TargetsReport {
    pub fn get(&self, symbol: &str) -> Option<&Target> {
        let b = crate::scanner::bare(symbol);
        self.all.iter().find(|t| t.symbol == b)
    }
    pub fn picked(&self) -> Vec<&Target> {
        self.picks.iter().filter_map(|p| self.get(p)).collect()
    }
    fn path() -> Option<PathBuf> {
        crate::config::Config::data_dir().map(|d| d.join("targets.json"))
    }
    pub fn load() -> Option<Self> {
        serde_json::from_str(&std::fs::read_to_string(Self::path()?).ok()?).ok()
    }
    pub fn save(&self) -> Result<()> {
        if let Some(p) = Self::path() {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        }
        Ok(())
    }
}

pub struct Options {
    pub max_picks: usize,
    pub per_sector: usize,
    /// "pre-market" or "after close": which move to read.
    pub session: String,
    /// The user's own stocks (never picked, never removed).
    pub own: Vec<String>,
}

const BEAT: &[&str] = &["beat", "beats", "tops", "topped", "exceeds", "above estimates", "above expectations", "raises guidance", "raises outlook", "raises forecast", "raises full-year", "record revenue", "record quarter", "strong guidance"];
const MISS: &[&str] = &["miss", "misses", "missed", "below estimates", "below expectations", "falls short", "cuts guidance", "cuts outlook", "cuts forecast", "lowers guidance", "lowers outlook", "lowers forecast", "weak guidance", "weak outlook", "disappoint", "warns", "profit warning", "slashes"];

fn has_any(title: &str, words: &[&str]) -> bool {
    let t = format!(" {} ", title.to_lowercase());
    words.iter().any(|w| t.contains(&format!(" {w}")))
}

fn days_until(ts: Option<i64>) -> Option<f64> {
    ts.map(|t| (t - chrono::Utc::now().timestamp()) as f64 / 86_400.0)
}

/// The move a signal should read for this session, with its label.
fn session_move(m: &Mover, session: &str) -> (Option<f64>, String) {
    let r = &m.row;
    let nz = |v: Option<f64>| v.filter(|x| x.abs() >= 0.05);
    if session == "intraday" {
        if let Some(c) = nz(r.change_pct) {
            return (Some(c), "today".into());
        }
    }
    if session == "after close" {
        if let Some(p) = nz(r.postmarket_change_pct) {
            return (Some(p), "after hours".into());
        }
        if let Some(c) = nz(r.change_pct) {
            return (Some(c), "today".into());
        }
    }
    if let Some(p) = nz(r.premarket_change_pct) {
        return (Some(p), "pre-market".into());
    }
    if let Some(g) = nz(r.gap_pct) {
        return (Some(g), "gap".into());
    }
    (nz(r.change_pct), "today".into())
}

/// Turn one mover into a BUY / SHORT / WATCH signal with reasons.
pub fn assess(m: &Mover, session: &str) -> Target {
    let r = &m.row;
    let (mv, mv_label) = session_move(m, session);
    let mvv = mv.unwrap_or(0.0);
    let rv = r.rel_volume.unwrap_or(0.0);
    let fresh: Vec<&Headline> = m.headlines.iter().filter(|h| h.minutes_ago <= 24 * 60).collect();
    let mut reasons: Vec<String> = vec![];
    // Direction from the news, -1..+1, and the headline that best explains it.
    let mut news_dir = 0.0;
    let mut weight = 0.0;
    let mut key: Option<&Headline> = None;
    let mut key_score = 0.0;
    for h in &fresh {
        let mut d = h.tone;
        if h.catalyst == Catalyst::Earnings || h.catalyst == Catalyst::Guidance {
            if has_any(&h.title, MISS) {
                d = -1.0;
            } else if has_any(&h.title, BEAT) {
                d = 1.0;
            }
        }
        if h.catalyst == Catalyst::Debt && d >= 0.0 && !has_any(&h.title, &["upgrade", "upgraded", "repays", "pays down", "reduces debt", "cuts debt"]) {
            // Offerings, dilution, defaults and restructuring usually weigh on the shares.
            d = -0.6;
        }
        let w = h.catalyst.weight() * if h.minutes_ago <= 360 { 1.5 } else { 1.0 };
        news_dir += d * w;
        weight += w;
        let s = w * d.abs().max(0.2);
        if s > key_score {
            key_score = s;
            key = Some(h);
        }
    }
    let news_dir = if weight > 0.0 { news_dir / weight } else { 0.0 };
    let price_dir = (mvv / 3.0).clamp(-1.0, 1.0);
    let analyst_dir = m.analyst.as_ref().and_then(|a| a.mark).map(|mk| ((3.0 - mk) / 2.0).clamp(-1.0, 1.0)).unwrap_or(0.0);
    let has_news = !fresh.is_empty();
    let dir = if has_news { news_dir * 0.5 + price_dir * 0.4 + analyst_dir * 0.1 } else { price_dir * 0.85 + analyst_dir * 0.15 };

    // Earnings timing.
    let earn = days_until(r.earnings_ts);
    let reported = earn.map(|d| (-1.5..=0.0).contains(&d)).unwrap_or(false)
        || fresh.iter().any(|h| h.catalyst == Catalyst::Earnings && (has_any(&h.title, BEAT) || has_any(&h.title, MISS)));
    let upcoming = earn.filter(|d| *d > 0.0 && *d <= 1.6);

    // Reasons, by catalyst.
    let cat = m.primary;
    let quote = |h: &Headline| format!("“{}” ({})", crate::display::truncate(&h.title, 90), h.source);
    if reported {
        let miss = fresh.iter().any(|h| has_any(&h.title, MISS) && matches!(h.catalyst, Catalyst::Earnings | Catalyst::Guidance));
        let beat = fresh.iter().any(|h| has_any(&h.title, BEAT) && matches!(h.catalyst, Catalyst::Earnings | Catalyst::Guidance));
        let what = match (beat, miss) {
            (true, false) => "Earnings beat expectations",
            (false, true) => "Earnings missed expectations",
            (true, true) => "Mixed earnings (beat on one line, miss or weak outlook on another)",
            _ => "Just reported earnings",
        };
        reasons.push(match mv {
            Some(p) => format!("{what}: shares {p:+.1}% {mv_label}"),
            None => what.to_string(),
        });
    }
    if let Some(h) = key.filter(|h| h.catalyst != Catalyst::Earnings || !reported) {
        let why = match h.catalyst {
            Catalyst::Analyst => if h.tone < 0.0 { "Analyst downgrade / target cut" } else if h.tone > 0.0 { "Analyst upgrade / target raise" } else { "Analyst call" },
            Catalyst::Regulatory => if h.tone > 0.0 { "Regulator / approval news" } else { "Regulator or legal trouble" },
            Catalyst::Debt => "Debt or financing news (offering, dilution, credit, restructuring)",
            Catalyst::Deal => "Deal / M&A news",
            Catalyst::Guidance => if h.tone < 0.0 { "Outlook cut or warning" } else { "Outlook raised" },
            Catalyst::Earnings => "Earnings news",
            Catalyst::Product => "Contract / product news",
            Catalyst::Insider => "Insider or big-holder activity",
            Catalyst::Macro => "Macro news",
            Catalyst::Other => "In the news",
        };
        reasons.push(format!("{why}: {}", quote(h)));
    }
    if let Some(d) = upcoming {
        let when = crate::scanner::earnings_timing(r.earnings_time);
        let eps = r.eps_forecast.map(|e| format!(", EPS expected {e:.2}")).unwrap_or_default();
        reasons.push(format!("Earnings {} ({when}{eps}): a miss against expectations often sends shares sharply lower, a beat higher", if d < 0.6 { "today".to_string() } else { "tomorrow".into() }));
    }
    if !reported {
        if let Some(p) = mv.filter(|p| p.abs() >= 1.5) {
            reasons.push(format!("Moving {p:+.1}% {mv_label}"));
        }
    }
    if rv >= 1.5 {
        reasons.push(format!("Volume {rv:.1}x normal"));
    }
    if let Some(a) = &m.analyst {
        if let Some(u) = a.upside_pct() {
            reasons.push(format!("Analysts: {} (avg target {u:+.0}%)", a.label()));
        }
    }

    // Decide. A signal needs the news and the price to agree; otherwise watch.
    // The price has to confirm: at least 0.75% in the signal's direction with news behind it,
    // 3% on price and volume alone.
    let need = if has_news { 0.75 } else { 3.0 };
    let bias = if dir >= 0.25 && mvv >= need {
        Bias::Long
    } else if dir <= -0.25 && mvv <= -need {
        Bias::Short
    } else {
        Bias::Watch
    };
    if bias == Bias::Watch && upcoming.is_none() && !reasons.is_empty() {
        reasons.push(if dir.abs() >= 0.25 && mvv * dir >= 0.0 {
            "The price hasn't confirmed the news yet: wait for the open to pick a side".into()
        } else {
            "News and price don't agree yet: wait for the open to pick a side".into()
        });
    }
    let strength = (dir.abs() * 55.0 + cat.weight() * 20.0 + ((rv - 1.0).max(0.0) * 6.0).min(15.0) + (mvv.abs() * 2.0).min(10.0)).clamp(0.0, 100.0).round();
    let strength = if bias == Bias::Watch { (strength * 0.6).round() } else { strength };
    let how = match bias {
        Bias::Long => "Buy only if it holds above the opening-range high (first 5–15 min) or the pre-market high; stop under the range low; out by the close.",
        Bias::Short => "Short (or sell / avoid buying) only if it breaks below the opening-range low; stop above the range high; out by the close.",
        Bias::Watch if upcoming.is_some() => "Wait for the earnings number; trade the move after the report, not before it.",
        Bias::Watch => "No clear side yet: let the first 15 minutes decide, then follow the break.",
    }
    .to_string();
    if reasons.is_empty() {
        reasons.push("No catalyst found today".into());
    }
    Target {
        ticker: r.ticker.clone(),
        symbol: r.symbol.clone(),
        name: r.name.clone(),
        sector: r.sector.clone(),
        industry: r.industry.clone(),
        bias,
        strength,
        catalyst: if reported { Catalyst::Earnings } else { key.map(|h| h.catalyst).unwrap_or(cat) },
        reasons,
        how,
        price: r.close,
        move_pct: mv,
        move_label: mv_label,
        headline: key.cloned(),
        mine: m.mine,
    }
}

/// Pick up to `max` targets, at most `per_sector` from each category, strongest first:
/// BUY and SHORT signals before WATCH.
pub fn diversify(all: &[Target], own: &[String], max: usize, per_sector: usize) -> Vec<String> {
    let own: Vec<String> = own.iter().map(|t| crate::scanner::bare(t)).collect();
    let mut cands: Vec<&Target> = all.iter().filter(|t| !own.contains(&t.symbol) && t.strength >= 20.0).collect();
    cands.sort_by(|a, b| {
        let ka = (a.bias != Bias::Watch, a.strength);
        let kb = (b.bias != Bias::Watch, b.strength);
        kb.partial_cmp(&ka).unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut per: HashMap<Category, usize> = HashMap::new();
    let mut out = vec![];
    for t in cands {
        if out.len() >= max {
            break;
        }
        let n = per.entry(t.category()).or_default();
        if *n >= per_sector.max(1) {
            continue;
        }
        *n += 1;
        out.push(t.symbol.clone());
    }
    out
}

pub fn build(rep: &MoversReport, opt: &Options) -> TargetsReport {
    let all: Vec<Target> = rep.movers.iter().map(|m| assess(m, &opt.session)).collect();
    let picks = diversify(&all, &opt.own, opt.max_picks, opt.per_sector);
    TargetsReport { generated: chrono::Utc::now().timestamp(), session: opt.session.clone(), all, picks }
}

/// Scan the market (S&P 500 + NASDAQ-100 and My stocks), build today's signals and picks,
/// save them, and, when `apply` is set and auto-add is on, refresh My stocks in `cfg`
/// (the caller saves the config). Returns the report and the movers it was built from.
pub async fn run(sc: &crate::scanner::Scanner, cfg: &mut crate::config::Config, session: &str, apply: bool) -> Result<(TargetsReport, MoversReport)> {
    let t = cfg.targets.clone();
    let opt = crate::movers::Options { universe: cfg.daily.universe.clone(), max_results: (t.max_picks * 4).max(40), news_hours: 24, always: cfg.my_stocks() };
    let movers = crate::movers::scan(sc, &cfg.news_sources, &opt).await?;
    let auto_b: Vec<String> = t.auto.iter().map(|x| crate::scanner::bare(x)).collect();
    let own: Vec<String> = cfg
        .my_stocks()
        .into_iter()
        .filter(|w| crate::market::Market::of(w) == crate::market::Market::Us && !auto_b.contains(&crate::scanner::bare(w)))
        .collect();
    let rep = build(&movers, &Options { max_picks: t.max_picks, per_sector: t.per_sector, session: session.into(), own });
    rep.save()?;
    if apply && t.auto_add {
        let picks: Vec<Target> = rep.picked().into_iter().cloned().collect();
        let (wl, auto) = refresh_watchlist(&cfg.watchlist, &t.auto, &picks);
        cfg.watchlist = wl;
        cfg.targets.auto = auto;
    }
    Ok((rep, movers))
}

/// New watchlist after a refresh: your own stocks stay, yesterday's automatic picks that
/// are no longer targeted go, today's picks are added. Returns (watchlist, auto list).
pub fn refresh_watchlist(watchlist: &[String], auto: &[String], picks: &[Target]) -> (Vec<String>, Vec<String>) {
    let bare = crate::scanner::bare;
    let auto_b: Vec<String> = auto.iter().map(|t| bare(t)).collect();
    let mut list: Vec<String> = watchlist.iter().filter(|w| !auto_b.contains(&bare(w))).cloned().collect();
    let mut new_auto = vec![];
    for t in picks {
        if !list.iter().any(|w| bare(w) == t.symbol) {
            list.push(t.ticker.clone());
            new_auto.push(t.ticker.clone());
        }
    }
    (list, new_auto)
}

/// Which session is due now: "YYYY-MM-DD pre" / "YYYY-MM-DD post" for the latest weekday slot
/// at or before `now` (New York time), with its session name.
pub fn due_slot(now: chrono::DateTime<chrono_tz::Tz>, pre: (u32, u32), post: (u32, u32)) -> (String, &'static str) {
    use chrono::{Datelike, Duration, Timelike};
    let mins = now.hour() * 60 + now.minute();
    let mut day = now.date_naive();
    let weekday = |d: chrono::NaiveDate| !matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun);
    if weekday(day) {
        if mins >= post.0 * 60 + post.1 {
            return (format!("{day} post"), "after close");
        }
        if mins >= pre.0 * 60 + pre.1 {
            return (format!("{day} pre"), "pre-market");
        }
    }
    loop {
        day -= Duration::days(1);
        if weekday(day) {
            return (format!("{day} post"), "after close");
        }
    }
}

/// Session for a refresh made now: before 9:30 New York "pre-market", until 16:00
/// "intraday", after that and at weekends "after close".
pub fn session_now(now: chrono::DateTime<chrono_tz::Tz>) -> &'static str {
    use chrono::{Datelike, Timelike};
    if matches!(now.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
        return "after close";
    }
    match now.hour() * 60 + now.minute() {
        m if m < 9 * 60 + 30 => "pre-market",
        m if m < 16 * 60 => "intraday",
        _ => "after close",
    }
}

pub fn parse_hm(s: &str, default: (u32, u32)) -> (u32, u32) {
    s.split_once(':').and_then(|(h, m)| Some((h.trim().parse().ok()?, m.trim().parse().ok()?))).filter(|(h, m)| *h < 24 && *m < 60).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sentiment::Mood;

    fn mover(sym: &str, sector: &str, pre: f64, titles: &[&str]) -> Mover {
        let row: crate::scanner::Row = serde_json::from_value(serde_json::json!({
            "ticker": format!("NYSE:{sym}"), "symbol": sym, "name": sym, "close": 100.0, "change_pct": 0.0, "change_abs": null,
            "volume": null, "rel_volume": 2.5, "market_cap": null, "earnings_ts": null, "rsi": null, "sma50": null, "sma200": null,
            "high_52w": null, "low_52w": null, "gap_pct": null, "premarket_change_pct": pre, "sector": sector, "rating": null,
            "pe": null, "avg_volume": null, "atr": null, "ema20": null, "extra": []
        }))
        .unwrap();
        let headlines = titles
            .iter()
            .map(|t| Headline { title: t.to_string(), source: "Test".into(), url: String::new(), minutes_ago: 60, catalyst: crate::sentiment::classify(t), tone: crate::sentiment::tone(t) })
            .collect::<Vec<_>>();
        let primary = crate::sentiment::dominant(&headlines.iter().map(|h| h.catalyst).collect::<Vec<_>>()).unwrap_or(Catalyst::Other);
        Mover { row, score: 50.0, primary, catalysts: vec![], why: vec![], headlines, analyst: None, mood: Mood::default(), mine: false }
    }

    #[test]
    fn signals() {
        let miss = assess(&mover("AAA", "Retail Trade", -7.0, &["AAA Q3 earnings miss estimates, cuts guidance"]), "pre-market");
        assert_eq!(miss.bias, Bias::Short);
        assert!(miss.reasons[0].contains("missed"));
        let beat = assess(&mover("BBB", "Health Technology", 5.0, &["BBB earnings beat estimates and raises guidance"]), "pre-market");
        assert_eq!(beat.bias, Bias::Long);
        let reg = assess(&mover("CCC", "Finance", -3.0, &["DOJ opens probe into CCC lending practices"]), "pre-market");
        assert_eq!(reg.bias, Bias::Short);
        assert!(reg.reasons.iter().any(|r| r.contains("Regulator")));
        let debt = assess(&mover("DDD", "Energy Minerals", -4.0, &["DDD prices $300 million stock offering"]), "pre-market");
        assert_eq!(debt.bias, Bias::Short);
        // News says up, price says down: no side yet.
        let mixed = assess(&mover("EEE", "Utilities", -2.5, &["EEE upgraded to buy at Morgan Stanley"]), "pre-market");
        assert_eq!(mixed.bias, Bias::Watch);
    }

    #[test]
    fn spreads_sectors_and_keeps_own() {
        let ms = [
            mover("T1", "Electronic Technology", 6.0, &["T1 earnings beat estimates"]),
            mover("T2", "Technology Services", 6.0, &["T2 earnings beat estimates"]),
            mover("T3", "Electronic Technology", 6.0, &["T3 earnings beat estimates"]),
            mover("H1", "Health Technology", -6.0, &["H1 FDA rejects drug"]),
            mover("R1", "Retail Trade", -6.0, &["R1 earnings miss estimates"]),
        ];
        let all: Vec<Target> = ms.iter().map(|m| assess(m, "pre-market")).collect();
        let picks = diversify(&all, &["NASDAQ:R1".into()], 10, 2);
        assert_eq!(picks.iter().filter(|p| p.starts_with('T')).count(), 2);
        assert!(picks.contains(&"H1".to_string()));
        assert!(!picks.contains(&"R1".to_string()));

        let picked: Vec<Target> = all.iter().filter(|t| t.symbol == "H1").cloned().collect();
        let (wl, auto) = refresh_watchlist(&["NASDAQ:AAPL".into(), "NYSE:OLD".into()], &["NYSE:OLD".into()], &picked);
        assert_eq!(wl, vec!["NASDAQ:AAPL".to_string(), "NYSE:H1".to_string()]);
        assert_eq!(auto, vec!["NYSE:H1".to_string()]);
    }

    #[test]
    fn slots() {
        use chrono::TimeZone;
        let ny = chrono_tz::America::New_York;
        let at = |d: u32, h: u32, m: u32| ny.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap();
        // Mon 7 Dec 2026
        assert_eq!(due_slot(at(7, 9, 0), (8, 30), (16, 20)).0, "2026-12-07 pre");
        assert_eq!(due_slot(at(7, 17, 0), (8, 30), (16, 20)).0, "2026-12-07 post");
        assert_eq!(due_slot(at(7, 7, 0), (8, 30), (16, 20)).0, "2026-12-04 post");
        assert_eq!(due_slot(at(6, 12, 0), (8, 30), (16, 20)).0, "2026-12-04 post");
    }
}
