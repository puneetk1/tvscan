//! Journal & Post-mortem (plan section 2, agent 12): after the US close (Clock phase Post),
//! the day's trades graded in code, mistake tags, and a Markdown report in
//! `<data dir>/reports/YYYY-MM-DD.md`.
//!
//! Code computes every number: R, slippage in R where the fill is known, estimated
//! commissions, setup, regime, catalyst and time of day, from the Day Trader's and the Algo's
//! state and the `outcomes` table (graded pool proposals). Rule-based mistake tags come from
//! those numbers; the LLM (Batch priority, the larger model) may add tags from the same fixed
//! list and a short summary, reading only the numbers. A missing or bad LLM answer leaves the
//! code's report as it is. (The Day Trader itself writes each closed trade to the history as
//! a `day_trade` event, the live record the overnight kill rule reads, whether or not the
//! post-mortem runs.)

use crate::bus::{Agent, Bus, Event};
use crate::clock::SessionPhase;
use crate::config::Config;
use crate::llm_gateway::{CacheFor, LlmRequest, Priority, Tier};
use crate::market::Market;
use anyhow::Result;
use chrono::Timelike;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// One closed trade, graded in code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TradeStat {
    pub engine: String,
    pub symbol: String,
    pub setup: String,
    pub long: bool,
    pub qty: f64,
    /// The trigger price the engine meant to enter at (0 = unknown).
    pub planned: f64,
    /// Average entry fill.
    pub entry: f64,
    /// Initial stop (0 = unknown, as for the Algo).
    pub stop: f64,
    pub exit: f64,
    pub pnl: f64,
    /// Result in R (None without a stop).
    pub r: Option<f64>,
    /// Entry slippage in R, positive = worse than planned (None when unknown).
    pub slip_r: Option<f64>,
    /// Estimated commissions, both sides.
    pub commission: f64,
    pub regime: String,
    pub catalyst: String,
    /// "open", "morning", "midday", "afternoon", "power hour", "after hours".
    pub time_of_day: String,
    pub opened: i64,
    /// What the LLM agents said at entry.
    pub agent_note: String,
    pub reason: String,
}

/// R of a trade: (exit − entry) / (entry − stop), signed by side. None without a stop.
pub fn r_multiple(long: bool, entry: f64, stop: f64, exit: f64) -> Option<f64> {
    let risk = (entry - stop).abs();
    if !(risk > 0.0) || stop <= 0.0 {
        return None;
    }
    Some(if long { (exit - entry) / risk } else { (entry - exit) / risk })
}

/// Entry slippage in R: how much worse than planned the fill was (negative = better).
pub fn slippage_r(long: bool, planned: f64, fill: f64, stop: f64) -> Option<f64> {
    let risk = (planned - stop).abs();
    if planned <= 0.0 || fill <= 0.0 || stop <= 0.0 || !(risk > 0.0) {
        return None;
    }
    Some(if long { (fill - planned) / risk } else { (planned - fill) / risk })
}

/// Estimated commissions for the entry and the exit (IBKR fixed: $0.005 a share, $1 minimum
/// an order; ASX brokerage is in the market cost and counted 0 here).
pub fn commission(mk: Market, qty: f64, entry: f64, exit: f64) -> f64 {
    if mk != Market::Us || qty <= 0.0 {
        return 0.0;
    }
    let side = |px: f64| if px > 0.0 { (0.005 * qty).max(1.0) } else { 0.0 };
    side(entry) + side(exit)
}

/// Time-of-day bucket of a New York time.
pub fn time_of_day(t: i64) -> String {
    let d = Market::Us.at(t);
    let m = d.hour() * 60 + d.minute();
    match m {
        _ if m < 570 => "pre-market",
        570..=599 => "open",
        600..=689 => "morning",
        690..=809 => "midday",
        810..=899 => "afternoon",
        900..=959 => "power hour",
        _ => "after hours",
    }
    .into()
}

/// Rule-based mistake tags from the numbers.
pub fn rule_mistakes(t: &TradeStat) -> Vec<Mistake> {
    let mut v = vec![];
    if t.slip_r.is_some_and(|s| s > 0.25) {
        v.push(Mistake::ChasedEntry);
    }
    if t.r.is_some_and(|r| r < -1.25) {
        v.push(Mistake::HeldThroughStop);
    }
    let momentum = matches!(t.setup.as_str(), "orb" | "gap_go" | "vwap_pullback" | "orb_1h" | "donchian" | "supertrend" | "ema_trend");
    if momentum && matches!(t.catalyst.as_str(), "none" | "") {
        v.push(Mistake::NoCatalyst);
    }
    if momentum && t.regime == "stress" {
        v.push(Mistake::AgainstRegime);
    }
    v
}

