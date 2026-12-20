//! In-process event bus for the agents (plan §2, "Runtime").
//!
//! * `broadcast<Envelope>` carries facts: a typed [`Event`] plus who produced it, when, for
//!   which symbol and under which correlation id.
//! * `watch` channels hold the latest [`SessionPhase`] per market, the [`Regime`] and the
//!   [`RiskState`] (kill switch and daily halts), so an agent reads the current value without
//!   waiting for the next change.
//! * Every published event is mirrored to the `events` table of the history database (through
//!   the store's writer thread, see [`crate::store::start_writer`]) with kind = variant name.
//! * [`Supervisor`] runs each [`Agent`] in a `JoinSet` and restarts one that crashes or returns
//!   an error, with exponential backoff capped at 60 s, publishing [`Event::AgentError`].
//!
//! Library code that has no bus handle calls [`emit`], which publishes on the global bus when
//! the app installed one ([`install`]) and does nothing otherwise (tests, CLI).

use crate::clock::SessionPhase;
use crate::market::Market;
use anyhow::Result;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{broadcast, watch};

/// Events kept for slow subscribers before they start missing some (they see `Lagged`).
const CAPACITY: usize = 4096;

/// Longest wait between restarts of a failing agent.
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

// ───────────────────────────── events ─────────────────────────────

/// A fact on the bus. Add variants as agents need them; `kind()` names each for the history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    /// A market moved to a new part of its trading day.
    PhaseChanged { market: Market, from: SessionPhase, to: SessionPhase },
    /// A bar of timeframe `tf` ("1m", "5m", "1h", "1d") closed at `t` (unix seconds).
    BarClosed { tf: String, t: i64, o: f64, h: f64, l: f64, c: f64, v: f64 },
    /// A scan profile matched the symbol.
    ScanHit { profile: String, score: f64 },
    /// A news headline about the symbol (or the market, when the envelope has no symbol).
    Headline { title: String, source: String, url: String },
    /// A strategy engine's entry signal.
    Signal { strategy: String, long: bool, entry: f64, stop: f64, target: f64, expires: i64 },
    /// A trade proposal (agent pool or a strategy), with its immutable id.
    Proposal { id: String, side: String, entry: f64, stop: f64, target: f64, confidence: f64, source: String },
    /// The Risk Manager's verdict on a signal or proposal.
    RiskDecision { approved: bool, reason: String },
    /// An entry order went to the broker (or the simulator).
    OrderSent { engine: String, order_id: String, long: bool, qty: f64, price: f64, stop: f64, target: Option<f64> },
    /// An order (part-)filled.
    Fill { engine: String, order_id: String, qty: f64, price: f64 },
    /// A position was closed and booked.
    PositionClosed { engine: String, long: bool, qty: f64, entry: f64, exit: f64, pnl: f64, r: Option<f64>, reason: String },
    /// An engine stopped trading (daily limit, kill switch, broker trouble).
    Halt { engine: String, reason: String },
    /// A past proposal was graded over `horizon`.
    OutcomeGraded { proposal_id: String, horizon: String, r: f64, hit: bool },
    /// The Regime agent's label or size multiplier changed.
    RegimeChanged { label: String, size_mult: f64, reasons: Vec<String> },
    /// An agent crashed or returned an error; the supervisor restarts it after `retry_in_s`.
    AgentError { agent: String, error: String, restarts: u32, retry_in_s: u64 },
    /// The Catalyst Analyst's tag for the symbol (kind as in `agents::catalyst::CatalystKind`).
    CatalystTag { kind: String, quality: f64, source: String, headline: String },
    /// The LLM agents' word on an entry: a veto or a conviction in 0..1 (only ever shrinks).
    AgentVerdict { engine: String, setup: String, veto: bool, conviction: f64, reason: String },
    /// A report was written (the daily post-mortem).
    Report { name: String, path: String, summary: String },
    /// A strategy was blocked from new entries (the live kill rule).
    StrategyBlocked { strategy: String, reason: String },
}

