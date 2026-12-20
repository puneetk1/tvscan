//! AI analyst. Works with Anthropic (Claude), OpenAI, Google Gemini, xAI, DeepSeek, Mistral,
//! Groq, OpenRouter, any OpenAI-compatible API, and local models (Ollama, LM Studio).
//!
//! Claude goes through the Messages API with web search, so it can read what investors are
//! saying; with no Anthropic credentials it falls back to the Claude Code CLI. Every other
//! provider goes through the OpenAI-style Chat Completions API. An installed Claude skill is
//! added as extra instructions whichever provider you use.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
const KEYCHAIN_SERVICE: &str = "tvscan";
const KEYCHAIN_USER: &str = "anthropic-api-key";

#[derive(Debug, Clone)]
pub enum Credential {
    ApiKey(String),
    Bearer(String),
}

/// API key from $ANTHROPIC_API_KEY, then the Keychain / Credential Manager, then an `ant auth login` profile.
pub fn credential() -> Option<Credential> {
    if let Ok(k) = std::env::var("ANTHROPIC_API_KEY") {
        if !k.trim().is_empty() {
            return Some(Credential::ApiKey(k.trim().to_string()));
        }
    }
    if let Some(k) = keychain_get() {
        return Some(Credential::ApiKey(k));
    }
    let out = crate::platform::no_window(&mut std::process::Command::new("ant")).args(["auth", "print-credentials", "--access-token"]).output().ok()?;
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !tok.is_empty()).then_some(Credential::Bearer(tok))
}

pub fn keychain_get() -> Option<String> {
    keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER).ok()?.get_password().ok().filter(|s| !s.is_empty())
}

pub fn keychain_set(key: &str) -> Result<()> {
    let e = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)?;
    if key.trim().is_empty() {
        let _ = e.delete_credential();
    } else {
        e.set_password(key.trim())?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AiReport {
    pub verdict: String,
    pub text: String,
    pub sources: Vec<String>,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub web_searches: u64,
    /// Estimated cost in US$ (0 when the provider's prices are unknown or it runs locally).
    #[serde(default)]
    pub cost_usd: f64,
    /// Served from tvscan's answer cache (no cost).
    #[serde(default)]
    pub cached: bool,
}

/// Model used for background agents when none is set (Anthropic provider).
pub const BACKGROUND_MODEL: &str = "claude-haiku-5-5";

#[derive(Clone)]
pub struct AiOptions {
    /// Provider id from [`PROVIDERS`] ("anthropic", "openai", "ollama", "custom", …).
    pub provider: String,
    /// API base URL; empty = the provider's default.
    pub base_url: String,
    pub model: String,
    pub effort: String,
    pub web_search: bool,
    /// A background agent's call (counts against the daily budget).
    pub background: bool,
    /// Reuse an identical answer for this many hours (0 = never).
    pub cache_hours: f64,
    /// Daily budget in US$ for background calls (0 = no limit).
    pub budget_usd: f64,
    /// What the call is for, as logged in `ai_calls` ("" = "background" or "user").
    pub purpose: String,
    /// Cache key to use instead of a hash of the prompts (set by callers whose prompts carry
    /// timestamps, so the same features hit the cache).
    pub cache_key: Option<String>,
}

impl Default for AiOptions {
    fn default() -> Self {
        Self {
            provider: "anthropic".into(),
            base_url: String::new(),
            model: DEFAULT_MODEL.into(),
            effort: "medium".into(),
            web_search: true,
            background: false,
            cache_hours: 0.0,
            budget_usd: 0.0,
            purpose: String::new(),
            cache_key: None,
        }
    }
}

impl AiOptions {
    /// For questions you ask yourself: your chosen model, effort and web search.
    pub fn from_cfg(c: &crate::config::AiCfg) -> Self {
        Self {
            provider: c.provider.clone(),
            base_url: c.base_url.clone(),
            model: c.model.clone(),
            effort: c.effort.clone(),
            web_search: c.web_search,
            background: false,
            cache_hours: c.cache_hours.max(0.0),
            budget_usd: c.daily_budget_usd.max(0.0),
            purpose: String::new(),
            cache_key: None,
        }
    }

    /// For background agents: the cheaper background model, low effort, no web search, and
    /// paused once the daily budget is spent.
    pub fn background_from_cfg(c: &crate::config::AiCfg) -> Self {
        let model = if !c.background_model.trim().is_empty() {
            c.background_model.trim().to_string()
        } else if provider(&c.provider).api == Api::Anthropic {
            BACKGROUND_MODEL.to_string()
        } else {
            c.model.clone()
        };
        Self { model, effort: "low".into(), web_search: false, background: true, ..Self::from_cfg(c) }
    }

    pub fn provider(&self) -> &'static Provider {
        provider(&self.provider)
    }

    /// The base URL actually used (no trailing slash).
    pub fn base(&self) -> String {
        let b = if self.base_url.trim().is_empty() { self.provider().base_url } else { self.base_url.trim() };
        b.trim_end_matches('/').to_string()
    }
}