/// The fixed list of mistake tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mistake {
    ChasedEntry,
    AgainstRegime,
    NoCatalyst,
    HeldThroughStop,
    EarlyExit,
    Oversized,
    Overtraded,
    LateEntry,
}

/// Totals of the day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DaySummary {
    pub trades: usize,
    pub wins: usize,
    pub total_r: f64,
    pub avg_r: f64,
    pub pnl: f64,
    pub commissions: f64,
    pub avg_slip_r: Option<f64>,
    /// Setup → (trades, total R).
    pub by_setup: BTreeMap<String, (usize, f64)>,
    /// Time of day → (trades, total R).
    pub by_time: BTreeMap<String, (usize, f64)>,
}

pub fn summarize(ts: &[TradeStat]) -> DaySummary {
    let mut s = DaySummary { trades: ts.len(), ..Default::default() };
    let mut slips = vec![];
    let mut rn = 0usize;
    for t in ts {
        s.pnl += t.pnl;
        s.commissions += t.commission;
        if t.pnl > 0.0 {
            s.wins += 1;
        }
        if let Some(r) = t.r {
            s.total_r += r;
            rn += 1;
            let e = s.by_setup.entry(t.setup.clone()).or_default();
            e.0 += 1;
            e.1 += r;
            let e = s.by_time.entry(t.time_of_day.clone()).or_default();
            e.0 += 1;
            e.1 += r;
        }
        if let Some(x) = t.slip_r {
            slips.push(x);
        }
    }
    s.avg_r = if rn > 0 { s.total_r / rn as f64 } else { 0.0 };
    s.avg_slip_r = (!slips.is_empty()).then(|| slips.iter().sum::<f64>() / slips.len() as f64);
    s
}

/// The day's closed trades from both engines' state.
pub fn gather(day: &crate::daytrade::DayState, algo: &crate::autotrade::AlgoState, ny_day: &str, regime: &str) -> Vec<TradeStat> {
    let mut out = vec![];
    for t in day.trades.iter().filter(|t| t.filled && !t.open && t.closed > 0) {
        let mk = Market::of(&t.symbol);
        let fill = if t.seen_entry_px > 0.0 { t.seen_entry_px } else { t.entry };
        let q = if t.seen_entry > 0.0 { t.seen_entry } else { t.qty };
        let r = if t.r != 0.0 { Some(t.r) } else { r_multiple(t.long, fill, t.stop, t.exit) };
        out.push(TradeStat {
            engine: "daytrader".into(),
            symbol: t.symbol.clone(),
            setup: t.setup.clone(),
            long: t.long,
            qty: q,
            planned: t.planned,
            entry: fill,
            stop: t.stop,
            exit: t.exit,
            pnl: t.pnl,
            r,
            slip_r: slippage_r(t.long, t.planned, fill, t.stop),
            commission: commission(mk, q, fill, t.exit),
            regime: regime.into(),
            catalyst: super::catalyst::tag_for(&t.symbol, t.opened).map(|c| c.kind.key().to_string()).unwrap_or_default(),
            time_of_day: time_of_day(t.opened),
            opened: t.opened,
            agent_note: t.agent_note.clone(),
            reason: t.reason.clone(),
        });
    }
    for t in algo.trades.iter().filter(|t| Market::Us.at(t.closed).format("%Y-%m-%d").to_string() == ny_day) {
        let mk = Market::of(&t.symbol);
        out.push(TradeStat {
            engine: "algo".into(),
            symbol: t.symbol.clone(),
            setup: t.strategy.clone(),
            long: t.long,
            qty: t.qty,
            entry: t.entry,
            exit: t.exit,
            pnl: t.pnl,
            commission: if t.venue == "Simulated" || t.venue.is_empty() { 0.0 } else { commission(mk, t.qty, t.entry, t.exit) },
            regime: regime.into(),
            catalyst: super::catalyst::tag_for(&t.symbol, t.opened).map(|c| c.kind.key().to_string()).unwrap_or_default(),
            time_of_day: time_of_day(t.opened),
            opened: t.opened,
            reason: t.reason.clone(),
            ..Default::default()
        });
    }
    out.sort_by_key(|t| t.opened);
    out
}

