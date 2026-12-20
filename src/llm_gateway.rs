//! LLM Gateway (plan section 2, agent 14): the one road every agent's LLM call takes.
//!
//! * **Cache keys on features, not prompts.** A call is keyed on (purpose, symbol, model, a hash
//!   of the code-computed feature payload). Volatile fields (`as_of`, `created`, `generated`,
//!   `updated`, `minutes_ago`) are stripped before hashing, so a timestamp in the prompt text
//!   never turns a repeat into a miss. Answers are kept in memory and in the `llm_cache` table
//!   (per-call TTL, or forever for per-headline catalyst tags).
//! * **Atomic budget.** [`Budget::reserve`] reserves a call's estimated cost under a lock before
//!   it goes out and refuses when spent + reserved + estimate would pass the daily budget; the
//!   real cost is settled afterwards. A reservation dropped without a settle (timeout, error)
//!   is counted at its estimate, erring towards fewer calls.
//! * **Priority queue.** At most `llm_concurrency` calls run at once; waiting calls start
//!   Urgent first, then Normal, then Batch, oldest first within a priority.
//! * **Timeouts.** In-session tags default to 10 s, batch work longer. A timeout or an error is
//!   "no LLM input", never a guess.
//! * **Model routing.** [`Tier::Triage`] (tags, triage) uses the background model (Haiku);
//!   [`Tier::Deep`] (end-of-day post-mortem only) the larger model.
//! * **Strict JSON.** [`Gateway::ask_json`] parses the answer into a typed schema (unknown
//!   fields refused) and a validator; any failure returns None and is not cached.
//! * Every call is logged to `ai_calls` with its purpose: successful calls by
//!   [`crate::ai::complete`], cache hits, timeouts and failures here.

use crate::ai::{AiOptions, AiReport};
use anyhow::Result;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;

// ───────────────────────────── feature hashing ─────────────────────────────

/// Keys whose values change with the clock, not with the features.
const VOLATILE: &[&str] = &["as_of", "created", "generated", "updated", "minutes_ago"];

