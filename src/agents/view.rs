//! Read-only snapshot of what the agents know, for the app's Agents tab: the regime per market,
//! the session clock and macro blackouts, the scout's stocks in play, today's catalyst tags, the
//! agents' recent verdicts, the risk state, research proposals and blocked strategies, the
//! daily reports and today's LLM spend.
//!
//! [`load`] reads files and the history database: call it off the UI thread. The only writes
//! here are [`decide`] and [`enable`], which do exactly what `tvscan proposals approve|reject|
//! enable` do. Nothing in this module places, changes or cancels an order.

use crate::calendar::{self, MacroEvent};
use crate::clock::{self, SessionPhase, StrategyKind};
use crate::market::Market;
use crate::regime::{self, Regime, RegimeLabel};
use crate::scout::InPlay;
use crate::store::{self, ResearchProposal};
use anyhow::Result;
use chrono::TimeZone;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The entry kinds the clock rules know, in display order.
pub const KINDS: [StrategyKind; 4] = [StrategyKind::Momentum, StrategyKind::MeanReversion, StrategyKind::LastHalfHour, StrategyKind::ExtendedHours];

/// Event kinds shown as "agent verdicts".
pub const VERDICT_KINDS: [&str; 4] = ["AgentVerdict", "StrategyBlocked", "AgentError", "Halt"];

/// One market's regime and clock.
#[derive(Debug, Clone)]
pub struct MarketView {
    pub market: Market,
    pub regime: Regime,
    /// The regime in plain words ("Stress: trades half size, no mean-reversion").
    pub plain: String,
    pub phase: SessionPhase,
    /// Whether each kind of entry may go out now (clock rules and macro blackouts).
    pub entries: Vec<(StrategyKind, bool)>,
    /// The shared daily halt for this market's session date, if any.
    pub halted: Option<String>,
}

/// One catalyst tag from today's history.
#[derive(Debug, Clone, PartialEq)]
pub struct TagRow {
    pub ts: i64,
    pub symbol: String,
    pub kind: String,
    pub quality: f64,
    /// "llm", "keywords" or "mixed".
    pub source: String,
    /// "8-K", "filing" or "headline": what the tag's item was.
    pub origin: &'static str,
    pub headline: String,
}

/// One agent verdict, block, error or halt.
#[derive(Debug, Clone, PartialEq)]
pub struct EventLine {
    pub ts: i64,
    pub kind: String,
    pub symbol: String,
    pub text: String,
    /// A veto, a block, an error or a halt (shown in red); a shrink is not.
    pub severe: bool,
}

/// Everything the Agents tab shows.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub at: i64,
    pub markets: Vec<MarketView>,
    pub next_macro: Option<MacroEvent>,
    pub blackout: Option<MacroEvent>,
    /// New York date of the in-play list.
    pub in_play_day: String,
    pub in_play: Vec<InPlay>,
    pub tags: Vec<TagRow>,
    pub events: Vec<EventLine>,
    pub kill: Option<crate::risk::KillState>,
    pub entries_today: usize,
    /// Both engines' P&L today by their own books, local currencies counted at par.
    pub day_pnl: Option<f64>,
    pub proposals: Vec<ResearchProposal>,
    /// (strategy, since, reason).
    pub blocked: Vec<(String, i64, String)>,
    /// `<data dir>/reports/*.md`, newest first.
    pub reports: Vec<PathBuf>,
    pub reports_dir: Option<PathBuf>,
    pub ai_spent: f64,
    pub ai_calls: u64,
    pub ai_budget: f64,
    /// (purpose, calls, US$) today, most spent first.
    pub ai_by_purpose: Vec<(String, u64, f64)>,
    /// What could not be read (the history database, mostly).
    pub problems: Vec<String>,
}

// ───────────────────────────── plain words ─────────────────────────────

/// A size multiplier in words: "full size", "half size", "60% size".
pub fn size_words(mult: f64) -> String {
    let m = regime::clamp_mult(mult);
    if m >= 0.995 {
        "full size".into()
    } else if (m - 0.5).abs() < 0.005 {
        "half size".into()
    } else if (m - 0.25).abs() < 0.005 {
        "quarter size".into()
    } else {
        format!("{:.0}% size", m * 100.0)
    }
}