/// What the LLM may add: tags from the fixed list per trade index, and a summary.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmTags {
    pub trades: Vec<LlmTrade>,
    pub summary: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmTrade {
    pub i: usize,
    pub mistakes: Vec<Mistake>,
    pub note: String,
}

fn fmt_opt(x: Option<f64>, unit: &str) -> String {
    x.map(|v| format!("{v:+.2}{unit}")).unwrap_or_else(|| "—".into())
}

/// The Markdown report. `tags[i]` are trade i's mistake tags (rules plus LLM).
pub fn markdown(day: &str, ts: &[TradeStat], s: &DaySummary, tags: &[Vec<Mistake>], notes: &[String], summary: Option<&str>, graded: &[crate::store::OutcomeRow]) -> String {
    let mut m = format!("# Post-mortem {day}\n\n");
    m.push_str(&format!(
        "**{} trades**, {} won · total {:+.2}R (avg {:+.2}R) · P&L {:+.2} · est. commissions {:.2} · avg entry slippage {}\n\n",
        s.trades,
        s.wins,
        s.total_r,
        s.avg_r,
        s.pnl,
        s.commissions,
        fmt_opt(s.avg_slip_r, "R")
    ));
    if let Some(x) = summary.filter(|x| !x.trim().is_empty()) {
        m.push_str(&format!("> {}\n\n", x.trim().replace('\n', "\n> ")));
    }
    if !ts.is_empty() {
        m.push_str("| # | Engine | Symbol | Setup | Side | Qty | Entry | Exit | R | Slip R | Comm. | Time | Regime | Catalyst | Mistakes |\n");
        m.push_str("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n");
        for (i, t) in ts.iter().enumerate() {
            let mk: Vec<String> = tags.get(i).map(|v| v.iter().map(|x| serde_json::to_value(x).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()).collect()).unwrap_or_default();
            m.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {:.2} | {:.2} | {} | {} | {:.2} | {} | {} | {} | {} |\n",
                i + 1,
                t.engine,
                t.symbol,
                t.setup,
                if t.long { "long" } else { "short" },
                t.qty,
                t.entry,
                t.exit,
                fmt_opt(t.r, ""),
                fmt_opt(t.slip_r, ""),
                t.commission,
                t.time_of_day,
                t.regime,
                if t.catalyst.is_empty() { "—" } else { &t.catalyst },
                if mk.is_empty() { "—".to_string() } else { mk.join(", ") },
            ));
        }
        m.push('\n');
        for (i, t) in ts.iter().enumerate() {
            let note = notes.get(i).map(String::as_str).unwrap_or("");
            if !note.is_empty() || !t.agent_note.is_empty() {
                m.push_str(&format!("- **#{} {}**: {}{}\n", i + 1, t.symbol, note, if t.agent_note.is_empty() { String::new() } else { format!(" (agents at entry: {})", t.agent_note) }));
            }
        }
    }
    if !s.by_setup.is_empty() {
        m.push_str("\n## By setup\n\n");
        for (k, (n, r)) in &s.by_setup {
            m.push_str(&format!("- {k}: {n} trades, {r:+.2}R\n"));
        }
        m.push_str("\n## By time of day\n\n");
        for (k, (n, r)) in &s.by_time {
            m.push_str(&format!("- {k}: {n} trades, {r:+.2}R\n"));
        }
    }
    if !graded.is_empty() {
        let n = graded.len();
        let hits = graded.iter().filter(|o| o.hit).count();
        let r: f64 = graded.iter().map(|o| o.r).sum();
        m.push_str(&format!("\n## Agent pool proposals graded today\n\n{n} grades, {hits} hit, {r:+.2}R in all.\n"));
    }
    m.push_str("\n_Numbers computed by tvscan; mistake tags from rules and, where marked by the summary, an LLM reading only these numbers._\n");
    m
}

const SYSTEM: &str = "You review a day trader's closed trades. You get only numbers computed by the trading engine; do not \
invent any. For each trade index decide which mistakes apply, from this fixed list only: chased_entry, against_regime, \
no_catalyst, held_through_stop, early_exit, oversized, overtraded, late_entry. Answer with one JSON object and nothing \
else: {\"trades\": [{\"i\": index, \"mistakes\": [..], \"note\": \"one short sentence\"}], \"summary\": \"two or three \
sentences on the day's lessons\"}.";