impl Event {
    /// The variant's name: the `kind` of its row in the `events` table.
    pub fn kind(&self) -> &'static str {
        match self {
            Event::PhaseChanged { .. } => "PhaseChanged",
            Event::BarClosed { .. } => "BarClosed",
            Event::ScanHit { .. } => "ScanHit",
            Event::Headline { .. } => "Headline",
            Event::Signal { .. } => "Signal",
            Event::Proposal { .. } => "Proposal",
            Event::RiskDecision { .. } => "RiskDecision",
            Event::OrderSent { .. } => "OrderSent",
            Event::Fill { .. } => "Fill",
            Event::PositionClosed { .. } => "PositionClosed",
            Event::Halt { .. } => "Halt",
            Event::OutcomeGraded { .. } => "OutcomeGraded",
            Event::RegimeChanged { .. } => "RegimeChanged",
            Event::AgentError { .. } => "AgentError",
            Event::CatalystTag { .. } => "CatalystTag",
            Event::AgentVerdict { .. } => "AgentVerdict",
            Event::Report { .. } => "Report",
            Event::StrategyBlocked { .. } => "StrategyBlocked",
        }
    }
}

/// An event with its header: when, who, which symbol, and the correlation id that ties a
/// signal to its risk decision, order, fill and close.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// Unix seconds.
    pub ts: i64,
    /// Agent or engine that published it ("clock", "algo", "daytrader", "pool").
    pub producer: String,
    pub symbol: Option<String>,
    pub corr: String,
    pub event: Event,
}

impl Envelope {
    /// A new envelope stamped now, with a fresh correlation id.
    pub fn new(producer: &str, symbol: Option<&str>, event: Event) -> Self {
        Self { ts: chrono::Utc::now().timestamp(), producer: producer.to_string(), symbol: symbol.map(str::to_string), corr: new_id(), event }
    }
    /// Carry an existing correlation id (the follow-up of an earlier event).
    pub fn with_corr(mut self, corr: impl Into<String>) -> Self {
        self.corr = corr.into();
        self
    }
    /// Market for the history row: the phase's market, else the symbol's.
    fn market(&self) -> &'static str {
        match (&self.event, &self.symbol) {
            (Event::PhaseChanged { market, .. }, _) => market.key(),
            (_, Some(s)) => Market::of(s).key(),
            _ => "",
        }
    }
}

/// A process-unique id: milliseconds since 1970 and a counter, in hex ("18f3a2b4c10-2a").
pub fn new_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{:x}-{:x}", chrono::Utc::now().timestamp_millis(), N.fetch_add(1, Ordering::Relaxed))
}

// ───────────────────────────── latest values ─────────────────────────────

/// The market regime, as the Regime agent (src/regime.rs) reads it.
pub use crate::regime::Regime;

/// The kill switch and the daily halts, as src/risk.rs keeps them on disk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RiskState {
    /// Why the kill switch is on, if it is.
    pub killed: Option<String>,
    pub halted_us: Option<String>,
    pub halted_asx: Option<String>,
}

impl RiskState {
    /// Read the kill switch and today's halts from the data folder.
    pub fn read(now: i64) -> Self {
        let day = crate::risk::RiskDay::load();
        Self { killed: crate::risk::killed().map(|k| k.describe()), halted_us: day.halted_for(Market::Us, now), halted_asx: day.halted_for(Market::Asx, now) }
    }
    /// Can new entries go out in `mk`?
    pub fn entries_ok(&self, mk: Market) -> bool {
        self.killed.is_none()
            && match mk {
                Market::Us => self.halted_us.is_none(),
                Market::Asx => self.halted_asx.is_none(),
            }
    }
}

// ───────────────────────────── the bus ─────────────────────────────