/// The regime in one plain line: "Stress: trades half size, no mean-reversion".
pub fn regime_plain(mk: Market, r: &Regime) -> String {
    if r.at == 0 || r.label == RegimeLabel::Unknown {
        return if mk == Market::Us {
            "No fresh reading: full size, nothing blocked by the regime".into()
        } else {
            "No ASX reading (the regime reads the US tape): full size, nothing blocked".into()
        };
    }
    let key = r.label.key();
    let name = format!("{}{}", key[..1].to_uppercase(), &key[1..]);
    let mut parts = vec![format!("trades {}", size_words(r.size_mult))];
    if !r.momentum_ok {
        parts.push("no momentum / breakout entries".into());
    }
    if !r.mean_rev_ok {
        parts.push("no mean-reversion".into());
    }
    if r.momentum_ok && r.mean_rev_ok {
        parts.push("every entry kind allowed".into());
    }
    format!("{name}: {}", parts.join(", "))
}

pub fn kind_label(k: StrategyKind) -> &'static str {
    match k {
        StrategyKind::Momentum => "Momentum / breakouts",
        StrategyKind::MeanReversion => "Mean reversion",
        StrategyKind::LastHalfHour => "Last half hour",
        StrategyKind::ExtendedHours => "Extended hours",
    }
}

/// What the catalyst item was, from its headline: SEC filings are titled "8-K filed …" or
/// "424B5 filed …" by the analyst.
pub fn catalyst_origin(headline: &str) -> &'static str {
    let h = headline.trim_start();
    if h.starts_with("8-K") {
        "8-K"
    } else if h.starts_with("424B") || h.starts_with("S-1 ") || h.starts_with("S-3 ") {
        "filing"
    } else {
        "headline"
    }
}

/// "in 3d 4h", "in 2h 05m", "in 12m", "now".
pub fn until(secs: i64) -> String {
    if secs <= 0 {
        return "now".into();
    }
    let m = (secs + 59) / 60;
    if m >= 24 * 60 {
        format!("in {}d {}h", m / 1440, (m % 1440) / 60)
    } else if m >= 60 {
        format!("in {}h {:02}m", m / 60, m % 60)
    } else {
        format!("in {m}m")
    }
}

/// The next scheduled release at or after `now` (a release in progress counts until it passes).
pub fn next_macro(events: &[MacroEvent], now: i64) -> Option<MacroEvent> {
    events.iter().filter(|e| e.at >= now).min_by_key(|e| e.at).copied()
}

/// "US$1.23 of US$5.00 (25%)", or "no limit" for a budget of 0.
pub fn budget_line(spent: f64, budget: f64) -> String {
    if budget > 0.0 {
        format!("US${spent:.2} of US${budget:.2} ({:.0}%)", (spent / budget * 100.0).max(0.0))
    } else {
        format!("US${spent:.2} (no daily limit set)")
    }
}

/// The event inside a history row: the bus stores the whole envelope, other writers the bare
/// event.
fn body(v: &Value) -> &Value {
    v.get("event").filter(|e| e.is_object()).unwrap_or(v)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// One line for an AgentVerdict / StrategyBlocked / AgentError / Halt row: (text, severe).
pub fn event_text(kind: &str, data: &Value) -> (String, bool) {
    let e = body(data);
    let reason = |k: &str| {
        let r = s(e, k);
        if r.is_empty() { String::new() } else { format!(": {r}") }
    };
    match kind {
        "AgentVerdict" => {
            let what = format!("{}/{}", s(e, "engine"), s(e, "setup"));
            if e.get("veto").and_then(Value::as_bool).unwrap_or(false) {
                (format!("{what} skipped{}", reason("reason")), true)
            } else {
                let c = e.get("conviction").and_then(Value::as_f64).unwrap_or(1.0);
                (format!("{what} kept at {:.0}% size{}", crate::agents::clamp01(c) * 100.0, reason("reason")), false)
            }
        }
        "StrategyBlocked" => (format!("{} blocked{}", s(e, "strategy"), reason("reason")), true),
        "AgentError" => {
            let n = e.get("restarts").and_then(Value::as_u64).unwrap_or(0);
            let wait = e.get("retry_in_s").and_then(Value::as_u64).unwrap_or(0);
            (format!("agent {} failed{} (restart #{n} in {wait}s)", s(e, "agent"), reason("error")), true)
        }
        "Halt" => (format!("{} halted{}", if s(e, "engine").is_empty() { "trading" } else { s(e, "engine") }, reason("reason")), true),
        other => (format!("{other}: {e}"), false),
    }
}

/// Catalyst tag rows from (ts, symbol, data) history rows: the newest per symbol, newest first.
pub fn tag_rows(rows: &[(i64, String, Value)]) -> Vec<TagRow> {
    let mut out: Vec<TagRow> = vec![];
    for (ts, sym, data) in rows {
        let e = body(data);
        let symbol = if sym.is_empty() { data.get("symbol").and_then(Value::as_str).unwrap_or("").to_string() } else { sym.clone() };
        if symbol.is_empty() {
            continue;
        }
        let headline = s(e, "headline").to_string();
        let row = TagRow {
            ts: *ts,
            symbol,
            kind: s(e, "kind").to_string(),
            quality: e.get("quality").and_then(Value::as_f64).unwrap_or(0.0),
            source: s(e, "source").to_string(),
            origin: catalyst_origin(&headline),
            headline,
        };
        match out.iter_mut().find(|r| r.symbol == row.symbol) {
            Some(r) if r.ts <= row.ts => *r = row,
            Some(_) => {}
            None => out.push(row),
        }
    }
    out.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| a.symbol.cmp(&b.symbol)));
    out
}