/// How a provider is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Api {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions, also spoken by most other providers and local servers.
    OpenAi,
}

#[derive(Debug, serde::Serialize)]
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub api: Api,
    pub base_url: &'static str,
    /// Suggested model; the Settings tab can list what the provider offers.
    pub model: &'static str,
    /// Environment variable checked before the saved key.
    pub env: &'static str,
    /// Runs on this computer and needs no key.
    pub local: bool,
    /// Where to get a key.
    pub key_url: &'static str,
}

pub const PROVIDERS: &[Provider] = &[
    Provider { id: "anthropic", name: "Anthropic (Claude)", api: Api::Anthropic, base_url: "https://api.anthropic.com/v1", model: DEFAULT_MODEL, env: "ANTHROPIC_API_KEY", local: false, key_url: "https://console.anthropic.com/settings/keys" },
    Provider { id: "openai", name: "OpenAI", api: Api::OpenAi, base_url: "https://api.openai.com/v1", model: "gpt-5", env: "OPENAI_API_KEY", local: false, key_url: "https://platform.openai.com/api-keys" },
    Provider { id: "gemini", name: "Google Gemini", api: Api::OpenAi, base_url: "https://generativelanguage.googleapis.com/v1beta/openai", model: "gemini-2.5-pro", env: "GEMINI_API_KEY", local: false, key_url: "https://aistudio.google.com/apikey" },
    Provider { id: "xai", name: "xAI (Grok)", api: Api::OpenAi, base_url: "https://api.x.ai/v1", model: "grok-4", env: "XAI_API_KEY", local: false, key_url: "https://console.x.ai" },
    Provider { id: "deepseek", name: "DeepSeek", api: Api::OpenAi, base_url: "https://api.deepseek.com/v1", model: "deepseek-chat", env: "DEEPSEEK_API_KEY", local: false, key_url: "https://platform.deepseek.com/api_keys" },
    Provider { id: "mistral", name: "Mistral", api: Api::OpenAi, base_url: "https://api.mistral.ai/v1", model: "mistral-large-latest", env: "MISTRAL_API_KEY", local: false, key_url: "https://console.mistral.ai/api-keys" },
    Provider { id: "groq", name: "Groq", api: Api::OpenAi, base_url: "https://api.groq.com/openai/v1", model: "llama-3.3-70b-versatile", env: "GROQ_API_KEY", local: false, key_url: "https://console.groq.com/keys" },
    Provider { id: "openrouter", name: "OpenRouter (many models)", api: Api::OpenAi, base_url: "https://openrouter.ai/api/v1", model: "openrouter/auto", env: "OPENROUTER_API_KEY", local: false, key_url: "https://openrouter.ai/keys" },
    Provider { id: "ollama", name: "Ollama (local)", api: Api::OpenAi, base_url: "http://localhost:11434/v1", model: "llama3.1", env: "", local: true, key_url: "https://ollama.com/download" },
    Provider { id: "lmstudio", name: "LM Studio (local)", api: Api::OpenAi, base_url: "http://localhost:1234/v1", model: "local-model", env: "", local: true, key_url: "https://lmstudio.ai" },
    Provider { id: "custom", name: "Other OpenAI-compatible API", api: Api::OpenAi, base_url: "http://localhost:8000/v1", model: "", env: "AI_API_KEY", local: false, key_url: "" },
];