struct Inner {
    tx: broadcast::Sender<Envelope>,
    phase_us: watch::Sender<SessionPhase>,
    phase_asx: watch::Sender<SessionPhase>,
    regime: watch::Sender<Regime>,
    risk: watch::Sender<RiskState>,
    /// Mirror events to the history database.
    mirror: bool,
}

/// Handle to the bus: cheap to clone (one `Arc`).
#[derive(Clone)]
pub struct Bus {
    inner: Arc<Inner>,
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl Bus {
    /// A bus whose phases start at the current phase of each market, mirroring to the history.
    pub fn new() -> Self {
        Self::build(true)
    }

    /// A bus that does not write to the history (tests, tools).
    pub fn unmirrored() -> Self {
        Self::build(false)
    }

    fn build(mirror: bool) -> Self {
        let now = chrono::Utc::now().timestamp();
        let (tx, _) = broadcast::channel(CAPACITY);
        Self {
            inner: Arc::new(Inner {
                tx,
                phase_us: watch::channel(crate::clock::phase_at(Market::Us, now)).0,
                phase_asx: watch::channel(crate::clock::phase_at(Market::Asx, now)).0,
                regime: watch::channel(Regime::default()).0,
                risk: watch::channel(RiskState::default()).0,
                mirror,
            }),
        }
    }

    /// Publish a fact to every subscriber and to the history. Never blocks.
    pub fn publish(&self, env: Envelope) {
        if self.inner.mirror {
            let data = serde_json::to_value(&env).unwrap_or_default();
            crate::store::record(env.event.kind(), env.market(), env.symbol.as_deref().unwrap_or(""), &data);
        }
        // An error only means nobody is subscribed right now.
        let _ = self.inner.tx.send(env);
    }

    /// Publish `event` from `producer`, stamped now with a fresh correlation id.
    pub fn emit(&self, producer: &str, symbol: Option<&str>, event: Event) {
        self.publish(Envelope::new(producer, symbol, event));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.inner.tx.subscribe()
    }

    fn phase_tx(&self, mk: Market) -> &watch::Sender<SessionPhase> {
        match mk {
            Market::Us => &self.inner.phase_us,
            Market::Asx => &self.inner.phase_asx,
        }
    }

    /// The latest session phase of `mk`.
    pub fn phase(&self, mk: Market) -> SessionPhase {
        *self.phase_tx(mk).borrow()
    }

    pub fn watch_phase(&self, mk: Market) -> watch::Receiver<SessionPhase> {
        self.phase_tx(mk).subscribe()
    }

    /// Set the phase of `mk`; returns the old one when it changed.
    pub fn set_phase(&self, mk: Market, ph: SessionPhase) -> Option<SessionPhase> {
        let mut old = None;
        self.phase_tx(mk).send_if_modified(|cur| {
            if *cur == ph {
                return false;
            }
            old = Some(*cur);
            *cur = ph;
            true
        });
        old
    }

    pub fn regime(&self) -> Regime {
        self.inner.regime.borrow().clone()
    }

    pub fn watch_regime(&self) -> watch::Receiver<Regime> {
        self.inner.regime.subscribe()
    }

    pub fn set_regime(&self, r: Regime) {
        self.inner.regime.send_replace(r);
    }

    pub fn risk(&self) -> RiskState {
        self.inner.risk.borrow().clone()
    }

    pub fn watch_risk(&self) -> watch::Receiver<RiskState> {
        self.inner.risk.subscribe()
    }

    /// Set the risk state; true when it changed.
    pub fn set_risk(&self, r: RiskState) -> bool {
        self.inner.risk.send_if_modified(|cur| {
            if *cur == r {
                return false;
            }
            *cur = r;
            true
        })
    }
}

// ───────────────────────────── global handle ─────────────────────────────

static GLOBAL: OnceLock<Bus> = OnceLock::new();

/// Make `bus` the process-wide bus for library code (the first call wins).
pub fn install(bus: Bus) -> bool {
    GLOBAL.set(bus).is_ok()
}

/// The process-wide bus, when the app installed one.
pub fn global() -> Option<&'static Bus> {
    GLOBAL.get()
}