/// The `*.md` files in `dir`, newest first (by name: the reports are named by date, then by
/// modification time).
pub fn report_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(String, std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("md")))
                .map(|p| {
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let mt = std::fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                    (name, mt, p)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    v.into_iter().map(|x| x.2).collect()
}

// ───────────────────────────── loading ─────────────────────────────

/// Unix seconds of midnight in `mk`'s time zone on its date at `now`.
fn market_midnight(mk: Market, now: i64) -> i64 {
    let d = mk.at(now).date_naive();
    d.and_hms_opt(0, 0, 0).and_then(|x| mk.tz().from_local_datetime(&x).earliest()).map(|x| x.timestamp()).unwrap_or(now - 86_400)
}

fn local_midnight() -> i64 {
    chrono::Local::now().date_naive().and_hms_opt(0, 0, 0).and_then(|d| d.and_local_timezone(chrono::Local).earliest()).map(|d| d.timestamp()).unwrap_or(0)
}

fn recent_events() -> Result<Vec<EventLine>> {
    store::with_conn(|c| {
        let mut st = c.prepare("SELECT ts, kind, symbol, data FROM events WHERE kind IN (?1, ?2, ?3, ?4) ORDER BY ts DESC, id DESC LIMIT 50")?;
        let rows = st.query_map(rusqlite::params![VERDICT_KINDS[0], VERDICT_KINDS[1], VERDICT_KINDS[2], VERDICT_KINDS[3]], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })?;
        let mut out = vec![];
        for r in rows {
            let (ts, kind, symbol, data) = r?;
            let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
            let (text, severe) = event_text(&kind, &v);
            out.push(EventLine { ts, kind, symbol, text, severe });
        }
        Ok(out)
    })
}

