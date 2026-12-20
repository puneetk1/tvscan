//! Signal Reviewer (plan section 2, agent 8): an optional bull/bear check of an entry the
//! engines already decided and sized (`[agents] reviewer`, off by default).
//!
//! The LLM sees only the code-computed setup, levels, size, regime and catalyst tag, and answers
//! `{veto, conviction, reason}`. It runs at Urgent priority with a hard timeout (10 s by
//! default); on a timeout, an error or an answer that does not parse, the entry goes on with
//! conviction 1.0. The answer can only skip the trade or shrink it.

use super::{catalyst::CatalystTag, EntryCheck, Verdict};
use crate::config::AgentsCfg;
use crate::llm_gateway::{CacheFor, Gateway, LlmRequest, Priority};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

const SYSTEM: &str = "You are a risk reviewer for an intraday trading engine. The engine's code has already chosen this \
entry, its stop, target and size; you cannot change any of them. Argue the bull case and the bear case briefly from the \
data given only (never invent prices or news), then answer with one JSON object and nothing else: \
{\"veto\": true|false, \"conviction\": C, \"reason\": \"one short sentence\"}. C is 0 to 1: the share of the planned \
size you would keep (1 = no concerns). Veto only for a clear, concrete problem in the data (for example a long into a \
dilutive offering, or an entry against a stress regime).";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewOut {
    veto: bool,
    conviction: f64,
    reason: String,
}

/// The features the reviewer sees (all code-computed).
pub fn features(c: &EntryCheck, tag: Option<&CatalystTag>) -> serde_json::Value {
    let r = (c.entry - c.stop).abs();
    json!({
        "engine": c.engine,
        "symbol": c.symbol,
        "setup": c.setup,
        "side": if c.long { "long" } else { "short" },
        "entry": c.entry,
        "stop": c.stop,
        "target": c.target,
        "reward_to_risk": c.target.map(|t| if r > 0.0 { ((t - c.entry).abs() / r * 100.0).round() / 100.0 } else { 0.0 }),
        "shares": c.qty,
        "regime": c.regime,
        "catalyst": tag.map(|t| json!({ "kind": t.kind.key(), "quality": t.quality, "item": t.headline })),
    })
}

/// Ask for the review, waiting at most `timeout`. Off, no gateway, a timeout or an unusable
/// answer: conviction 1.0.
pub async fn review(g: Option<&Gateway>, cfg: &AgentsCfg, c: &EntryCheck, tag: Option<&CatalystTag>, timeout: Duration) -> Verdict {
    if !cfg.reviewer {
        return Verdict::proceed();
    }
    let Some(g) = g else { return Verdict::proceed() };
    let feats = features(c, tag);
    let user = format!("Planned entry:\n```json\n{}\n```", serde_json::to_string_pretty(&feats).unwrap_or_default());
    let req = LlmRequest {
        priority: Priority::Urgent,
        timeout: Some(timeout.min(Duration::from_secs(cfg.reviewer_timeout_s.clamp(1, 30)))),
        cache: CacheFor::Hours(1.0),
        ..LlmRequest::tag("review", &c.symbol, feats, SYSTEM, user)
    };
    match g.ask_json::<ReviewOut>(&req, |o| o.conviction.is_finite()).await {
        Some(o) if o.veto => Verdict::veto(format!("reviewer: {}", o.reason.trim())),
        Some(o) => Verdict::shrink(o.conviction, format!("reviewer {:.2}: {}", super::clamp01(o.conviction), o.reason.trim())),
        None => Verdict { reason: "reviewer: no answer in time (proceeding as sized)".into(), ..Verdict::proceed() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    fn check() -> EntryCheck {
        EntryCheck { engine: "daytrader".into(), symbol: "AAPL".into(), setup: "orb".into(), momentum: true, long: true, entry: 100.0, stop: 99.0, target: Some(102.0), qty: 100.0, regime: "trend".into() }
    }

    #[tokio::test]
    async fn review_can_only_shrink_or_skip() {
        let on = AgentsCfg { reviewer: true, reviewer_timeout_s: 1, ..Default::default() };
        let n = || Arc::new(AtomicUsize::new(0));
        assert_eq!(review(None, &on, &check(), None, Duration::from_secs(10)).await.conviction, 1.0);
        let g = crate::llm_gateway::tests::mock("{\"veto\": false, \"conviction\": 0.6, \"reason\": \"extended\"}", 0, n(), &on);
        assert!(review(Some(&g), &AgentsCfg::default(), &check(), None, Duration::from_secs(10)).await.changes_nothing(), "off by default");
        let v = review(Some(&g), &on, &check(), None, Duration::from_secs(10)).await;
        assert_eq!((v.veto, v.conviction), (false, 0.6));
        assert_eq!(v.apply(100.0), 60.0);
        let up = crate::llm_gateway::tests::mock("{\"veto\": false, \"conviction\": 2.5, \"reason\": \"great\"}", 0, n(), &on);
        assert_eq!(review(Some(&up), &on, &check(), None, Duration::from_secs(10)).await.apply(100.0), 100.0, "never more than sized");
        let veto = crate::llm_gateway::tests::mock("{\"veto\": true, \"conviction\": 0.0, \"reason\": \"dilution\"}", 0, n(), &on);
        assert!(review(Some(&veto), &on, &check(), None, Duration::from_secs(10)).await.veto);
        let junk = crate::llm_gateway::tests::mock("looks fine to me", 0, n(), &on);
        assert!(review(Some(&junk), &on, &check(), None, Duration::from_secs(10)).await.changes_nothing());
        let slow = crate::llm_gateway::tests::mock("{\"veto\": true, \"conviction\": 0, \"reason\": \"x\"}", 5_000, n(), &on);
        let t = std::time::Instant::now();
        let v = review(Some(&slow), &on, &check(), None, Duration::from_secs(10)).await;
        assert!(v.changes_nothing() && t.elapsed() < Duration::from_secs(3), "timeout proceeds at 1.0");
    }
}