/// Publish on the global bus; does nothing without one (CLI, tests).
pub fn emit(producer: &str, symbol: Option<&str>, event: Event) {
    if let Some(b) = global() {
        b.emit(producer, symbol, event);
    }
}

/// Mirror the Algo engine's own events onto the global bus.
pub fn publish_algo(ev: &[crate::autotrade::Event]) {
    if global().is_none() {
        return;
    }
    use crate::autotrade::Event as A;
    for e in ev {
        match e {
            A::Entry { pos, .. } => emit(
                "algo",
                Some(&pos.symbol),
                Event::OrderSent { engine: "algo".into(), order_id: pos.order_id.clone(), long: pos.long, qty: pos.qty, price: pos.entry, stop: pos.stop, target: pos.target },
            ),
            // The Algo books no initial risk per trade, so its closes carry no R.
            A::Exit { trade } => emit(
                "algo",
                Some(&trade.symbol),
                Event::PositionClosed { engine: "algo".into(), long: trade.long, qty: trade.qty, entry: trade.entry, exit: trade.exit, pnl: trade.pnl, r: None, reason: trade.reason.clone() },
            ),
            A::Halt { msg } => emit("algo", None, Event::Halt { engine: "algo".into(), reason: msg.clone() }),
        }
    }
}

// ───────────────────────────── agents and supervision ─────────────────────────────

/// A long-running agent. `run` consumes the agent; the supervisor builds a fresh one from its
/// factory for every restart.
pub trait Agent: Send + 'static {
    fn name(&self) -> &'static str;
    fn run(self: Box<Self>, bus: Bus) -> BoxFuture<'static, Result<()>>;
}

/// Wait before restart number `fails` (1-based): `base`, doubling, at most [`MAX_BACKOFF`].
pub fn backoff(base: Duration, fails: u32) -> Duration {
    let mult = 1u32.checked_shl(fails.saturating_sub(1).min(16)).unwrap_or(u32::MAX);
    base.saturating_mul(mult).min(MAX_BACKOFF)
}

/// Runs agents in a `JoinSet` and restarts any that crash or return an error.
pub struct Supervisor {
    bus: Bus,
    set: tokio::task::JoinSet<()>,
    base: Duration,
    /// An agent that ran this long before failing starts its backoff again from `base`.
    healthy_after: Duration,
}

impl Supervisor {
    pub fn new(bus: Bus) -> Self {
        Self { bus, set: tokio::task::JoinSet::new(), base: Duration::from_secs(1), healthy_after: Duration::from_secs(300) }
    }

    /// First restart delay (doubles per failure, capped at 60 s).
    pub fn with_base(mut self, base: Duration) -> Self {
        self.base = base;
        self
    }

    /// Supervise the agents `make` builds (one per start). Must be called inside a runtime.
    pub fn spawn<A: Agent>(&mut self, make: impl Fn() -> A + Send + Sync + 'static) {
        let (bus, base, healthy) = (self.bus.clone(), self.base, self.healthy_after);
        self.set.spawn(async move {
            let mut fails = 0u32;
            loop {
                let a = Box::new(make());
                let name = a.name();
                let started = tokio::time::Instant::now();
                let error = match tokio::spawn(a.run(bus.clone())).await {
                    Ok(Ok(())) => return, // finished on its own: not restarted
                    Ok(Err(e)) => format!("{e:#}"),
                    Err(e) if e.is_cancelled() => return,
                    Err(e) => format!("crashed: {e}"),
                };
                if started.elapsed() >= healthy {
                    fails = 0;
                }
                fails += 1;
                let wait = backoff(base, fails);
                bus.emit("supervisor", None, Event::AgentError { agent: name.into(), error, restarts: fails, retry_in_s: wait.as_secs() });
                tokio::time::sleep(wait).await;
            }
        });
    }