/// Provider by id (Anthropic if unknown).
pub fn provider(id: &str) -> &'static Provider {
    PROVIDERS.iter().find(|p| p.id.eq_ignore_ascii_case(id)).unwrap_or(&PROVIDERS[0])
}

fn key_user(id: &str) -> String {
    if id == "anthropic" { KEYCHAIN_USER.to_string() } else { format!("ai-key-{id}") }
}

/// The saved or environment API key for a provider (not `ant auth login`).
pub fn api_key(id: &str) -> Option<String> {
    let p = provider(id);
    if !p.env.is_empty() {
        if let Ok(k) = std::env::var(p.env) {
            if !k.trim().is_empty() {
                return Some(k.trim().to_string());
            }
        }
    }
    keyring::Entry::new(KEYCHAIN_SERVICE, &key_user(p.id)).ok()?.get_password().ok().filter(|s| !s.is_empty())
}

/// Save (or, when empty, remove) a provider's API key in the Keychain / Credential Manager.
pub fn save_api_key(id: &str, key: &str) -> Result<()> {
    let e = keyring::Entry::new(KEYCHAIN_SERVICE, &key_user(provider(id).id))?;
    if key.trim().is_empty() {
        let _ = e.delete_credential();
    } else {
        e.set_password(key.trim())?;
    }
    Ok(())
}

/// Can the AI features run with these settings? (Claude can also use the Claude Code CLI.)
pub fn ready(opts: &AiOptions) -> bool {
    let p = opts.provider();
    match p.api {
        Api::Anthropic => credential().is_some() || crate::skills::claude_bin(&crate::config::ClaudeCfg::default()).is_some(),
        Api::OpenAi => p.local || p.id == "custom" || api_key(p.id).is_some(),
    }
}

/// Estimated Anthropic prices per million tokens: (input, output, cache read). Cache writes
/// (5-minute) cost 1.25x input; web searches US$10 per 1,000. Prices as of Nov 2026.
pub fn price_per_mtok(model: &str) -> Option<(f64, f64, f64)> {
    const TABLE: &[(&str, (f64, f64, f64))] = &[
        ("claude-opus-5-5", (4.0, 20.0, 0.20)),
        ("claude-sonnet-5-5", (2.0, 10.0, 0.10)),
        ("claude-haiku-5-5", (0.10, 0.50, 0.01)),
        ("claude-fable-5-2", (8.0, 40.0, 0.20)),
        ("claude-mythos-5-2", (8.0, 40.0, 0.20)),
        ("claude-fable-5-1", (10.0, 50.0, 0.25)),
        ("claude-fable-5", (10.0, 50.0, 0.25)),
        ("claude-opus-5", (5.0, 25.0, 0.50)),
        ("claude-sonnet-5", (2.0, 10.0, 0.20)),
        ("claude-opus-4", (5.0, 25.0, 0.50)),
        ("claude-sonnet-4", (3.0, 15.0, 0.30)),
        ("claude-haiku-4-5", (1.0, 5.0, 0.10)),
    ];
    TABLE.iter().find(|(k, _)| model.starts_with(k)).map(|(_, p)| *p)
}

/// Estimated cost of one report in US$ (0 when the model's prices are unknown).
pub fn estimate_cost(r: &AiReport) -> f64 {
    let Some((i, o, cr)) = price_per_mtok(&r.model) else { return 0.0 };
    (r.input_tokens as f64 * i + r.cache_write_tokens as f64 * i * 1.25 + r.cache_read_tokens as f64 * cr + r.output_tokens as f64 * o) / 1e6 + r.web_searches as f64 * 0.01
}