/// Merge the LLM's tags into the rule tags (valid indices only, no duplicates).
pub fn merge_tags(rules: &mut [Vec<Mistake>], notes: &mut [String], llm: &LlmTags) {
    for t in &llm.trades {
        if let (Some(v), Some(n)) = (rules.get_mut(t.i), notes.get_mut(t.i)) {
            for m in &t.mistakes {
                if !v.contains(m) {
                    v.push(*m);
                }
            }
            *n = t.note.trim().chars().take(240).collect();
        }
    }
}

pub fn report_path(day: &str) -> Option<std::path::PathBuf> {
    Config::data_dir().map(|d| d.join("reports").join(format!("{day}.md")))
}

/// Write the day's report; returns its path and the summary line.
pub async fn post_mortem(cfg: &Config, day: &str, now: i64) -> Result<(std::path::PathBuf, String)> {
    let regime = crate::regime::current(Market::Us, now).label.key().to_string();
    let (ds, al) = tokio::task::spawn_blocking(|| (crate::daytrade::DayState::load(), crate::autotrade::AlgoState::load())).await?;
    let ts = gather(&ds, &al, day, &regime);
    let s = summarize(&ts);
    let mut tags: Vec<Vec<Mistake>> = ts.iter().map(rule_mistakes).collect();
    let mut notes = vec![String::new(); ts.len()];
    let mut llm_summary = None;
    if cfg.agents.postmortem_llm && !ts.is_empty() {
        if let Some(g) = crate::llm_gateway::global() {
            let feats = json!({ "day": day, "trades": ts.iter().enumerate().map(|(i, t)| json!({
                "i": i, "engine": t.engine, "setup": t.setup, "side": if t.long { "long" } else { "short" },
                "r": t.r, "slip_r": t.slip_r, "pnl": t.pnl, "commission": t.commission, "time_of_day": t.time_of_day,
                "regime": t.regime, "catalyst": t.catalyst, "exit_reason": t.reason, "rule_tags": tags[i],
            })).collect::<Vec<_>>(), "summary": s });
            let user = format!("Today's trades:\n```json\n{}\n```", serde_json::to_string_pretty(&feats)?);
            let req = LlmRequest { purpose: "postmortem".into(), symbol: String::new(), features: feats, system: SYSTEM.into(), user, priority: Priority::Batch, tier: Tier::Deep, cache: CacheFor::Hours(24.0), timeout: None };
            let n = ts.len();
            if let Some(l) = g.ask_json::<LlmTags>(&req, |l| l.trades.iter().all(|t| t.i < n)).await {
                merge_tags(&mut tags, &mut notes, &l);
                llm_summary = Some(l.summary);
            }
        }
    }
    let graded = crate::store::outcomes_since(now - 86_400);
    let md = markdown(day, &ts, &s, &tags, &notes, llm_summary.as_deref(), &graded);
    let path = report_path(day).ok_or_else(|| anyhow::anyhow!("no data folder"))?;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&path, md)?;
    let line = format!("{} trades, {:+.2}R, P&L {:+.2}", s.trades, s.total_r, s.pnl);
    Ok((path, line))
}

/// Writes the post-mortem once per New York day, in the US after-hours phase.
pub struct JournalAgent {
    pub cfg: Arc<dyn Fn() -> Config + Send + Sync>,
}