fn canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().filter(|k| !VOLATILE.contains(&k.as_str())).collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*k).clone()).to_string());
                out.push(':');
                canonical(&m[*k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn sha_hex(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of the payload with sorted keys and the volatile (clock) fields removed.
pub fn feature_hash(v: &Value) -> String {
    let mut s = String::new();
    canonical(v, &mut s);
    sha_hex(&[&s])
}

/// The gateway's cache key: purpose, symbol, model and the feature hash.
pub fn cache_key(purpose: &str, symbol: &str, model: &str, features: &Value) -> String {
    sha_hex(&["gw1", purpose, symbol, model, &feature_hash(features)])
}

// ───────────────────────────── budget ─────────────────────────────

/// Estimated cost of one call before it goes out: prompt characters / 4 as input tokens, plus
/// 1,500 output tokens. 0 when the model's prices are unknown (local models).
pub fn estimate_call_cost(model: &str, system: &str, user: &str) -> f64 {
    let Some((i, o, _)) = crate::ai::price_per_mtok(model) else { return 0.0 };
    let tin = (system.len() + user.len()) as f64 / 4.0;
    (tin * i + 1500.0 * o) / 1e6
}

#[derive(Debug, Default)]
struct BudgetSt {
    day: String,
    /// Spent today before this process started counting (from `ai_calls`).
    base: f64,
    /// Settled by this process today.
    settled: f64,
    /// Reserved by calls in flight.
    reserved: f64,
}

/// The daily AI budget, shared by every background call of the process.
pub struct Budget {
    st: Mutex<BudgetSt>,
    /// Today's spend already recorded (read once per day).
    load: fn() -> f64,
    /// Today's date (a function so tests can roll the day).
    today: fn() -> String,
}

fn local_today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

impl Budget {
    pub fn new(load: fn() -> f64) -> Self {
        Self { st: Mutex::new(BudgetSt::default()), load, today: local_today }
    }

    #[cfg(test)]
    fn with_day(load: fn() -> f64, today: fn() -> String) -> Self {
        Self { st: Mutex::new(BudgetSt::default()), load, today }
    }

    /// The state for today. A new day's spend is read from the history *before* the lock is
    /// taken, so no database read ever happens while the mutex is held.
    fn today_state(&self) -> std::sync::MutexGuard<'_, BudgetSt> {
        let d = (self.today)();
        let stale = self.st.lock().unwrap_or_else(|e| e.into_inner()).day != d;
        let base = stale.then(|| (self.load)());
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.day != d {
            st.day = d;
            st.base = base.unwrap_or(0.0);
            st.settled = 0.0;
            // Reservations in flight carry over: they settle into the new day.
        }
        st
    }

    /// Reserve `est` US$ against `limit`. Refused (with spent + reserved) when the day's spend
    /// plus every reservation plus this one would pass the limit.
    pub fn reserve(self: &Arc<Self>, limit: f64, est: f64) -> std::result::Result<Reservation, f64> {
        let est = est.max(0.0);
        let mut st = self.today_state();
        let used = st.base + st.settled + st.reserved;
        if limit > 0.0 && (used >= limit || used + est > limit) {
            return Err(used);
        }
        st.reserved += est;
        Ok(Reservation { b: self.clone(), amount: est, done: false })
    }

    /// (spent today, reserved in flight).
    pub fn usage(&self) -> (f64, f64) {
        let st = self.today_state();
        (st.base + st.settled, st.reserved)
    }

    fn finish(&self, reserved: f64, actual: f64) {
        let mut st = self.today_state();
        st.reserved = (st.reserved - reserved).max(0.0);
        st.settled += actual.max(0.0);
    }
}

/// Money held for one call in flight.
pub struct Reservation {
    b: Arc<Budget>,
    amount: f64,
    done: bool,
}

impl Reservation {
    /// Replace the reservation with the call's real cost.
    pub fn settle(mut self, actual: f64) {
        self.done = true;
        self.b.finish(self.amount, actual);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.done {
            // Outcome unknown (timed out or failed mid-call): count the estimate.
            self.b.finish(self.amount, self.amount);
        }
    }
}

/// The process-wide budget (today's spend read from `ai_calls`).
pub fn budget() -> Arc<Budget> {
    static B: OnceLock<Arc<Budget>> = OnceLock::new();
    B.get_or_init(|| Arc::new(Budget::new(|| crate::store::ai_spend_today().0))).clone()
}

// ───────────────────────────── priority slots ─────────────────────────────

/// Order in the queue: Urgent before Normal before Batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Batch,
    Normal,
    Urgent,
}

type WaitKey = (Reverse<Priority>, u64);

#[derive(Default)]
struct SlotSt {
    running: usize,
    waiting: BTreeSet<WaitKey>,
    seq: u64,
}

/// A concurrency limit whose waiters start in priority order.
pub struct Slots {
    st: Mutex<SlotSt>,
    notify: Notify,
    limit: usize,
}

/// A running call's slot; freed on drop.
pub struct Slot<'a> {
    s: &'a Slots,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.s.st.lock().unwrap_or_else(|e| e.into_inner()).running -= 1;
        self.s.notify.notify_waiters();
    }
}

/// Leaves the queue when a waiting call is cancelled (timeout).
struct Waiting<'a> {
    s: &'a Slots,
    key: WaitKey,
    active: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.active {
            self.s.st.lock().unwrap_or_else(|e| e.into_inner()).waiting.remove(&self.key);
            self.s.notify.notify_waiters();
        }
    }
}

impl Slots {
    pub fn new(limit: usize) -> Self {
        Self { st: Mutex::new(SlotSt::default()), notify: Notify::new(), limit: limit.max(1) }
    }

    /// Wait for a slot: the first waiter in priority order takes the next free one.
    pub async fn acquire(&self, p: Priority) -> Slot<'_> {
        let key = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            st.seq += 1;
            let k = (Reverse(p), st.seq);
            st.waiting.insert(k);
            k
        };
        let mut w = Waiting { s: self, key, active: true };
        loop {
            let n = self.notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            {
                let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
                if st.running < self.limit && st.waiting.first() == Some(&key) {
                    st.waiting.remove(&key);
                    st.running += 1;
                    w.active = false;
                    // The next waiter may fit too.
                    self.notify.notify_waiters();
                    return Slot { s: self };
                }
            }
            n.await;
        }
    }

    /// (running, waiting).
    pub fn load(&self) -> (usize, usize) {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        (st.running, st.waiting.len())
    }
}