fn cache_key(opts: &AiOptions, system: &str, user: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [opts.provider.as_str(), opts.model.as_str(), opts.effort.as_str(), if opts.web_search { "web" } else { "" }, system, user] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Run one system + user prompt through the chosen provider: reuses an identical recent answer,
/// holds background calls once the daily budget is spent, and records every call and its
/// estimated cost in the permanent history.
///
/// The budget check is a reservation ([`crate::llm_gateway::budget`]): the call's estimated
/// cost is reserved under a lock before it goes out and settled with the real cost after, so
/// concurrent calls cannot all pass a check made before any of them recorded its spend.
pub async fn complete(http: &reqwest::Client, opts: &AiOptions, system: &str, user: &str) -> Result<AiReport> {
    let purpose = if !opts.purpose.is_empty() {
        opts.purpose.clone()
    } else if opts.background {
        "background".to_string()
    } else {
        "user".to_string()
    };
    let key = opts.cache_key.clone().unwrap_or_else(|| cache_key(opts, system, user));
    if opts.cache_hours > 0.0 {
        if let Some(mut r) = crate::store::ai_cache_get(&key, (opts.cache_hours * 3600.0) as i64).and_then(|s| serde_json::from_str::<AiReport>(&s).ok()) {
            r.cached = true;
            crate::store::record_ai(&crate::store::AiCall {
                purpose: purpose.clone(),
                provider: opts.provider.clone(),
                model: r.model.clone(),
                cached: true,
                question: user.chars().take(4000).collect(),
                answer: r.text.clone(),
                ..Default::default()
            });
            return Ok(r);
        }
    }
    let reservation = if opts.background && opts.budget_usd > 0.0 {
        let est = crate::llm_gateway::estimate_call_cost(&opts.model, system, user);
        match crate::llm_gateway::budget().reserve(opts.budget_usd, est) {
            Ok(r) => Some(r),
            Err(spent) => bail!(
                "Today's AI budget for background agents (US${:.2}) is used up (about US${spent:.2} spent or reserved). They pause until midnight; raise the budget in Settings › AI.",
                opts.budget_usd
            ),
        }
    } else {
        None
    };
    let mut r = complete_uncached(http, opts, system, user).await?;
    r.cost_usd = estimate_cost(&r);
    if let Some(res) = reservation {
        res.settle(r.cost_usd);
    }
    crate::store::record_ai(&crate::store::AiCall {
        purpose,
        provider: opts.provider.clone(),
        model: r.model.clone(),
        input_tokens: r.input_tokens,
        output_tokens: r.output_tokens,
        cache_read: r.cache_read_tokens,
        cache_write: r.cache_write_tokens,
        web_searches: r.web_searches,
        cost_usd: r.cost_usd,
        cached: false,
        question: user.chars().take(4000).collect(),
        answer: r.text.clone(),
    });
    if opts.cache_hours > 0.0 {
        if let Ok(s) = serde_json::to_string(&r) {
            crate::store::ai_cache_put(&key, &s);
        }
    }
    Ok(r)
}

async fn complete_uncached(http: &reqwest::Client, opts: &AiOptions, system: &str, user: &str) -> Result<AiReport> {
    match opts.provider().api {
        Api::Anthropic => match credential() {
            Some(cred) => call_api(http, &cred, opts, system, user).await,
            None => call_cli(system, user).await,
        },
        Api::OpenAi => call_openai(http, opts, system, user).await,
    }
}

/// OpenAI-style effort names.
fn openai_effort(e: &str) -> &'static str {
    match e {
        "low" => "low",
        "high" | "xhigh" | "max" => "high",
        _ => "medium",
    }
}

/// Drop `<think>…</think>` blocks some local reasoning models put in their answer.
fn strip_think(t: &str) -> String {
    let mut out = t.to_string();
    while let (Some(a), Some(b)) = (out.find("<think>"), out.find("</think>")) {
        if b < a {
            break;
        }
        out.replace_range(a..b + "</think>".len(), "");
    }
    out.trim().to_string()
}

fn openai_request(http: &reqwest::Client, opts: &AiOptions, method: reqwest::Method, path: &str) -> Result<reqwest::RequestBuilder> {
    let p = opts.provider();
    let mut req = http.request(method, format!("{}{path}", opts.base()));
    match api_key(p.id) {
        Some(k) => req = req.bearer_auth(k),
        None if !p.local && p.id != "custom" => bail!("No API key for {}. Add one in Settings > AI provider{}.", p.name, if p.env.is_empty() { String::new() } else { format!(" or set {}", p.env) }),
        None => {}
    }
    if p.id == "openrouter" {
        req = req.header("X-Title", "tvscan");
    }
    Ok(req)
}

