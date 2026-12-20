//! Research / Validation (plan section 2): overnight, code computes each strategy's rolling
//! live (out-of-sample) record and checks the live kill rule:
//!
//! * live drawdown above `kill_dd_mult` (1.5) × the backtest's worst drawdown, or
//! * expectancy over the last `kill_window` (50) live trades below zero.
//!
//! A Day Trader setup or Algo strategy that breaches it is **blocked for new entries** (the
//! `strategy_blocks` table) until you re-enable it with `tvscan proposals enable <strategy>`;
//! nothing ever re-enables one by itself. Every finding becomes a PROPOSAL in
//! `research_proposals` with status "pending" (an LLM may draft its rationale from the
//! numbers). Nothing changes the config: `tvscan proposals approve <id>` only marks it approved
//! and prints the change for you to make.
//!
//! Live records: `day_trade` events (written by the post-mortem, in R), `algo_trade` events (in
//! % of the position, the Algo books no stop), Quant Lab's graded plans (quant memory, in R)
//! and the agent pool's graded proposals (`outcomes`, in R). Backtest worst drawdowns: the Day
//! Trader's daily backtest gate and Quant Lab's equity curves in quant.json.

use crate::bus::{Agent, Bus, Event};
use crate::clock::SessionPhase;
use crate::config::{AgentsCfg, Config};
use crate::llm_gateway::{CacheFor, LlmRequest, Priority};
use crate::market::Market;
use crate::store::ResearchProposal;
use anyhow::Result;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Worst peak-to-trough fall of the running sum of `xs` (≥ 0).
pub fn max_drawdown(xs: &[f64]) -> f64 {
    let (mut cum, mut peak, mut dd) = (0.0f64, 0.0f64, 0.0f64);
    for x in xs {
        cum += x;
        peak = peak.max(cum);
        dd = dd.max(peak - cum);
    }
    dd
}

/// Worst drawdown of an equity curve (levels, not changes).
pub fn curve_drawdown(eq: &[f64]) -> f64 {
    let mut peak = f64::MIN;
    let mut dd = 0.0f64;
    for &e in eq {
        peak = peak.max(e);
        dd = dd.max(peak - e);
    }
    dd
}

/// Mean of the last `window` values; None with fewer.
pub fn rolling_expectancy(xs: &[f64], window: usize) -> Option<f64> {
    let w = window.max(1);
    (xs.len() >= w).then(|| xs[xs.len() - w..].iter().sum::<f64>() / w as f64)
}

/// One strategy's live record against its backtest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    /// "daytrader:orb", "algo:orb_1h", "quant:orb", "pool:10d".
    pub strategy: String,
    /// "R" or "%".
    pub unit: String,
    pub n: usize,
    pub mean: f64,
    pub rolling_exp: Option<f64>,
    pub live_max_dd: f64,
    pub bt_max_dd: Option<f64>,
    pub bt_exp: Option<f64>,
    /// Why the kill rule fires (empty = it doesn't).
    pub breaches: Vec<String>,
    /// Live lags the backtest: at least 20 trades and the last 20 average under half the
    /// backtest's expectancy.
    pub lagging: bool,
}

pub fn evaluate(strategy: &str, unit: &str, xs: &[f64], bt_max_dd: Option<f64>, bt_exp: Option<f64>, cfg: &AgentsCfg) -> Health {
    let n = xs.len();
    let mean = if n > 0 { xs.iter().sum::<f64>() / n as f64 } else { 0.0 };
    let dd = max_drawdown(xs);
    let roll = rolling_expectancy(xs, cfg.kill_window);
    let mut breaches = vec![];
    if let Some(bt) = bt_max_dd.filter(|b| *b > 0.0) {
        let lim = cfg.kill_dd_mult.max(1.0) * bt;
        if dd > lim {
            breaches.push(format!("live drawdown {dd:.2}{unit} is over {:.1}× the backtest's worst {bt:.2}{unit}", cfg.kill_dd_mult.max(1.0)));
        }
    }
    if let Some(e) = roll.filter(|e| *e < 0.0) {
        breaches.push(format!("expectancy over the last {} live trades is {e:+.3}{unit}", cfg.kill_window.max(1)));
    }
    let lagging = breaches.is_empty() && matches!((rolling_expectancy(xs, 20), bt_exp), (Some(r), Some(b)) if b > 0.0 && r < 0.5 * b);
    Health { strategy: strategy.into(), unit: unit.into(), n, mean, rolling_exp: roll, live_max_dd: dd, bt_max_dd, bt_exp, breaches, lagging }
}