// ───────────────────────────── strict JSON ─────────────────────────────

/// Parse the model's answer as one JSON object of type `T`: code fences and text around the
/// object are ignored, anything else (missing or unknown fields, wrong types) is None.
pub fn parse_strict<T: DeserializeOwned>(text: &str) -> Option<T> {
    let a = text.find('{')?;
    let b = text.rfind('}')?;
    if b < a {
        return None;
    }
    serde_json::from_str::<T>(&text[a..=b]).ok()
}

// ───────────────────────────── the gateway ─────────────────────────────

/// Which model a call goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Tags and triage: the background model (Claude Haiku on Anthropic).
    Triage,
    /// The end-of-day post-mortem only: the larger model.
    Deep,
}

/// How long an answer is reused.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CacheFor {
    Never,
    Hours(f64),
    Forever,
}

/// One gateway call.
#[derive(Debug, Clone)]
pub struct LlmRequest {
    /// What it is for ("catalyst", "review", "postmortem", "research", "strategist"): logged
    /// with the call and part of the cache key.
    pub purpose: String,
    pub symbol: String,
    /// The code-computed numbers the prompt is built from (hashed for the cache key).
    pub features: Value,
    pub system: String,
    pub user: String,
    pub priority: Priority,
    pub tier: Tier,
    pub cache: CacheFor,
    /// None: the gateway's default for the priority.
    pub timeout: Option<Duration>,
}

impl LlmRequest {
    /// An in-session tag: Normal priority, triage model, cached for 6 hours.
    pub fn tag(purpose: &str, symbol: &str, features: Value, system: &str, user: String) -> Self {
        Self { purpose: purpose.into(), symbol: symbol.into(), features, system: system.into(), user, priority: Priority::Normal, tier: Tier::Triage, cache: CacheFor::Hours(6.0), timeout: None }
    }
}

/// Most answers kept in memory (the oldest go first; the `llm_cache` table keeps the rest).
pub const MEM_CAP: usize = 512;

/// The in-memory answer cache: each entry with its expiry, bounded to `cap` entries.
pub struct MemCache {
    map: HashMap<String, (Option<std::time::Instant>, u64, AiReport)>,
    seq: u64,
    cap: usize,
}

impl MemCache {
    pub fn new(cap: usize) -> Self {
        Self { map: HashMap::new(), seq: 0, cap: cap.max(1) }
    }

    /// A live entry (an expired one is dropped).
    pub fn get(&mut self, key: &str, now: std::time::Instant) -> Option<AiReport> {
        match self.map.get(key) {
            Some((Some(exp), _, _)) if *exp <= now => {
                self.map.remove(key);
                None
            }
            Some((_, _, r)) => Some(r.clone()),
            None => None,
        }
    }