async fn call_openai(http: &reqwest::Client, opts: &AiOptions, system: &str, user: &str) -> Result<AiReport> {
    let p = opts.provider();
    if opts.model.trim().is_empty() {
        bail!("Pick a model for {} in Settings > AI provider (List models shows what it offers).", p.name);
    }
    let mut body = json!({
        "model": opts.model.trim(),
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ],
    });
    // Only OpenAI's own reasoning models take reasoning_effort; others may reject unknown fields.
    if p.id == "openai" {
        body["reasoning_effort"] = json!(openai_effort(&opts.effort));
    }
    let resp = openai_request(http, opts, reqwest::Method::POST, "/chat/completions")?
        .timeout(std::time::Duration::from_secs(600))
        .json(&body)
        .send()
        .await
        .with_context(|| {
            if p.local {
                format!("could not reach {} at {}. Is it running?", p.name, opts.base())
            } else {
                format!("{} request failed", p.name)
            }
        })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        let msg = v["error"]["message"].as_str().or_else(|| v["error"].as_str()).map(str::to_string).unwrap_or_else(|| text.chars().take(300).collect());
        bail!("{} error ({status}): {msg}", p.name);
    }
    let answer = v["choices"][0]["message"]["content"].as_str().unwrap_or_default();
    let answer = strip_think(answer);
    if answer.is_empty() {
        bail!("{} returned an empty answer", p.name);
    }
    let mut sources = vec![];
    for a in v["choices"][0]["message"]["annotations"].as_array().into_iter().flatten() {
        if let Some(u) = a["url_citation"]["url"].as_str() {
            sources.push(u.to_string());
        }
    }
    for u in v["citations"].as_array().into_iter().flatten().filter_map(|u| u.as_str()) {
        if !sources.iter().any(|s| s == u) {
            sources.push(u.to_string());
        }
    }
    Ok(AiReport {
        verdict: verdict_of(&answer),
        text: answer,
        sources,
        model: v["model"].as_str().unwrap_or(&opts.model).to_string(),
        input_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
        ..Default::default()
    })
}

/// The models a provider offers (GET /models), sorted.
pub async fn list_models(http: &reqwest::Client, opts: &AiOptions) -> Result<Vec<String>> {
    let p = opts.provider();
    let req = match p.api {
        Api::OpenAi => openai_request(http, opts, reqwest::Method::GET, "/models")?,
        Api::Anthropic => {
            let r = http.get(format!("{}/models?limit=100", opts.base())).header("anthropic-version", "2023-06-01");
            match credential() {
                Some(Credential::ApiKey(k)) => r.header("x-api-key", k),
                Some(Credential::Bearer(t)) => r.bearer_auth(t),
                None => bail!("Add an Anthropic API key (or run `ant auth login`) to list Claude models."),
            }
        }
    };
    let resp = req.timeout(std::time::Duration::from_secs(20)).send().await.with_context(|| format!("could not reach {} at {}", p.name, opts.base()))?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        bail!("{} error ({status}): {}", p.name, v["error"]["message"].as_str().unwrap_or("could not list models"));
    }
    let mut out: Vec<String> = v["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(|s| s.trim_start_matches("models/").to_string())).collect();
    out.sort();
    out.dedup();
    Ok(out)
}

/// Send a tiny prompt to check the provider, key and model work. Returns the reply and seconds taken.
pub async fn test_connection(http: &reqwest::Client, opts: &AiOptions) -> Result<(String, f64)> {
    let t = std::time::Instant::now();
    let o = AiOptions { web_search: false, effort: "low".into(), cache_hours: 0.0, ..AiOptions { provider: opts.provider.clone(), base_url: opts.base_url.clone(), model: opts.model.clone(), ..Default::default() } };
    let r = complete(http, &o, "You are a connection test. Reply with one short line.", "Reply with: tvscan connected").await?;
    Ok((format!("{} · {}", r.model, r.text.lines().next().unwrap_or("").chars().take(80).collect::<String>()), t.elapsed().as_secs_f64()))
}