/// Can the strategy be blocked by the kill rule (it is one the engines trade)?
pub fn blockable(strategy: &str) -> bool {
    strategy.starts_with("daytrader:") || strategy.starts_with("algo:")
}

/// The config change a finding suggests, as text for you to apply.
pub fn change_for(h: &Health, cfg: &Config) -> (String, String) {
    let (eng, key) = h.strategy.split_once(':').unwrap_or((h.strategy.as_str(), ""));
    if !h.breaches.is_empty() {
        let change = match eng {
            "daytrader" => format!("[daytrade] setups: remove \"{key}\""),
            "algo" => format!("[algo] strategies: remove \"{key}\""),
            "quant" => format!("[quant] selected: remove \"{key}\""),
            _ => format!("[pool] threshold: raise from {:.2}", cfg.pool.threshold),
        };
        return ("kill_rule".into(), change);
    }
    let change = match eng {
        "daytrader" => format!("[daytrade] risk_pct: {} -> {} while {key} lags its backtest", cfg.daytrade.risk_pct, cfg.daytrade.risk_pct / 2.0),
        "algo" => format!("[algo] risk_pct: {} -> {} while {key} lags its backtest", cfg.algo.risk_pct, cfg.algo.risk_pct / 2.0),
        _ => format!("review {}: live expectancy under half the backtest's", h.strategy),
    };
    ("parameter".into(), change)
}

/// The code's own rationale (used when the LLM is off or has no usable answer).
pub fn code_rationale(h: &Health) -> String {
    let mut s = format!("{} live trades, mean {:+.3}{u}, worst drawdown {:.2}{u}", h.n, h.mean, h.live_max_dd, u = h.unit);
    if let Some(b) = h.bt_max_dd {
        s.push_str(&format!(" (backtest worst {b:.2}{})", h.unit));
    }
    if let Some(e) = h.bt_exp {
        s.push_str(&format!(", backtest expectancy {e:+.3}{}", h.unit));
    }
    s.push_str(". ");
    if h.breaches.is_empty() {
        s.push_str("Live results lag the backtest.");
    } else {
        s.push_str(&h.breaches.join("; "));
        s.push('.');
    }
    s
}

// ───────────────────────────── blocked strategies (in memory) ─────────────────────────────

/// The blocked strategies and why, kept in memory so the entry path never reads the database.
/// Loaded once (at app start, or lazily on the first check), then refreshed by the research
/// agent after it blocks one and on each of its ticks (so a `tvscan proposals enable` from the
/// command line reaches a running app within minutes).
static BLOCKS: std::sync::RwLock<Option<std::collections::HashMap<String, String>>> = std::sync::RwLock::new(None);

/// Replace the in-memory set.
pub fn set_blocks(rows: impl IntoIterator<Item = (String, String)>) {
    *BLOCKS.write().unwrap_or_else(|e| e.into_inner()) = Some(rows.into_iter().collect());
}

/// Re-read the blocked set from the history (blocking: call off the async threads).
pub fn refresh_blocks() {
    set_blocks(crate::store::blocked_strategies().into_iter().map(|(k, _, r)| (k, r)));
}

/// Is the strategy blocked for new entries? The reason, when it is.
pub fn blocked(strategy: &str) -> Option<String> {
    if BLOCKS.read().unwrap_or_else(|e| e.into_inner()).is_none() {
        refresh_blocks();
    }
    BLOCKS.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(strategy).cloned())
}

// ───────────────────────────── gathering ─────────────────────────────

/// One live record: (unix seconds, result).
pub type Series = Vec<(i64, f64)>;