    /// Keep `r` until `ttl` from `now` (None = for the life of the process), evicting the
    /// oldest entries past the cap.
    pub fn put(&mut self, key: String, r: AiReport, ttl: Option<Duration>, now: std::time::Instant) {
        self.seq += 1;
        self.map.insert(key, (ttl.map(|t| now + t), self.seq, r));
        while self.map.len() > self.cap {
            let Some(old) = self.map.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone()) else { break };
            self.map.remove(&old);
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Run a history call off the async threads (fire and forget).
fn in_background(f: impl FnOnce() + Send + 'static) {
    if tokio::runtime::Handle::try_current().is_ok() {
        drop(tokio::task::spawn_blocking(f));
    } else {
        f();
    }
}

/// The function that actually calls a model (the real one is [`crate::ai::complete`]; tests
/// pass a mock).
pub type Completer = Arc<dyn Fn(AiOptions, String, String) -> BoxFuture<'static, Result<AiReport>> + Send + Sync>;

pub struct Gateway {
    triage: AiOptions,
    deep: AiOptions,
    budget_usd: f64,
    budget: Arc<Budget>,
    slots: Slots,
    timeout: Duration,
    batch_timeout: Duration,
    call: Completer,
    mem: Mutex<MemCache>,
    /// Can calls go out at all (credentials or a local model)? Off: every ask is None.
    enabled: bool,
}

impl Gateway {
    /// The real gateway from the settings.
    pub fn from_cfg(ai: &crate::config::AiCfg, ag: &crate::config::AgentsCfg, http: reqwest::Client) -> Self {
        let triage = AiOptions::background_from_cfg(ai);
        let mut deep = AiOptions::from_cfg(ai);
        if !ag.deep_model.trim().is_empty() {
            deep.model = ag.deep_model.trim().to_string();
        }
        deep.web_search = false;
        deep.background = true;
        deep.effort = "medium".into();
        let enabled = crate::ai::ready(&triage);
        let call: Completer = Arc::new(move |o: AiOptions, s: String, u: String| {
            let h = http.clone();
            Box::pin(async move { crate::ai::complete(&h, &o, &s, &u).await })
        });
        Self::new(triage, deep, ai.daily_budget_usd.max(0.0), ag, call, enabled, budget())
    }

    pub fn new(triage: AiOptions, deep: AiOptions, budget_usd: f64, ag: &crate::config::AgentsCfg, call: Completer, enabled: bool, budget: Arc<Budget>) -> Self {
        Self {
            triage,
            deep,
            budget_usd,
            budget,
            slots: Slots::new(ag.llm_concurrency),
            timeout: Duration::from_secs(ag.llm_timeout_s.max(1)),
            batch_timeout: Duration::from_secs(ag.llm_batch_timeout_s.max(1)),
            call,
            mem: Mutex::new(MemCache::new(MEM_CAP)),
            enabled,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The options a tier's calls go out with: no web search, no cache or budget of their own
    /// (the gateway does both), background.
    pub fn route(&self, tier: Tier, purpose: &str) -> AiOptions {
        let base = match tier {
            Tier::Triage => &self.triage,
            Tier::Deep => &self.deep,
        };
        AiOptions { purpose: purpose.to_string(), cache_hours: 0.0, budget_usd: 0.0, background: true, web_search: false, cache_key: None, ..base.clone() }
    }

    pub fn slots(&self) -> &Slots {
        &self.slots
    }

    fn log_miss(&self, opts: &AiOptions, req: &LlmRequest, what: &str) {
        let call = crate::store::AiCall {
            purpose: req.purpose.clone(),
            provider: opts.provider.clone(),
            model: opts.model.clone(),
            question: req.user.chars().take(4000).collect(),
            answer: what.to_string(),
            ..Default::default()
        };
        in_background(move || crate::store::record_ai(&call));
    }

    /// Ask; the answer is cached only when `keep` accepts it. None on timeout, error, a spent
    /// budget or a disabled gateway.
    async fn ask_checked(&self, req: &LlmRequest, keep: impl Fn(&str) -> bool) -> Option<AiReport> {
        if !self.enabled {
            return None;
        }
        let opts = self.route(req.tier, &req.purpose);
        let key = cache_key(&req.purpose, &req.symbol, &opts.model, &req.features);
        if req.cache != CacheFor::Never {
            let mem = self.mem.lock().unwrap_or_else(|e| e.into_inner()).get(&key, std::time::Instant::now());
            let hit = match mem {
                Some(r) => Some(r),
                None => {
                    let k = key.clone();
                    tokio::task::spawn_blocking(move || crate::store::llm_cache_get(&k)).await.ok().flatten().and_then(|s| serde_json::from_str::<AiReport>(&s).ok())
                }
            };
            if let Some(mut r) = hit {
                r.cached = true;
                let call = crate::store::AiCall {
                    purpose: req.purpose.clone(),
                    provider: opts.provider.clone(),
                    model: r.model.clone(),
                    cached: true,
                    question: req.user.chars().take(4000).collect(),
                    answer: r.text.clone(),
                    ..Default::default()
                };
                in_background(move || crate::store::record_ai(&call));
                return Some(r);
            }
        }
        let limit = req.timeout.unwrap_or(if req.priority == Priority::Batch { self.batch_timeout } else { self.timeout });
        let work = async {
            let _slot = self.slots.acquire(req.priority).await;
            let res = if self.budget_usd > 0.0 {
                match self.budget.reserve(self.budget_usd, estimate_call_cost(&opts.model, &req.system, &req.user)) {
                    Ok(r) => Some(r),
                    Err(used) => anyhow::bail!("daily AI budget US${:.2} reached (US${used:.2} spent or reserved)", self.budget_usd),
                }
            } else {
                None
            };
            let r = (self.call)(opts.clone(), req.system.clone(), req.user.clone()).await?;
            if let Some(res) = res {
                res.settle(r.cost_usd);
            }
            Ok::<AiReport, anyhow::Error>(r)
        };
        match tokio::time::timeout(limit, work).await {
            Ok(Ok(r)) => {
                if req.cache != CacheFor::Never && keep(&r.text) {
                    let ttl = match req.cache {
                        CacheFor::Hours(h) => (h * 3600.0).max(1.0) as i64,
                        _ => 0,
                    };
                    let mem_ttl = (ttl > 0).then(|| Duration::from_secs(ttl as u64));
                    self.mem.lock().unwrap_or_else(|e| e.into_inner()).put(key.clone(), r.clone(), mem_ttl, std::time::Instant::now());
                    if let Ok(s) = serde_json::to_string(&r) {
                        in_background(move || crate::store::llm_cache_put(&key, &s, ttl));
                    }
                }
                Some(r)
            }
            Ok(Err(e)) => {
                self.log_miss(&opts, req, &format!("(no input: {e:#})"));
                None
            }
            Err(_) => {
                self.log_miss(&opts, req, &format!("(no input: timed out after {} s)", limit.as_secs()));
                None
            }
        }
    }

    /// Free-text answer (None: no LLM input).
    pub async fn ask(&self, req: &LlmRequest) -> Option<AiReport> {
        self.ask_checked(req, |_| true).await
    }

    /// A typed answer that passed `valid`; None on any failure (never a guess). Answers that
    /// fail to parse are not cached.
    pub async fn ask_json<T: DeserializeOwned>(&self, req: &LlmRequest, valid: impl Fn(&T) -> bool) -> Option<T> {
        let ok = |s: &str| parse_strict::<T>(s).is_some_and(|t| valid(&t));
        let r = self.ask_checked(req, ok).await?;
        parse_strict::<T>(&r.text).filter(|t| valid(t))
    }
}

static GLOBAL: OnceLock<Arc<Gateway>> = OnceLock::new();

/// Make `g` the process-wide gateway (the first call wins).
pub fn install(g: Arc<Gateway>) -> bool {
    GLOBAL.set(g).is_ok()
}

/// The process-wide gateway, when the app installed one (None in the CLI and tests).
pub fn global() -> Option<Arc<Gateway>> {
    GLOBAL.get().cloned()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A gateway whose model answers `answer` after `delay_ms`, counting calls.
    pub(crate) fn mock(answer: &'static str, delay_ms: u64, calls: Arc<AtomicUsize>, ag: &crate::config::AgentsCfg) -> Gateway {
        let call: Completer = Arc::new(move |o: AiOptions, _s: String, _u: String| {
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                Ok(AiReport { text: answer.into(), model: o.model, cost_usd: 0.001, ..Default::default() })
            })
        });
        let triage = AiOptions { model: "claude-haiku-5-5".into(), ..Default::default() };
        let deep = AiOptions { model: "claude-opus-5-5".into(), ..Default::default() };
        Gateway::new(triage, deep, 0.0, ag, call, true, Arc::new(Budget::new(|| 0.0)))
    }

    #[test]
    fn cache_keys_ignore_timestamps_but_not_features() {
        let a = json!({ "ticker": "AAPL", "as_of": "2026-12-20T09:00:00", "headlines": [{ "title": "x", "minutes_ago": 5 }], "b": 1 });
        let b = json!({ "b": 1, "headlines": [{ "minutes_ago": 50, "title": "x" }], "as_of": "2026-12-20T09:45:00", "ticker": "AAPL" });
        let c = json!({ "ticker": "AAPL", "as_of": "2026-12-20T09:00:00", "headlines": [{ "title": "y", "minutes_ago": 5 }], "b": 1 });
        assert_eq!(feature_hash(&a), feature_hash(&b));
        assert_ne!(feature_hash(&a), feature_hash(&c));
        assert_eq!(cache_key("catalyst", "AAPL", "m", &a), cache_key("catalyst", "AAPL", "m", &b));
        assert_ne!(cache_key("catalyst", "AAPL", "m", &a), cache_key("review", "AAPL", "m", &a));
        assert_ne!(cache_key("catalyst", "AAPL", "m", &a), cache_key("catalyst", "MSFT", "m", &a));
    }

    #[test]
    fn budget_reserves_atomically_and_settles() {
        let b = Arc::new(Budget::new(|| 0.50));
        // 0.50 spent; limit 1.00: two 0.20 reservations fit, the third doesn't.
        let r1 = b.reserve(1.0, 0.2).unwrap();
        let r2 = b.reserve(1.0, 0.2).unwrap();
        assert!(b.reserve(1.0, 0.2).is_err(), "0.50 + 0.40 reserved + 0.20 > 1.00");
        r1.settle(0.05);
        assert!((b.usage().0 - 0.55).abs() < 1e-9);
        let r3 = b.reserve(1.0, 0.2).unwrap();
        drop(r2); // unknown outcome: counted at its estimate
        assert!((b.usage().0 - 0.75).abs() < 1e-9);
        assert!((b.usage().1 - 0.2).abs() < 1e-9);
        r3.settle(0.3);
        assert!(b.reserve(1.0, 0.0).is_err(), "spent 1.05 is past the limit");
        assert!(b.reserve(0.0, 5.0).is_ok(), "no limit");
    }

    #[test]
    fn budget_rolls_at_midnight() {
        static DAY: AtomicUsize = AtomicUsize::new(1);
        let b = Arc::new(Budget::with_day(|| 0.0, || format!("d{}", DAY.load(Ordering::SeqCst))));
        b.reserve(1.0, 0.9).unwrap().settle(0.9);
        assert!(b.reserve(1.0, 0.2).is_err());
        DAY.store(2, Ordering::SeqCst);
        assert!(b.reserve(1.0, 0.2).is_ok());
    }

    #[tokio::test]
    async fn concurrent_reservations_never_overspend() {
        let b = Arc::new(Budget::new(|| 0.0));
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let b = b.clone();
            set.spawn(async move {
                let r = b.reserve(1.0, 0.125).ok();
                tokio::task::yield_now().await;
                r.map(|r| r.settle(0.125)).is_some()
            });
        }
        let mut ok = 0;
        while let Some(x) = set.join_next().await {
            ok += x.unwrap() as usize;
        }
        assert_eq!(ok, 8);
        assert!(b.usage().0 <= 1.0 + 1e-9);
    }

    #[test]
    fn memory_cache_expires_and_is_bounded() {
        let t0 = std::time::Instant::now();
        let mut m = MemCache::new(3);
        let r = |t: &str| AiReport { text: t.into(), ..Default::default() };
        m.put("a".into(), r("a"), Some(Duration::from_secs(10)), t0);
        assert_eq!(m.get("a", t0 + Duration::from_secs(9)).unwrap().text, "a");
        assert!(m.get("a", t0 + Duration::from_secs(10)).is_none(), "expired");
        assert!(m.is_empty(), "an expired entry is dropped on read");
        for k in ["b", "c", "d", "e"] {
            m.put(k.into(), r(k), None, t0);
        }
        assert_eq!(m.len(), 3);
        assert!(m.get("b", t0).is_none(), "the oldest is evicted");
        assert_eq!(m.get("e", t0 + Duration::from_secs(1_000_000)).unwrap().text, "e", "no TTL = kept");
    }

    #[test]
    fn strict_json_or_nothing() {
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(deny_unknown_fields)]
        struct T {
            veto: bool,
            conviction: f64,
        }
        assert_eq!(parse_strict::<T>("```json\n{\"veto\": false, \"conviction\": 0.7}\n```"), Some(T { veto: false, conviction: 0.7 }));
        assert_eq!(parse_strict::<T>("{\"veto\": false}"), None);
        assert_eq!(parse_strict::<T>("{\"veto\": false, \"conviction\": 0.7, \"size\": 2}"), None);
        assert_eq!(parse_strict::<T>("I think yes"), None);
    }