impl Agent for JournalAgent {
    fn name(&self) -> &'static str {
        "journal"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut done = String::new();
            loop {
                tick.tick().await;
                let cfg = (self.cfg)();
                if !cfg.agents.postmortem || bus.phase(Market::Us) != SessionPhase::Post {
                    continue;
                }
                let now = chrono::Utc::now().timestamp();
                let day = Market::Us.at(now).format("%Y-%m-%d").to_string();
                // Once a day, and not again after a restart.
                if done == day || report_path(&day).is_some_and(|p| p.exists()) {
                    done = day;
                    continue;
                }
                match post_mortem(&cfg, &day, now).await {
                    Ok((path, line)) => {
                        bus.emit("journal", None, Event::Report { name: format!("post-mortem {day}"), path: path.display().to_string(), summary: line });
                        done = day;
                    }
                    Err(e) => crate::store::record("journal_error", "us", "", &json!({ "error": format!("{e:#}") })),
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r_slippage_and_commissions() {
        assert_eq!(r_multiple(true, 100.0, 99.0, 102.0), Some(2.0));
        assert_eq!(r_multiple(false, 100.0, 101.0, 100.5), Some(-0.5));
        assert_eq!(r_multiple(true, 100.0, 0.0, 102.0), None);
        assert_eq!(slippage_r(true, 100.0, 100.25, 99.0), Some(0.25));
        assert_eq!(slippage_r(false, 100.0, 99.9, 101.0).map(|x| (x * 100.0).round() / 100.0), Some(0.1));
        assert_eq!(slippage_r(true, 0.0, 100.0, 99.0), None);
        assert_eq!(commission(Market::Us, 100.0, 50.0, 51.0), 2.0, "the $1 minimum each side");
        assert_eq!(commission(Market::Us, 1000.0, 50.0, 51.0), 10.0);
        assert_eq!(commission(Market::Asx, 1000.0, 50.0, 51.0), 0.0);
    }

    #[test]
    fn time_buckets_in_new_york() {
        use chrono::TimeZone;
        let at = |h, m| Market::Us.tz().with_ymd_and_hms(2026, 12, 17, h, m, 0).single().unwrap().timestamp();
        assert_eq!(time_of_day(at(9, 40)), "open");
        assert_eq!(time_of_day(at(10, 30)), "morning");
        assert_eq!(time_of_day(at(12, 0)), "midday");
        assert_eq!(time_of_day(at(15, 30)), "power hour");
        assert_eq!(time_of_day(at(16, 30)), "after hours");
    }

    fn stat(setup: &str, r: Option<f64>, slip: Option<f64>, pnl: f64, tod: &str) -> TradeStat {
        TradeStat { engine: "daytrader".into(), symbol: "X".into(), setup: setup.into(), long: true, r, slip_r: slip, pnl, commission: 2.0, time_of_day: tod.into(), regime: "trend".into(), catalyst: "none".into(), ..Default::default() }
    }

    #[test]
    fn summary_and_rule_tags() {
        let ts = vec![stat("orb", Some(2.0), Some(0.1), 200.0, "open"), stat("orb", Some(-1.5), Some(0.4), -150.0, "open"), stat("gap_fade", Some(-1.0), None, -100.0, "morning"), stat("ema_trend", None, None, 30.0, "midday")];
        let s = summarize(&ts);
        assert_eq!((s.trades, s.wins), (4, 2));
        assert!((s.total_r - -0.5).abs() < 1e-9 && (s.avg_r - -0.5 / 3.0).abs() < 1e-9);
        assert!((s.commissions - 8.0).abs() < 1e-9 && (s.pnl - -20.0).abs() < 1e-9);
        assert!((s.avg_slip_r.unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(s.by_setup["orb"], (2, 0.5));
        assert_eq!(s.by_time["open"].0, 2);
        let m = rule_mistakes(&ts[1]);
        assert!(m.contains(&Mistake::ChasedEntry) && m.contains(&Mistake::HeldThroughStop) && m.contains(&Mistake::NoCatalyst));
        assert!(rule_mistakes(&ts[2]).is_empty(), "a fade needs no catalyst");
        let mut tags: Vec<Vec<Mistake>> = ts.iter().map(rule_mistakes).collect();
        let mut notes = vec![String::new(); ts.len()];
        let l: LlmTags = crate::llm_gateway::parse_strict(r#"{"trades": [{"i": 0, "mistakes": ["early_exit"], "note": "left R on the table"}, {"i": 9, "mistakes": ["oversized"], "note": "bad index"}], "summary": "ok"}"#).unwrap();
        merge_tags(&mut tags, &mut notes, &l);
        assert_eq!(tags[0], vec![Mistake::NoCatalyst, Mistake::EarlyExit]);
        assert_eq!(notes[0], "left R on the table");
        assert!(crate::llm_gateway::parse_strict::<LlmTags>(r#"{"trades": [{"i": 0, "mistakes": ["bad_luck"], "note": ""}], "summary": ""}"#).is_none(), "tags outside the list are refused");
        let md = markdown("2026-12-18", &ts, &s, &tags, &notes, Some("ok"), &[]);
        assert!(md.starts_with("# Post-mortem 2026-12-18"));
        assert!(md.contains("| 1 | daytrader | X | orb | long |") && md.contains("no_catalyst, early_exit"));
        assert!(md.contains("- orb: 2 trades, +0.50R"));
    }
}