/// Every live record by strategy (oldest first) with its unit, from the history.
pub fn live_series() -> BTreeMap<String, (String, Series)> {
    let mut m: BTreeMap<String, (String, Series)> = BTreeMap::new();
    let since = chrono::Utc::now().timestamp() - 2 * 365 * 86_400;
    for (ts, _, d) in crate::store::events_of_kind("day_trade", since) {
        if let (Some(s), Some(r)) = (d["setup"].as_str(), d["r"].as_f64()) {
            m.entry(format!("daytrader:{s}")).or_insert_with(|| ("R".into(), vec![])).1.push((ts, r));
        }
    }
    for (ts, _, d) in crate::store::events_of_kind("algo_trade", since) {
        if let (Some(s), Some(p)) = (d["strategy"].as_str(), d["pnl_pct"].as_f64()) {
            m.entry(format!("algo:{s}")).or_insert_with(|| ("%".into(), vec![])).1.push((ts, p));
        }
    }
    for mk in Market::ALL {
        for c in crate::quant::Memory::load_for(mk).calls.iter().filter(|c| c.done) {
            if let Some(r) = c.r {
                let ts = chrono::NaiveDate::parse_from_str(c.date.get(c.date.len().saturating_sub(10)..).unwrap_or(""), "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(21, 0, 0)).map(|d| d.and_utc().timestamp()).unwrap_or(0);
                m.entry(format!("quant:{}", c.strat.key())).or_insert_with(|| ("R".into(), vec![])).1.push((ts, r));
            }
        }
    }
    for o in crate::store::outcomes_since(since) {
        m.entry(format!("pool:{}", o.horizon)).or_insert_with(|| ("R".into(), vec![])).1.push((o.graded_ts, o.r));
    }
    m
}

/// The results the kill rule judges: only those after the strategy was last re-enabled by hand,
/// so a strategy you re-enabled starts a fresh record instead of being blocked again at once.
pub fn since_enable(xs: &[(i64, f64)], enabled_at: Option<i64>) -> Vec<f64> {
    xs.iter().filter(|(t, _)| enabled_at.is_none_or(|e| *t > e)).map(|(_, x)| *x).collect()
}

/// Backtest worst drawdown and expectancy by strategy: the Day Trader's gate and Quant Lab.
pub fn backtests() -> BTreeMap<String, (Option<f64>, Option<f64>)> {
    let mut m = BTreeMap::new();
    for b in crate::daytrade::DayState::load().backtest {
        m.insert(format!("daytrader:{}", b.setup), (Some(b.max_dd_r), Some(b.exp_r)));
    }
    if let Some(q) = crate::quant::QuantReport::load() {
        let mut by: BTreeMap<String, (f64, f64, usize)> = BTreeMap::new();
        for f in q.stocks.iter().flat_map(|a| a.findings.iter()) {
            let e = by.entry(format!("quant:{}", f.strat.key())).or_insert((0.0, 0.0, 0));
            e.0 = e.0.max(curve_drawdown(&f.equity));
            e.1 += f.oos.sum_r;
            e.2 += f.oos.n;
        }
        for (k, (dd, sr, n)) in by {
            m.insert(k, ((dd > 0.0).then_some(dd), (n > 0).then(|| sr / n as f64)));
        }
    }
    m
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rationale {
    rationale: String,
}

const SYSTEM: &str = "You draft the rationale for a proposed trading-strategy setting change. Use only the numbers given, \
never invent any, and do not recommend anything beyond the proposed change. Answer with one JSON object and nothing \
else: {\"rationale\": \"two or three plain sentences\"}.";

/// One overnight pass: evaluate, block breaching strategies, save proposals. Returns the
/// healths that produced a proposal.
pub async fn run_once(bus: &Bus, cfg: &Config) -> Vec<Health> {
    let (series, bts, enables) = match tokio::task::spawn_blocking(|| (live_series(), backtests(), crate::store::strategy_enables())).await {
        Ok(x) => x,
        Err(_) => return vec![],
    };
    let g = crate::llm_gateway::global();
    let mut out = vec![];
    for (k, (unit, all)) in series {
        let xs = since_enable(&all, enables.get(&k).copied());
        let (bdd, bexp) = bts.get(&k).copied().unwrap_or((None, None));
        let h = evaluate(&k, &unit, &xs, bdd, bexp, &cfg.agents);
        if h.breaches.is_empty() && !h.lagging {
            continue;
        }
        if !h.breaches.is_empty() && blockable(&k) {
            let (key, why) = (k.clone(), h.breaches.join("; "));
            if tokio::task::spawn_blocking(move || crate::store::block_strategy(&key, &why)).await.unwrap_or(false) {
                bus.emit("research", None, Event::StrategyBlocked { strategy: k.clone(), reason: h.breaches.join("; ") });
            }
            let _ = tokio::task::spawn_blocking(refresh_blocks).await;
        }
        let (kind, change) = change_for(&h, cfg);
        let mut rationale = code_rationale(&h);
        if let Some(g) = &g {
            let feats = json!({ "health": h, "change": change });
            let user = format!("Proposed change: {change}\nNumbers:\n```json\n{}\n```", serde_json::to_string_pretty(&h).unwrap_or_default());
            let req = LlmRequest { priority: Priority::Batch, cache: CacheFor::Hours(24.0), ..LlmRequest::tag("research", &k, feats, SYSTEM, user) };
            if let Some(r) = g.ask_json::<Rationale>(&req, |r| !r.rationale.trim().is_empty()).await {
                rationale = format!("{rationale}\n\nLLM draft: {}", r.rationale.trim());
            }
        }
        crate::store::insert_research(&ResearchProposal {
            id: 0,
            ts: chrono::Utc::now().timestamp(),
            strategy: k.clone(),
            kind,
            change,
            stats: serde_json::to_value(&h).unwrap_or_default(),
            rationale,
            status: "pending".into(),
            decided: 0,
        });
        out.push(h);
    }
    out
}

/// Runs [`run_once`] once a night, in the US overnight phase.
pub struct ResearchAgent {
    pub cfg: Arc<dyn Fn() -> Config + Send + Sync>,
}

impl Agent for ResearchAgent {
    fn name(&self) -> &'static str {
        "research"
    }

    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(300));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut done = String::new();
            loop {
                tick.tick().await;
                // Pick up blocks lifted from the command line.
                let _ = tokio::task::spawn_blocking(refresh_blocks).await;
                let cfg = (self.cfg)();
                if !cfg.agents.research || !matches!(bus.phase(Market::Us), SessionPhase::Overnight | SessionPhase::Closed) {
                    continue;
                }
                // One pass per night: the night is named by the New York date 8 hours earlier.
                let now = chrono::Utc::now().timestamp();
                let night = Market::Us.at(now - 8 * 3600).format("%Y-%m-%d").to_string();
                if done == night {
                    continue;
                }
                run_once(&bus, &cfg).await;
                done = night;
            }
        })
    }
}

