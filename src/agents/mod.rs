//! The LLM agents (plan section 2): Catalyst Analyst, Signal Reviewer, Journal & Post-mortem,
//! and Research / Validation, all behind the [`crate::llm_gateway`].
//!
//! Code computes every number and makes every order decision. What an LLM says only comes in
//! as a bounded [`Verdict`]: a veto, or a conviction in 0..1 that can shrink a size or skip a
//! trade. It never creates a trade, never moves a stop or target and never raises a size. A
//! timeout or an error is "no input": the trade goes on as if there were no LLM.

pub mod catalyst;
pub mod journal;
pub mod reviewer;
pub mod validation;
pub mod view;

use serde::{Deserialize, Serialize};

/// What the agents say about one entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    pub veto: bool,
    /// 0..1: the share of the code-computed size to keep.
    pub conviction: f64,
    pub reason: String,
}

impl Default for Verdict {
    fn default() -> Self {
        Self::proceed()
    }
}

impl Verdict {
    /// No input: trade as sized.
    pub fn proceed() -> Self {
        Self { veto: false, conviction: 1.0, reason: String::new() }
    }

    pub fn veto(reason: impl Into<String>) -> Self {
        Self { veto: true, conviction: 0.0, reason: reason.into() }
    }

    pub fn shrink(conviction: f64, reason: impl Into<String>) -> Self {
        Self { veto: false, conviction: clamp01(conviction), reason: reason.into() }
    }

    /// Both apply: either veto vetoes, the lower conviction wins, reasons are joined.
    pub fn and(self, o: Verdict) -> Verdict {
        let reason = match (self.reason.is_empty(), o.reason.is_empty()) {
            (true, _) => o.reason,
            (_, true) => self.reason,
            _ => format!("{}; {}", self.reason, o.reason),
        };
        Verdict { veto: self.veto || o.veto, conviction: clamp01(self.conviction).min(clamp01(o.conviction)), reason }
    }

    /// The size to trade: floor(qty × conviction), 0 on a veto. Never more than `qty`.
    pub fn apply(&self, qty: f64) -> f64 {
        if self.veto || !(qty > 0.0) {
            return 0.0;
        }
        ((qty * clamp01(self.conviction)) + 1e-9).floor().min(qty.floor()).max(0.0)
    }

    pub fn changes_nothing(&self) -> bool {
        !self.veto && clamp01(self.conviction) >= 1.0
    }
}

/// Clamp to 0..1; a non-number is "no input" (1.0).
pub fn clamp01(x: f64) -> f64 {
    if x.is_finite() { x.clamp(0.0, 1.0) } else { 1.0 }
}

/// Everything an engine knows about an entry it is about to send (all computed by code).
#[derive(Debug, Clone, Serialize)]
pub struct EntryCheck {
    /// "daytrader" or "algo".
    pub engine: String,
    pub symbol: String,
    /// Setup or strategy key ("orb", "gap_go", "orb_1h").
    pub setup: String,
    /// A momentum or gap entry (ORB, gap-and-go, breakouts): needs a catalyst.
    pub momentum: bool,
    pub long: bool,
    pub entry: f64,
    pub stop: f64,
    pub target: Option<f64>,
    pub qty: f64,
    /// The market regime label.
    pub regime: String,
}

/// How much reviewer time is left in one engine pass (`reviewer_pass_cap_s`). Each review
/// waits at most what is left; once it is used up, later entries in the pass go on without a
/// review (as on a timeout).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewClock {
    left: std::time::Duration,
}

impl ReviewClock {
    pub fn new(cfg: &crate::config::AgentsCfg) -> Self {
        Self { left: std::time::Duration::from_secs(cfg.reviewer_pass_cap_s) }
    }

    /// The wait for the next review: the per-call timeout cut to what is left; None when
    /// under a second is left.
    pub fn timeout_for(&self, per_call: std::time::Duration) -> Option<std::time::Duration> {
        (self.left >= std::time::Duration::from_secs(1)).then(|| per_call.min(self.left))
    }