fn ai_by_purpose(since: i64) -> Result<Vec<(String, u64, f64)>> {
    store::with_conn(|c| {
        let mut st = c.prepare("SELECT purpose, COUNT(*), COALESCE(SUM(cost_usd), 0) FROM ai_calls WHERE ts >= ?1 AND cached = 0 GROUP BY purpose ORDER BY 3 DESC, 2 DESC")?;
        let rows = st.query_map(rusqlite::params![since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, f64>(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

/// Read everything the tab shows (blocking: files and the history database). `algo` is the
/// app's Algo state, for today's P&L; `ai_budget` the configured daily AI budget.
pub fn load(algo: Option<&crate::autotrade::AlgoState>, ai_budget: f64, now: i64) -> Snapshot {
    let mut snap = Snapshot { at: now, ai_budget, ..Default::default() };
    let ledger = crate::risk::RiskDay::load();
    for mk in Market::ALL {
        let r = regime::current(mk, now);
        snap.markets.push(MarketView {
            market: mk,
            plain: regime_plain(mk, &r),
            regime: r,
            phase: clock::phase_at(mk, now),
            entries: KINDS.iter().map(|k| (*k, clock::entries_allowed_at(mk, now, *k))).collect(),
            halted: ledger.halted_for(mk, now),
        });
    }
    snap.next_macro = next_macro(&calendar::events(), now);
    snap.blackout = calendar::blackout(now, calendar::BLACKOUT_S);

    snap.in_play_day = crate::risk::session_day(Market::Us, now);
    snap.in_play = crate::scout::latest_for(&snap.in_play_day);

    snap.tags = tag_rows(&store::events_of_kind("CatalystTag", market_midnight(Market::Us, now)));
    match recent_events() {
        Ok(v) => snap.events = v,
        Err(e) => snap.problems.push(format!("agent verdicts: {e:#}")),
    }

    snap.kill = crate::risk::killed();
    snap.entries_today = ledger.entries_today(now);
    if let Some(a) = algo {
        let day = crate::daytrade::DayState::load();
        snap.day_pnl = Some(crate::risk::engines_day_pnl(a, &day, now, |x, _| x));
    }

    // The latest 200: the table only grows.
    match store::with_conn(|c| Ok(store::research_recent_at(c, 200)?)) {
        Ok(v) => snap.proposals = v,
        Err(e) => snap.problems.push(format!("research proposals: {e:#}")),
    }
    snap.blocked = store::blocked_strategies();

    snap.reports_dir = crate::config::Config::data_dir().map(|d| d.join("reports"));
    if let Some(d) = &snap.reports_dir {
        snap.reports = report_files(d);
    }

    let (spent, calls) = store::ai_spend_today();
    snap.ai_spent = spent;
    snap.ai_calls = calls;
    match ai_by_purpose(local_midnight()) {
        Ok(v) => snap.ai_by_purpose = v,
        Err(e) => snap.problems.push(format!("AI calls: {e:#}")),
    }
    snap
}

// ───────────────────────────── the two writes ─────────────────────────────

/// Approve or reject a pending research proposal, as `tvscan proposals approve|reject <id>`:
/// only its status changes. The message says what to change in the config on an approval.
pub fn decide(id: i64, approve: bool) -> Result<String> {
    let status = if approve { "approved" } else { "rejected" };
    match store::with_conn(|c| Ok(store::research_decide_at(c, id, status)?))? {
        Some(p) if approve => Ok(format!("Proposal #{id} marked approved. tvscan does not change your settings; make this change yourself in config.toml (or Settings):  {}", p.change)),
        Some(_) => Ok(format!("Proposal #{id} rejected.")),
        None => anyhow::bail!("no pending proposal #{id}"),
    }
}

/// Lift a kill-rule block, as `tvscan proposals enable <strategy>`, and reload the in-memory
/// set so this app takes entries of it at once.
pub fn enable(strategy: &str) -> Result<String> {
    let was = store::with_conn(|c| Ok(store::unblock_strategy_at(c, strategy)?))?;
    super::validation::refresh_blocks();
    Ok(if was {
        format!("{strategy} may take new entries again. The kill rule now judges only its trades from here on.")
    } else {
        format!("{strategy} was not blocked.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reg(label: RegimeLabel, mult: f64, mo: bool, mr: bool) -> Regime {
        Regime { label, size_mult: mult, momentum_ok: mo, mean_rev_ok: mr, reasons: vec![], at: 1 }
    }

    #[test]
    fn regime_in_plain_words() {
        assert_eq!(regime_plain(Market::Us, &reg(RegimeLabel::Stress, 0.5, true, false)), "Stress: trades half size, no mean-reversion");
        assert_eq!(regime_plain(Market::Us, &reg(RegimeLabel::Trend, 1.0, true, true)), "Trend: trades full size, every entry kind allowed");
        assert_eq!(regime_plain(Market::Us, &reg(RegimeLabel::Chop, 0.75, false, true)), "Chop: trades 75% size, no momentum / breakout entries");
        assert!(regime_plain(Market::Us, &Regime::default()).starts_with("No fresh reading"));
        assert!(regime_plain(Market::Asx, &Regime::default()).starts_with("No ASX reading"));
        assert_eq!(size_words(f64::NAN), "full size");
        assert_eq!(size_words(0.25), "quarter size");
        assert_eq!(size_words(3.0), "full size", "never above 1");
    }

    #[test]
    fn catalyst_origin_from_the_headline() {
        assert_eq!(catalyst_origin("8-K filed 2026-12-18: 2.02 Results of operations (earnings)"), "8-K");
        assert_eq!(catalyst_origin("8-K/A filed 2026-12-18: 5.02"), "8-K");
        assert_eq!(catalyst_origin("424B5 filed 2026-12-18: prospectus (securities offering)"), "filing");
        assert_eq!(catalyst_origin("Acme beats on revenue, raises guidance"), "headline");
    }

    #[test]
    fn countdowns_and_budget() {
        assert_eq!(until(0), "now");
        assert_eq!(until(61), "in 2m");
        assert_eq!(until(2 * 3600 + 5 * 60), "in 2h 05m");
        assert_eq!(until(3 * 86_400 + 4 * 3600), "in 3d 4h");
        assert_eq!(budget_line(1.25, 5.0), "US$1.25 of US$5.00 (25%)");
        assert_eq!(budget_line(0.4, 0.0), "US$0.40 (no daily limit set)");
    }

    #[test]
    fn next_macro_event() {
        let ev = calendar::events();
        let first = ev[0];
        assert_eq!(next_macro(&ev, first.at - 10).map(|e| e.at), Some(first.at));
        assert_eq!(next_macro(&ev, first.at).map(|e| e.at), Some(first.at), "a release counts until it passes");
        assert!(next_macro(&ev, first.at + 1).map(|e| e.at > first.at).unwrap_or(true));
        assert_eq!(next_macro(&ev, i64::MAX), None);
    }

    #[test]
    fn verdict_lines() {
        let env = |e: Value| json!({ "ts": 1, "producer": "x", "symbol": "AAPL", "corr": "c", "event": e });
        let (t, sev) = event_text("AgentVerdict", &env(json!({"type": "AgentVerdict", "engine": "algo", "setup": "orb_1h", "veto": false, "conviction": 0.5, "reason": "no catalyst"})));
        assert_eq!((t.as_str(), sev), ("algo/orb_1h kept at 50% size: no catalyst", false));
        let (t, sev) = event_text("AgentVerdict", &env(json!({"engine": "daytrader", "setup": "orb", "veto": true, "conviction": 0.0, "reason": "offering"})));
        assert_eq!((t.as_str(), sev), ("daytrader/orb skipped: offering", true));
        assert_eq!(event_text("StrategyBlocked", &json!({"strategy": "algo:orb_1h", "reason": "drawdown"})).0, "algo:orb_1h blocked: drawdown");
        assert_eq!(event_text("AgentError", &env(json!({"agent": "scout", "error": "timeout", "restarts": 2, "retry_in_s": 4}))).0, "agent scout failed: timeout (restart #2 in 4s)");
        assert_eq!(event_text("Halt", &env(json!({"engine": "algo", "reason": "daily loss"}))).0, "algo halted: daily loss");
    }

    #[test]
    fn newest_tag_per_symbol_newest_first() {
        let tag = |k: &str, h: &str| json!({ "event": { "type": "CatalystTag", "kind": k, "quality": 0.7, "source": "llm", "headline": h } });
        let rows = vec![
            (10, "AAA".to_string(), tag("other", "old")),
            (20, "BBB".to_string(), tag("m_and_a", "8-K filed 2026-12-20: 1.01")),
            (30, "AAA".to_string(), tag("earnings_beat", "Beat")),
            (5, String::new(), tag("other", "no symbol")),
        ];
        let t = tag_rows(&rows);
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].symbol.as_str(), t[0].kind.as_str(), t[0].origin), ("AAA", "earnings_beat", "headline"));
        assert_eq!((t[1].symbol.as_str(), t[1].origin), ("BBB", "8-K"));
    }

    #[test]
    fn reports_newest_first() {
        let dir = std::env::temp_dir().join(format!("tvscan-view-reports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["2026-12-18.md", "2026-12-19.md", "notes.txt", "2026-12-17.MD"] {
            std::fs::write(dir.join(n), "x").unwrap();
        }
        let names: Vec<String> = report_files(&dir).iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, vec!["2026-12-19.md", "2026-12-18.md", "2026-12-17.MD"]);
        assert!(report_files(&dir.join("missing")).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