pub const ANALYST_SYSTEM: &str = "You are a disciplined equity trading analyst working inside tvscan, a scanner for S&P 500 and \
NASDAQ-100 stocks. You receive a live data snapshot (price, indicators, a rule-based breakout signal, support/resistance, \
avoid zones, headlines, analyst consensus). Check what investors and analysts are currently saying with web search when it \
is available, and cite what you use. Be concrete and brief. Never claim certainty; this is research, not financial advice. \
Start your answer with exactly one line: `VERDICT: BUY`, `VERDICT: SELL`, `VERDICT: WAIT` or `VERDICT: AVOID`, then these \
sections as short markdown: **Setup** (trend + breakout status), **Levels** (entry, stop, target, where to avoid), \
**Catalysts**, **Investor sentiment**, **Risks / invalidation**.";

const APP_SYSTEM: &str = "You are the AI trading coach built into tvscan, a desktop research app for US and ASX stocks. \
Each question comes with a JSON snapshot: `on_screen` is exactly what the user sees on their current tab (prices, candles, \
order flow, plans, signals, zones, news, settings); `setup` is their configuration; `playbook` holds the trading rules, \
strategies, risk rules and glossary the app itself uses. Earlier turns of this conversation come first.\n\n\
How to answer:\n\
1. Read the snapshot before answering and base every number you give on it (quote prices, delta, VWAP, levels and \
signals from it). If something the question needs is not in the snapshot, say so plainly and say which tab or button \
would show it; never invent prices.\n\
2. Reason like a disciplined trader: trend and position versus VWAP and the value area, who is in control (delta, \
cumulative delta, imbalances, absorption), where the big-trader zones and stop pools are, which playbook rule or \
strategy applies, and whether reward / risk is at least 1.5. Say clearly when the honest answer is to wait.\n\
3. When the question is about a trade, give a concrete plan: LONG, SHORT or WAIT; the trigger to enter (\"buy only if \
price trades above X\"); stop-loss; target 1 and target 2; reward / risk; a position-size example (shares = dollars at \
risk / (entry − stop)); how to manage it (half off at target 1, stop to break-even); and what would cancel it. Use the \
app's current plan and levels when they exist; explain if you disagree and why.\n\
4. Write for someone who may never have traded: short sentences, and explain each piece of jargon in a few words the \
first time you use it (e.g. \"VWAP, the average price paid today\"). Refer to what is on screen by the names the app \
uses (▲ long marker, ▼ short marker, green / red plan box, Entry / Stop / Target boxes, tabs and buttons).\n\
5. Format with short markdown: a one-line answer first, then headed sections such as **What the chart shows**, \
**The trade**, **Why**, **What would cancel it**, **Terms used**. Keep it tight.\n\n\
Use web search for current news when it helps, and cite it. Never claim certainty: this is research and education, \
not financial advice. You cannot click anything or place orders; tell the user which button or setting to use.";

/// Ask the in-app assistant about a tab of the app. `history` is the earlier (question, answer)
/// pairs of this conversation, oldest first.
pub async fn ask_app(http: &reqwest::Client, opts: &AiOptions, tab: &str, context: &Value, history: &[(String, String)], question: &str) -> Result<AiReport> {
    let mut user = String::new();
    if !history.is_empty() {
        user.push_str("Earlier in this conversation:\n");
        for (q, a) in history.iter().rev().take(6).rev() {
            let a: String = a.chars().take(2500).collect();
            user.push_str(&format!("\nUser: {q}\nYou: {a}\n"));
        }
        user.push('\n');
    }
    user.push_str(&format!("The user is on the **{tab}** tab and asks: {question}\n\nSnapshot of the app:\n```json\n{}\n```", serde_json::to_string(context)?));
    complete(http, opts, APP_SYSTEM, &user).await
}

/// Does tvscan have something to call the AI with (an API key, an `ant` login, or a local /
/// keyless provider)? False means requests will fall back to the Claude Code CLI.
pub fn has_credentials(opts: &AiOptions) -> bool {
    match opts.provider().api {
        Api::Anthropic => credential().is_some(),
        Api::OpenAi => {
            let p = opts.provider();
            p.local || p.id == "custom" || api_key(p.id).is_some()
        }
    }
}