    pub fn spend(&mut self, d: std::time::Duration) {
        self.left = self.left.saturating_sub(d);
    }
}

impl Default for ReviewClock {
    fn default() -> Self {
        Self::new(&crate::config::AgentsCfg::default())
    }
}

/// The key a strategy is blocked under: "daytrader:orb", "algo:orb_1h".
pub fn strategy_key(engine: &str, setup: &str) -> String {
    format!("{engine}:{setup}")
}

/// The agents' verdict on an entry, after the risk gate sized it: a strategy blocked by the
/// kill rule, the Catalyst Analyst's gate, then (when switched on) the Signal Reviewer. Every
/// part can only veto or shrink.
pub async fn entry_verdict(cfg: &crate::config::AgentsCfg, c: &EntryCheck, now: i64, clock: &mut ReviewClock) -> Verdict {
    if let Some(why) = validation::blocked(&strategy_key(&c.engine, &c.setup)) {
        return Verdict::veto(format!("strategy disabled by the live kill rule ({why}); re-enable with `tvscan proposals enable {}`", strategy_key(&c.engine, &c.setup)));
    }
    let tag = catalyst::tag_for(&c.symbol, now);
    let mut v = catalyst::gate(tag.as_ref(), c.long, c.momentum, cfg);
    if !v.veto && cfg.reviewer {
        match clock.timeout_for(std::time::Duration::from_secs(cfg.reviewer_timeout_s.clamp(1, 30))) {
            Some(wait) => {
                let g = crate::llm_gateway::global();
                let t0 = std::time::Instant::now();
                v = v.and(reviewer::review(g.as_deref(), cfg, c, tag.as_ref(), wait).await);
                clock.spend(t0.elapsed());
            }
            None => v = v.and(Verdict { reason: "reviewer: this pass's review time is used up (proceeding as sized)".into(), ..Verdict::proceed() }),
        }
    }
    if !v.changes_nothing() || !v.reason.is_empty() {
        crate::bus::emit(
            &c.engine,
            Some(&c.symbol),
            crate::bus::Event::AgentVerdict { engine: c.engine.clone(), setup: c.setup.clone(), veto: v.veto, conviction: v.conviction, reason: v.reason.clone() },
        );
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_review_time_per_pass_is_capped() {
        use std::time::Duration;
        let mut c = ReviewClock::new(&crate::config::AgentsCfg { reviewer_pass_cap_s: 20, ..Default::default() });
        assert_eq!(c.timeout_for(Duration::from_secs(10)), Some(Duration::from_secs(10)));
        c.spend(Duration::from_secs(10));
        c.spend(Duration::from_millis(5_500));
        assert_eq!(c.timeout_for(Duration::from_secs(10)), Some(Duration::from_millis(4_500)), "cut to what is left");
        c.spend(Duration::from_secs(4));
        assert_eq!(c.timeout_for(Duration::from_secs(10)), None, "under a second left: no more reviews this pass");
    }

    #[test]
    fn verdicts_only_shrink() {
        assert_eq!(Verdict::proceed().apply(100.0), 100.0);
        assert_eq!(Verdict::shrink(0.5, "x").apply(101.0), 50.0);
        assert_eq!(Verdict::shrink(1.7, "x").apply(10.0), 10.0, "conviction is capped at 1");
        assert_eq!(Verdict::shrink(-1.0, "x").apply(10.0), 0.0);
        assert_eq!(Verdict { veto: false, conviction: f64::NAN, reason: String::new() }.apply(10.0), 10.0, "not a number = no input");
        assert_eq!(Verdict::veto("no").apply(10.0), 0.0);
        assert_eq!(Verdict::shrink(0.3, "x").apply(3.0), 0.0, "skipped when it floors to zero");
        let v = Verdict::shrink(0.5, "no catalyst").and(Verdict::shrink(0.8, "review"));
        assert_eq!((v.veto, v.conviction, v.reason.as_str()), (false, 0.5, "no catalyst; review"));
        assert!(Verdict::proceed().and(Verdict::veto("x")).veto);
    }
}