// ───────────────────────────── the CLI ─────────────────────────────

/// `tvscan proposals ...`: list, approve, reject, enable, blocked. Approving only marks a
/// proposal and prints the change; nothing edits the config.
pub fn cli(action: &str, arg: Option<&str>) -> Result<()> {
    use crate::store as s;
    match action {
        "list" | "" => {
            let rows = s::with_conn(|c| Ok(s::research_list_at(c, None)?))?;
            if rows.is_empty() {
                println!("No research proposals yet (the overnight research writes them).");
            }
            for p in rows {
                let when = chrono::DateTime::from_timestamp(p.ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                println!("#{} [{}] {when} {} ({})\n    change: {}\n    {}\n", p.id, p.status, p.strategy, p.kind, p.change, p.rationale.replace('\n', "\n    "));
            }
            let b = s::with_conn(|c| Ok(s::blocked_strategies_at(c)?))?;
            if !b.is_empty() {
                println!("Blocked for new entries (enable with `tvscan proposals enable <strategy>`):");
                for (k, _, r) in b {
                    println!("  {k}: {r}");
                }
            }
        }
        "approve" | "reject" => {
            let id: i64 = arg.and_then(|a| a.trim_start_matches('#').parse().ok()).ok_or_else(|| anyhow::anyhow!("usage: tvscan proposals {action} <id>"))?;
            let status = if action == "approve" { "approved" } else { "rejected" };
            match s::with_conn(|c| Ok(s::research_decide_at(c, id, status)?))? {
                Some(p) if action == "approve" => {
                    println!("Proposal #{id} marked approved. tvscan does not change your settings; make this change yourself in config.toml (or Settings):\n\n    {}\n", p.change);
                }
                Some(_) => println!("Proposal #{id} rejected."),
                None => anyhow::bail!("no pending proposal #{id}"),
            }
        }
        "enable" => {
            let k = arg.ok_or_else(|| anyhow::anyhow!("usage: tvscan proposals enable <strategy> (e.g. daytrader:orb)"))?;
            if s::with_conn(|c| Ok(s::unblock_strategy_at(c, k)?))? {
                println!("{k} may take new entries again (a running app picks this up within 5 minutes). The kill rule now judges only its trades from here on.");
            } else {
                println!("{k} was not blocked.");
            }
        }
        "blocked" => {
            for (k, ts, r) in s::with_conn(|c| Ok(s::blocked_strategies_at(c)?))? {
                let when = chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default();
                println!("{k} (since {when}): {r}");
            }
        }
        other => anyhow::bail!("unknown action {other:?}: use list, approve <id>, reject <id>, enable <strategy> or blocked"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_re_enabled_strategy_is_judged_on_new_trades_only() {
        let cfg = AgentsCfg::default();
        let old: Vec<(i64, f64)> = (0..60).map(|i| (i, -1.0)).collect();
        assert!(!evaluate("daytrader:orb", "R", &since_enable(&old, None), None, None, &cfg).breaches.is_empty());
        let mut xs = old.clone();
        xs.extend((100..110).map(|i| (i, 0.5)));
        let fresh = since_enable(&xs, Some(60));
        assert_eq!(fresh.len(), 10);
        assert!(evaluate("daytrader:orb", "R", &fresh, None, None, &cfg).breaches.is_empty(), "not blocked again at once");
    }

    #[test]
    fn drawdowns_and_rolling_expectancy() {
        assert_eq!(max_drawdown(&[1.0, -2.0, 0.5, -1.0, 3.0]), 2.5);
        assert_eq!(max_drawdown(&[1.0, 1.0]), 0.0);
        assert_eq!(curve_drawdown(&[100.0, 110.0, 95.0, 120.0]), 15.0);
        assert_eq!(rolling_expectancy(&[1.0, -1.0, 2.0], 2), Some(0.5));
        assert_eq!(rolling_expectancy(&[1.0], 2), None);
    }

    #[test]
    fn the_kill_rule() {
        let cfg = AgentsCfg::default();
        // Drawdown: backtest worst 4R, live fell 7R (> 6R).
        let mut xs = vec![1.0; 10];
        xs.extend(vec![-1.0; 7]);
        let h = evaluate("daytrader:orb", "R", &xs, Some(4.0), Some(0.2), &cfg);
        assert_eq!(h.breaches.len(), 1);
        assert!(h.breaches[0].contains("drawdown"));
        assert!(evaluate("daytrader:orb", "R", &xs, Some(5.0), Some(0.2), &cfg).breaches.is_empty(), "7R ≤ 7.5R");
        // Expectancy: 50 trades averaging below zero.
        let neg: Vec<f64> = (0..60).map(|i| if i % 2 == 0 { 0.9 } else { -1.0 }).collect();
        let h = evaluate("algo:orb_1h", "%", &neg, None, None, &cfg);
        assert!(h.breaches.iter().any(|b| b.contains("last 50")));
        assert!(evaluate("algo:orb_1h", "%", &neg[..40], None, None, &cfg).breaches.is_empty(), "too few trades to judge");
        // Lagging: positive but under half the backtest's.
        let lag = evaluate("daytrader:gap_go", "R", &vec![0.05; 25], None, Some(0.3), &cfg);
        assert!(lag.lagging && lag.breaches.is_empty());
        assert!(blockable("daytrader:orb") && blockable("algo:x") && !blockable("quant:orb") && !blockable("pool:10d"));
    }

    #[test]
    fn proposals_name_a_change_and_never_apply_it() {
        let cfg = Config::default();
        let h = evaluate("daytrader:orb", "R", &[-1.0; 60], None, None, &AgentsCfg::default());
        let (kind, change) = change_for(&h, &cfg);
        assert_eq!(kind, "kill_rule");
        assert_eq!(change, "[daytrade] setups: remove \"orb\"");
        assert!(code_rationale(&h).contains("60 live trades"));
        let lag = Health { breaches: vec![], lagging: true, ..h };
        assert!(change_for(&lag, &cfg).1.starts_with("[daytrade] risk_pct:"));
        // The in-memory set answers the entry path.
        set_blocks([("daytrader:zz_test".to_string(), "kill rule".to_string())]);
        assert_eq!(blocked("daytrader:zz_test").as_deref(), Some("kill rule"));
        assert_eq!(blocked("daytrader:orb"), None);
    }
}