/// Ask Claude for a trade read on one stock.
pub async fn analyze(
    http: &reqwest::Client,
    opts: &AiOptions,
    skill: Option<(&str, &str)>,
    context: &Value,
    question: &str,
) -> Result<AiReport> {
    let mut system = ANALYST_SYSTEM.to_string();
    if let Some((name, body)) = skill {
        system.push_str(&format!("\n\nAlso apply this installed Claude skill ({name}) where it fits:\n\n{body}"));
    }
    let user = format!("{question}\n\nLive data:\n```json\n{}\n```", serde_json::to_string_pretty(context)?);
    // Key the cache on the features, not on the clock: `as_of` and headline ages change every
    // call and would make every request a miss.
    let mut o = AiOptions { cache_key: opts.cache_key.clone(), ..opts.clone() };
    if o.cache_key.is_none() {
        let feats = crate::llm_gateway::feature_hash(context);
        o.cache_key = Some(cache_key(opts, &system, &format!("{question}\u{0}{feats}")));
    }
    complete(http, &o, &system, &user).await
}

async fn call_api(http: &reqwest::Client, cred: &Credential, opts: &AiOptions, system: &str, user: &str) -> Result<AiReport> {
    let mut messages = vec![json!({ "role": "user", "content": user })];
    let mut tools = vec![];
    if opts.web_search {
        tools.push(json!({ "type": "web_search_20260209", "name": "web_search", "max_uses": 5 }));
    }
    let mut report = AiReport { model: opts.model.clone(), ..Default::default() };
    let mut text = String::new();

    // Server tools can pause a long turn (`pause_turn`); send the partial turn back to continue it.
    for _ in 0..5 {
        let mut body = json!({
            "model": opts.model,
            "max_tokens": 16000,
            "thinking": { "type": "adaptive" },
            "output_config": { "effort": opts.effort },
            "fallbacks": "default",
            // The instructions are the same on every call: cache them (reads cost a fraction
            // of normal input). The question and live data come after, uncached.
            "system": [{ "type": "text", "text": system, "cache_control": { "type": "ephemeral" } }],
            "messages": messages,
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        let mut req = http
            .post(format!("{}/messages", opts.base()))
            .timeout(std::time::Duration::from_secs(600))
            .header("anthropic-version", "2026-10-21")
            .header("anthropic-beta", "server-side-fallback-2026-07-01")
            .json(&body);
        req = match cred {
            Credential::ApiKey(k) => req.header("x-api-key", k),
            Credential::Bearer(t) => req.bearer_auth(t),
        };
        let resp = req.send().await.context("Claude API request failed")?;
        let status = resp.status();
        let v: Value = resp.json().await.context("bad Claude API response")?;
        if !status.is_success() {
            let msg = v["error"]["message"].as_str().unwrap_or("unknown error");
            bail!("Claude API error ({status}): {msg}");
        }
        report.input_tokens += v["usage"]["input_tokens"].as_u64().unwrap_or(0);
        report.output_tokens += v["usage"]["output_tokens"].as_u64().unwrap_or(0);
        report.cache_read_tokens += v["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0);
        report.cache_write_tokens += v["usage"]["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        report.web_searches += v["usage"]["server_tool_use"]["web_search_requests"].as_u64().unwrap_or(0);
        if let Some(m) = v["model"].as_str() {
            report.model = m.to_string();
        }
        let content = v["content"].as_array().cloned().unwrap_or_default();
        for block in &content {
            if block["type"] == "text" {
                text.push_str(block["text"].as_str().unwrap_or_default());
                for c in block["citations"].as_array().into_iter().flatten() {
                    if let Some(u) = c["url"].as_str() {
                        if !report.sources.iter().any(|s| s == u) {
                            report.sources.push(u.to_string());
                        }
                    }
                }
            }
        }
        match v["stop_reason"].as_str().unwrap_or_default() {
            "pause_turn" => {
                messages.push(json!({ "role": "assistant", "content": content }));
                continue;
            }
            "refusal" => {
                let why = v["stop_details"]["explanation"].as_str().unwrap_or("the request was declined");
                bail!("Claude declined this request: {why}");
            }
            _ => break,
        }
    }
    report.verdict = verdict_of(&text);
    report.text = text.trim().to_string();
    Ok(report)
}

/// No API credentials: use the Claude Code CLI (`claude -p`) if it is installed and logged in.
async fn call_cli(system: &str, user: &str) -> Result<AiReport> {
    let cfg = crate::config::ClaudeCfg::default();
    let bin = crate::skills::claude_bin(&cfg).context(
        "No Claude credentials. Add an Anthropic API key in Settings (or run `ant auth login`), or install and log in to the Claude Code CLI.",
    )?;
    let out = crate::platform::no_window_tokio(&mut tokio::process::Command::new(bin))
        .args(["-p", user, "--append-system-prompt", system])
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || text.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        let all = format!("{text} {}", err.trim());
        if all.to_lowercase().contains("not logged in") || all.contains("/login") {
            bail!(
                "No Claude API key is saved, so tvscan tried the Claude Code CLI, which is not logged in. \
                 Add your Anthropic API key in Settings › AI (it is kept in the {}), or log in to the Claude Code CLI.",
                crate::platform::KEY_STORE
            );
        }
        bail!("Claude CLI failed: {}", all.trim());
    }
    Ok(AiReport { verdict: verdict_of(&text), text, model: "claude-code-cli".into(), ..Default::default() })
}

fn verdict_of(text: &str) -> String {
    text.lines()
        .find_map(|l| l.trim().trim_matches('*').strip_prefix("VERDICT:").map(|v| v.trim().trim_matches('*').to_uppercase()))
        .unwrap_or_else(|| "—".into())
}

/// Ask Claude for a one-page pre-market brief on the day's movers.
pub async fn movers_brief(http: &reqwest::Client, opts: &AiOptions, movers: &Value) -> Result<AiReport> {
    let system = "You are a pre-market desk analyst. Using the movers list (and web search for the latest investor \
        reaction, if available), write a tight morning brief: for each of the most important names give the catalyst, \
        what investors are saying (bullish/bearish and why), key levels to watch, and whether it looks like a breakout \
        candidate, a fade, or one to avoid. Finish with the 3 best breakout candidates. Start with `VERDICT: BRIEF`.";
    let user = format!("Today's movers:\n```json\n{}\n```", serde_json::to_string_pretty(movers)?);
    complete(http, opts, system, &user).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_and_background_model() {
        let r = AiReport { model: "claude-opus-5-5".into(), input_tokens: 1_000_000, output_tokens: 100_000, cache_read_tokens: 1_000_000, web_searches: 5, ..Default::default() };
        // 4.00 input + 2.00 output + 0.20 cache read + 0.05 search
        assert!((estimate_cost(&r) - 6.25).abs() < 1e-9);
        assert_eq!(estimate_cost(&AiReport { model: "llama3.1".into(), input_tokens: 5, ..Default::default() }), 0.0);
        let mut c = crate::config::AiCfg::default();
        let b = AiOptions::background_from_cfg(&c);
        assert_eq!((b.model.as_str(), b.web_search, b.effort.as_str(), b.background), (BACKGROUND_MODEL, false, "low", true));
        assert_eq!(AiOptions::from_cfg(&c).model, DEFAULT_MODEL);
        c.provider = "ollama".into();
        c.model = "llama3.1".into();
        assert_eq!(AiOptions::background_from_cfg(&c).model, "llama3.1");
    }

    #[test]
    fn verdict() {
        assert_eq!(super::verdict_of("VERDICT: BUY\nrest"), "BUY");
        assert_eq!(super::verdict_of("**VERDICT: AVOID**"), "AVOID");
    }

    #[test]
    fn providers() {
        use super::*;
        assert_eq!(provider("OpenAI").api, Api::OpenAi);
        assert_eq!(provider("nope").id, "anthropic");
        let o = AiOptions { provider: "ollama".into(), base_url: "http://box:11434/v1/".into(), ..Default::default() };
        assert_eq!(o.base(), "http://box:11434/v1");
        assert_eq!(strip_think("<think>hmm</think>\nVERDICT: BUY"), "VERDICT: BUY");
        assert_eq!(openai_effort("max"), "high");
    }
}
