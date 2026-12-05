//! Claude AI analyst. Calls the Claude API (Messages, raw HTTP) with web search so it can
//! read what investors are saying, plus an installed Claude skill as extra instructions.
//! Falls back to the Claude Code CLI when no API credentials are set up.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
const API_URL: &str = "https://api.anthropic.com/v1/messages";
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
}

pub struct AiOptions {
    pub model: String,
    pub effort: String,
    pub web_search: bool,
}

impl Default for AiOptions {
    fn default() -> Self {
        Self { model: DEFAULT_MODEL.into(), effort: "medium".into(), web_search: true }
    }
}

const ANALYST_SYSTEM: &str = "You are a disciplined equity trading analyst working inside tvscan, a scanner for S&P 500 and \
NASDAQ-100 stocks. You receive a live data snapshot (price, indicators, a rule-based breakout signal, support/resistance, \
avoid zones, headlines, analyst consensus). Check what investors and analysts are currently saying with web search when it \
is available, and cite what you use. Be concrete and brief. Never claim certainty; this is research, not financial advice. \
Start your answer with exactly one line: `VERDICT: BUY`, `VERDICT: SELL`, `VERDICT: WAIT` or `VERDICT: AVOID`, then these \
sections as short markdown: **Setup** (trend + breakout status), **Levels** (entry, stop, target, where to avoid), \
**Catalysts**, **Investor sentiment**, **Risks / invalidation**.";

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
    match credential() {
        Some(cred) => call_api(http, &cred, opts, &system, &user).await,
        None => call_cli(&system, &user).await,
    }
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
            "system": system,
            "messages": messages,
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        let mut req = http
            .post(API_URL)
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
        bail!("Claude CLI failed: {}{}", text, err.trim());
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
    match credential() {
        Some(cred) => call_api(http, &cred, opts, system, &user).await,
        None => call_cli(system, &user).await,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn verdict() {
        assert_eq!(super::verdict_of("VERDICT: BUY\nrest"), "BUY");
        assert_eq!(super::verdict_of("**VERDICT: AVOID**"), "AVOID");
    }
}