    #[tokio::test]
    async fn priority_queue_runs_urgent_first_within_the_limit() {
        let s = Arc::new(Slots::new(1));
        let order = Arc::new(Mutex::new(vec![]));
        let first = s.acquire(Priority::Normal).await;
        let mut hs = vec![];
        for (p, name) in [(Priority::Batch, "batch"), (Priority::Normal, "normal"), (Priority::Urgent, "urgent")] {
            let (s, order) = (s.clone(), order.clone());
            hs.push(tokio::spawn(async move {
                let _g = s.acquire(p).await;
                order.lock().unwrap().push(name);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(s.load(), (1, 3));
        drop(first);
        for h in hs {
            h.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec!["urgent", "normal", "batch"]);
        assert_eq!(s.load(), (0, 0));
    }

    #[tokio::test]
    async fn a_cancelled_waiter_leaves_the_queue() {
        let s = Slots::new(1);
        let g = s.acquire(Priority::Normal).await;
        assert!(tokio::time::timeout(Duration::from_millis(10), s.acquire(Priority::Urgent)).await.is_err());
        assert_eq!(s.load(), (1, 0));
        drop(g);
        let _g2 = tokio::time::timeout(Duration::from_millis(100), s.acquire(Priority::Batch)).await.expect("slot free");
    }

    #[tokio::test]
    async fn gateway_caches_on_features_times_out_and_routes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let ag = crate::config::AgentsCfg { llm_timeout_s: 1, ..Default::default() };
        let g = mock("{\"veto\": false, \"conviction\": 0.5}", 0, calls.clone(), &ag);
        let req = LlmRequest::tag("review", "AAPL", json!({ "setup": "orb", "as_of": 1 }), "sys", "user 1".into());
        let a = g.ask(&req).await.unwrap();
        assert_eq!(a.model, "claude-haiku-5-5");
        let again = LlmRequest { features: json!({ "setup": "orb", "as_of": 2 }), user: "user 2 (new time)".into(), ..req.clone() };
        assert!(g.ask(&again).await.unwrap().cached);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(g.route(Tier::Deep, "postmortem").model, "claude-opus-5-5");

        // Slow model: a timeout is no input.
        let slow = mock("{}", 3_000, Arc::new(AtomicUsize::new(0)), &ag);
        let t = std::time::Instant::now();
        assert!(slow.ask(&LlmRequest { cache: CacheFor::Never, ..req.clone() }).await.is_none());
        assert!(t.elapsed() < Duration::from_millis(2_000));

        // Unparseable answers are None and not cached.
        let bad_calls = Arc::new(AtomicUsize::new(0));
        let bad = mock("maybe", 0, bad_calls.clone(), &ag);
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct V {
            veto: bool,
        }
        assert!(bad.ask_json::<V>(&req, |_| true).await.is_none());
        assert!(bad.ask_json::<V>(&req, |_| true).await.is_none());
        assert_eq!(bad_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn gateway_respects_its_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let call: Completer = Arc::new(move |o: AiOptions, _s, _u| {
            let c = c2.clone();
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(AiReport { text: "x".into(), model: o.model, cost_usd: 0.6, ..Default::default() })
            })
        });
        let ag = crate::config::AgentsCfg::default();
        let o = AiOptions { model: "unknown-local".into(), ..Default::default() };
        let g = Gateway::new(o.clone(), o, 1.0, &ag, call, true, Arc::new(Budget::new(|| 0.0)));
        let req = LlmRequest { cache: CacheFor::Never, ..LlmRequest::tag("t", "X", json!({}), "s", "u".into()) };
        assert!(g.ask(&req).await.is_some());
        assert!(g.ask(&req).await.is_some());
        assert!(g.ask(&req).await.is_none(), "1.20 spent ≥ 1.00");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