    /// Agents still running.
    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Wait until every agent finished for good.
    pub async fn join(mut self) {
        while self.set.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn backoff_doubles_and_caps_at_a_minute() {
        let b = Duration::from_secs(1);
        assert_eq!(backoff(b, 1), Duration::from_secs(1));
        assert_eq!(backoff(b, 2), Duration::from_secs(2));
        assert_eq!(backoff(b, 4), Duration::from_secs(8));
        assert_eq!(backoff(b, 7), Duration::from_secs(60));
        assert_eq!(backoff(b, 1000), Duration::from_secs(60));
    }

    #[test]
    fn kinds_are_variant_names() {
        let e = Event::Halt { engine: "algo".into(), reason: "x".into() };
        assert_eq!(e.kind(), "Halt");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "Halt");
        assert_ne!(new_id(), new_id());
    }

    #[tokio::test]
    async fn publish_reaches_subscribers_and_watches_hold_the_latest() {
        let bus = Bus::unmirrored();
        let mut rx = bus.subscribe();
        bus.clone().emit("test", Some("AAPL"), Event::ScanHit { profile: "breakout".into(), score: 1.0 });
        let got = rx.recv().await.unwrap();
        assert_eq!(got.producer, "test");
        assert_eq!(got.symbol.as_deref(), Some("AAPL"));
        assert_eq!(got.event.kind(), "ScanHit");

        let cur = bus.phase(Market::Us);
        assert_eq!(bus.set_phase(Market::Us, cur), None);
        let other = if cur == SessionPhase::Closed { SessionPhase::Midday } else { SessionPhase::Closed };
        assert_eq!(bus.set_phase(Market::Us, other), Some(cur));
        assert_eq!(bus.phase(Market::Us), other);

        assert!(bus.risk().entries_ok(Market::Us));
        assert!(bus.set_risk(RiskState { killed: Some("test".into()), ..Default::default() }));
        assert!(!bus.set_risk(RiskState { killed: Some("test".into()), ..Default::default() }));
        assert!(!bus.risk().entries_ok(Market::Asx));
        assert_eq!(bus.regime().size_mult, 1.0);
    }

    struct Flaky {
        runs: Arc<AtomicU32>,
    }

    impl Agent for Flaky {
        fn name(&self) -> &'static str {
            "flaky"
        }
        fn run(self: Box<Self>, _bus: Bus) -> BoxFuture<'static, Result<()>> {
            Box::pin(async move {
                match self.runs.fetch_add(1, Ordering::SeqCst) {
                    0 => anyhow::bail!("first run fails"),
                    1 => panic!("second run crashes"),
                    _ => Ok(()),
                }
            })
        }
    }

    #[tokio::test]
    async fn supervisor_restarts_failed_agents_and_reports_errors() {
        let bus = Bus::unmirrored();
        let mut rx = bus.subscribe();
        let runs = Arc::new(AtomicU32::new(0));
        let mut sup = Supervisor::new(bus.clone()).with_base(Duration::from_millis(1));
        let r = runs.clone();
        sup.spawn(move || Flaky { runs: r.clone() });
        tokio::time::timeout(Duration::from_secs(5), sup.join()).await.expect("agent settles");
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        let mut errs = vec![];
        while let Ok(e) = rx.try_recv() {
            if let Event::AgentError { agent, error, restarts, .. } = e.event {
                assert_eq!(agent, "flaky");
                errs.push((restarts, error));
            }
        }
        assert_eq!(errs.len(), 2);
        assert_eq!(errs[0].0, 1);
        assert!(errs[0].1.contains("first run fails"));
        assert_eq!(errs[1].0, 2);
        assert!(errs[1].1.contains("crashed"));
    }
}
