use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Built-in profile that scans exactly the stocks you added ("My stocks").
pub const MY_STOCKS: &str = "my_stocks";

pub const EXAMPLE_CONFIG: &str = include_str!("../tvscan.example.toml");

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub browser: BrowserCfg,
    #[serde(default)]
    pub claude: ClaudeCfg,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    pub levels: Vec<Level>,
    #[serde(default)]
    pub ai: AiCfg,
    #[serde(default)]
    pub daily: DailyCfg,
    #[serde(default)]
    pub targets: TargetsCfg,
    #[serde(default)]
    pub quant: QuantCfg,
    #[serde(default)]
    pub ibkr: crate::ibkr::IbkrCfg,
    #[serde(default)]
    pub pool: crate::pool::PoolCfg,
    #[serde(default)]
    pub tipranks: crate::tipranks::TipranksCfg,
    #[serde(default)]
    pub broker: BrokerCfg,
    #[serde(default)]
    pub alerts: AlertsCfg,
    #[serde(default)]
    pub algo: AlgoCfg,
    #[serde(default)]
    pub daytrade: crate::daytrade::DayCfg,
    /// Limits shared by the Algo and the Day Trader (see `risk.rs`).
    #[serde(default)]
    pub risk: crate::risk::RiskCfg,
    /// LLM agents (gateway, Catalyst Analyst, Signal Reviewer, post-mortem, research).
    #[serde(default)]
    pub agents: AgentsCfg,
    /// The multi-factor entry score (see `score.rs`): can only skip or shrink an entry.
    #[serde(default)]
    pub score: crate::score::ScoreCfg,
    /// ASX trading: the Day Trader and the algo trade ASX stocks only. Tickers typed without an
    /// exchange (the algo's list, the Day Trader's watch list) mean their ASX listing, and the
    /// Day Trader's mover scan looks at the ASX 300 on Sydney hours.
    #[serde(default)]
    pub asx_mode: bool,
    #[serde(default = "crate::feeds::default_sources")]
    pub news_sources: Vec<crate::feeds::Source>,
    /// "My stocks": tickers you typed in yourself. Scanned on the dashboard (profile
    /// "my_stocks"), planned, included in movers, news and the agent pool.
    #[serde(default)]
    pub watchlist: Vec<String>,
}

impl Config {
    /// My stocks plus the agent pool's own watchlist, without duplicates.
    pub fn my_stocks(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for t in self.watchlist.iter().chain(self.pool.watchlist.iter()) {
            // Keyed by market too: "BHP" (NYSE) and "ASX:BHP" are different stocks.
            let b = crate::market::qsym(t);
            if !b.is_empty() && !out.iter().any(|o| crate::market::qsym(o) == b) {
                out.push(t.trim().to_ascii_uppercase());
            }
        }
        out
    }
}

/// The LLM agents (plan section 2). LLM output can only skip a trade or shrink its size.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentsCfg {
    /// Most LLM calls in flight at once (the gateway's queue holds the rest, urgent first).
    pub llm_concurrency: usize,
    /// Timeout of an in-session LLM tag (catalyst, review), seconds.
    pub llm_timeout_s: u64,
    /// Timeout of a batch call (post-mortem, research rationale), seconds.
    pub llm_batch_timeout_s: u64,
    /// Larger model for the end-of-day post-mortem ("" = the main AI model).
    pub deep_model: String,
    /// Run the Catalyst Analyst (EDGAR 8-Ks + headlines, premarket and in session).
    pub catalyst: bool,
    /// Let the LLM classify catalysts (off: the keyword classifier only).
    pub catalyst_llm: bool,
    /// User-Agent sent to SEC EDGAR. SEC asks for an app name and a contact: put your own
    /// contact here. Empty = EDGAR is not read.
    pub edgar_user_agent: String,
    /// 8-K filings this many days back count as today's catalyst.
    pub edgar_days: u32,
    /// Momentum and gap entries on a name with no catalyst: "shrink" (conviction below),
    /// "veto" (skip), or "off".
    pub no_catalyst: String,
    /// Conviction for momentum entries with no catalyst when `no_catalyst = "shrink"`.
    pub no_catalyst_conviction: f64,
    /// Ask the LLM for a bull/bear check before each entry (can only shrink or skip).
    pub reviewer: bool,
    /// Hard timeout of the review, seconds (on timeout the trade proceeds unchanged).
    pub reviewer_timeout_s: u64,
    /// Most seconds the reviewer may take in one engine pass, all entries together; later
    /// entries in that pass go on without a review.
    pub reviewer_pass_cap_s: u64,
    /// Write the daily post-mortem after the US close.
    pub postmortem: bool,
    /// Let the LLM tag mistakes in the post-mortem (off: code stats only).
    pub postmortem_llm: bool,
    /// Overnight research: rolling live stats, the kill rule and parameter proposals.
    pub research: bool,
    /// Kill rule: live drawdown above this many times the backtest's worst drawdown.
    pub kill_dd_mult: f64,
    /// Kill rule: rolling expectancy over this many live trades below zero.
    pub kill_window: usize,
}

impl Default for AgentsCfg {
    fn default() -> Self {
        Self {
            llm_concurrency: 3,
            llm_timeout_s: 10,
            llm_batch_timeout_s: 180,
            deep_model: String::new(),
            catalyst: true,
            catalyst_llm: true,
            // Empty: EDGAR is off until you add your own contact (SEC asks for one).
            edgar_user_agent: String::new(),
            edgar_days: 3,
            no_catalyst: "shrink".into(),
            no_catalyst_conviction: 0.5,
            reviewer: false,
            reviewer_timeout_s: 10,
            reviewer_pass_cap_s: 20,
            postmortem: true,
            postmortem_llm: true,
            research: true,
            kill_dd_mult: 1.5,
            kill_window: 50,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AiCfg {
    /// anthropic | openai | gemini | xai | deepseek | mistral | groq | openrouter | ollama | lmstudio | custom
    pub provider: String,
    /// API base URL ("" = the provider's default, e.g. http://localhost:11434/v1 for Ollama)
    pub base_url: String,
    /// Model id for that provider
    pub model: String,
    /// low | medium | high | xhigh | max
    pub effort: String,
    /// Let Claude search the web for investor sentiment
    pub web_search: bool,
    /// Installed Claude skill added to the AI analyst's instructions ("" = none)
    pub skill: String,
    /// Background agent: watch the TradingView chart and signal on changes
    pub auto_agent: bool,
    /// How often the agent re-checks the chart symbol (minutes)
    pub agent_interval_min: u64,
    /// Also run a Claude analysis automatically when the agent sees a BUY/SELL signal
    pub agent_uses_claude: bool,
    /// Model for background agents (Agent pool, chart agent). "" = Claude Haiku 5.5 when the
    /// provider is Anthropic, otherwise the main model. Background calls also skip web search
    /// and use low effort.
    pub background_model: String,
    /// Pause background AI calls once today's estimated AI spend reaches this many US$
    /// (0 = no limit). Questions you ask yourself always go through.
    pub daily_budget_usd: f64,
    /// Reuse the answer to an identical AI request for this many hours (0 = never)
    pub cache_hours: f64,
}

impl Default for AiCfg {
    fn default() -> Self {
        Self {
            provider: "anthropic".into(),
            base_url: String::new(),
            model: crate::ai::DEFAULT_MODEL.into(),
            effort: "medium".into(),
            web_search: true,
            skill: "tradingview-breakout-alerts".into(),
            auto_agent: true,
            agent_interval_min: 2,
            agent_uses_claude: false,
            background_model: String::new(),
            daily_budget_usd: 5.0,
            cache_hours: 6.0,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct DailyCfg {
    /// Run the "can move today" scan automatically every weekday
    pub enabled: bool,
    /// Time in New York (HH:MM)
    pub time_et: String,
    pub universe: Vec<String>,
    pub max_results: usize,
    /// Ask Claude for a morning brief after the scan
    pub ai_brief: bool,
}

impl Default for DailyCfg {
    fn default() -> Self {
        Self { enabled: true, time_et: "08:45".into(), universe: vec!["sp500".into(), "ndx100".into()], max_results: 30, ai_brief: false }
    }
}

/// Today's targets: intraday BUY / SHORT / WATCH signals, refreshed before the open and
/// after the close, with the picks added to My stocks.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TargetsCfg {
    /// Refresh automatically on weekdays
    pub enabled: bool,
    /// Add the day's picks to My stocks (and remove yesterday's automatic picks)
    pub auto_add: bool,
    /// Pre-market refresh time, New York (HH:MM)
    pub premarket_et: String,
    /// After-close refresh time, New York (HH:MM)
    pub after_close_et: String,
    /// How many stocks to pick
    pub max_picks: usize,
    /// At most this many from one sector, so picks are spread across sectors
    pub per_sector: usize,
    /// Tickers that were added automatically (replaced at each refresh; yours are never touched)
    pub auto: Vec<String>,
    /// Last refresh done ("YYYY-MM-DD pre" / "YYYY-MM-DD post")
    pub last_slot: String,
}

impl Default for TargetsCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_add: true,
            premarket_et: "08:30".into(),
            after_close_et: "16:20".into(),
            max_picks: 12,
            per_sector: 2,
            auto: vec![],
            last_slot: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct QuantCfg {
    /// Run the quant research automatically before the open and after the close
    pub auto_run: bool,
    /// Stocks from My stocks to research (empty = all of My stocks)
    pub selected: Vec<String>,
    /// Research at most this many stocks per run
    pub max_stocks: usize,
    /// Last automatic run ("YYYY-MM-DD pre" / "YYYY-MM-DD post")
    pub last_slot: String,
}

impl Default for QuantCfg {
    fn default() -> Self {
        Self { auto_run: true, selected: vec![], max_stocks: 20, last_slot: String::new() }
    }
}

/// Trade alerts: which sources raise them and when they pop up as notifications.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AlertsCfg {
    /// Show alerts as desktop notifications (macOS Notification Centre / Windows notifications).
    pub notify: bool,
    pub from_quant: bool,
    pub from_plans: bool,
    pub from_pool: bool,
    pub from_algo: bool,
    /// Only alert at or above this confidence (0-100).
    pub min_confidence: u8,
}

impl Default for AlertsCfg {
    fn default() -> Self {
        Self { notify: true, from_quant: true, from_plans: true, from_pool: true, from_algo: true, min_confidence: 50 }
    }
}

/// The auto-trader on the Algo Trading tab.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AlgoCfg {
    /// Running: the algo trades on its own while this is on.
    pub armed: bool,
    /// Money the algo may use for US stocks, in USD.
    pub capital: f64,
    /// Money the algo may use for ASX stocks, in AUD. 0 = the same number as `capital`
    /// (settings from before the two were split).
    pub capital_aud: f64,
    /// "sim" (simulated fills at live prices, no broker), "paper" (the broker's paper account)
    /// or "live" (real money: needs allow_live).
    pub mode: String,
    /// Real-money trading was switched on by you on the Algo Trading tab.
    pub allow_live: bool,
    /// Strategy keys from the library (see `algo::STRATEGIES`).
    pub strategies: Vec<String>,
    /// Stocks to trade (empty = My stocks).
    pub symbols: Vec<String>,
    /// At most this many positions at once; each gets capital / max_positions.
    pub max_positions: usize,
    /// Most the algo may lose on one trade if the stop is hit, in % of capital.
    pub risk_pct: f64,
    /// Stop for the day (and close everything) after losing this much, in % of capital.
    pub daily_loss_pct: f64,
    /// Backtest period, in years (1 or 2).
    pub years: u32,
    /// Also trade US stocks in the pre-market (4:00–9:30 ET) and after hours (16:00–20:00 ET).
    /// Daily strategies only, with limit orders; tvscan watches the stops itself in those hours.
    pub extended_hours: bool,
    /// Optional "SYMBOL|strategy" pairs (Quant Lab keys, e.g. "AAPL|rsi2", "BHP.AX|supertrend").
    /// Empty: every chosen strategy runs on every stock. Set: each stock trades only with the
    /// strategies paired with it (usually its best one in the backtest).
    pub pairs: Vec<String>,
}

impl AlgoCfg {
    /// May strategy `key` trade `sym`?
    pub fn allows(&self, sym: &str, key: &str) -> bool {
        self.pairs.is_empty() || {
            let want = crate::market::qsym(sym);
            self.pairs.iter().any(|p| match p.rsplit_once('|') {
                Some((s, k)) => k.trim().eq_ignore_ascii_case(key) && crate::market::qsym(s).eq_ignore_ascii_case(&want),
                None => false,
            })
        }
    }
}

impl AlgoCfg {
    /// Capital for a market, in that market's currency: USD for US stocks, AUD for ASX stocks.
    pub fn capital_for(&self, mk: crate::market::Market) -> f64 {
        match mk {
            crate::market::Market::Us => self.capital,
            crate::market::Market::Asx if self.capital_aud > 0.0 => self.capital_aud,
            crate::market::Market::Asx => self.capital,
        }
    }
}

impl Default for AlgoCfg {
    fn default() -> Self {
        Self {
            armed: false,
            capital: 10_000.0,
            capital_aud: 0.0,
            mode: "sim".into(),
            allow_live: false,
            strategies: vec![],
            symbols: vec![],
            max_positions: 4,
            risk_pct: 1.0,
            daily_loss_pct: 3.0,
            years: 2,
            extended_hours: false,
            pairs: vec![],
        }
    }
}

/// Which broker the Trade tab uses.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct BrokerCfg {
    /// "ibkr" (Interactive Brokers), "alpaca", or "other" (any broker: copy the checked order into its app).
    pub kind: String,
    /// Alpaca paper trading (recommended) instead of live.
    pub alpaca_paper: bool,
    /// For "other": the broker's name and the page to open for placing the order.
    pub other_name: String,
    pub other_url: String,
    /// moomoo OpenD address and whether to use the simulated (paper) environment.
    pub moomoo_host: String,
    pub moomoo_port: u16,
    pub moomoo_paper: bool,
    /// Tiger Open API: your Tiger ID, account number and license ("TBAU", "TBNZ", "TBSG", …).
    /// The private key is kept in the system keychain.
    pub tiger_id: String,
    pub tiger_account: String,
    pub tiger_license: String,
    pub tiger_paper: bool,
    /// Saxo OpenAPI: your app's key (client id) and redirect URL from developer.saxo, and
    /// whether to use the SIM (practice) or LIVE environment. Tokens are kept in the keychain.
    pub saxo_app_key: String,
    pub saxo_redirect: String,
    pub saxo_live: bool,
}

impl Default for BrokerCfg {
    fn default() -> Self {
        Self {
            kind: "ibkr".into(),
            alpaca_paper: true,
            other_name: String::new(),
            other_url: String::new(),
            moomoo_host: "127.0.0.1".into(),
            moomoo_port: 11111,
            moomoo_paper: true,
            tiger_id: String::new(),
            tiger_account: String::new(),
            tiger_license: String::new(),
            tiger_paper: true,
            saxo_app_key: String::new(),
            saxo_redirect: "http://localhost:8765/tvscan".into(),
            saxo_live: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct General {
    pub default_profile: String,
    pub refresh_secs: u64,
    pub market_news: bool,
    pub news_limit: usize,
    pub news_lookback_min: i64,
    pub news_top_symbols: usize,
    pub notify: bool,
    pub show_chart: bool,
    /// "dark" or "light" colour theme for the desktop app.
    pub theme: String,
    /// The live TradingView chart window switches to every stock you open.
    pub live_chart_follow: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            default_profile: "most_active".into(),
            refresh_secs: 30,
            market_news: true,
            news_limit: 8,
            news_lookback_min: 120,
            news_top_symbols: 10,
            notify: true,
            show_chart: true,
            theme: "dark".into(),
            live_chart_follow: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct BrowserCfg {
    pub auto_open: bool,
    pub browser: String,
    pub chart_url: String,
    pub read_js: bool,
}

impl Default for BrowserCfg {
    fn default() -> Self {
        Self {
            auto_open: true,
            browser: "auto".into(),
            chart_url: "https://www.tradingview.com/chart/".into(),
            read_js: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ClaudeCfg {
    pub bin: String,
    pub skill_dirs: Vec<String>,
    pub default_skill: String,
    pub extra_args: Vec<String>,
    pub prompt_template: String,
}

impl Default for ClaudeCfg {
    fn default() -> Self {
        Self {
            bin: String::new(),
            skill_dirs: vec![],
            default_skill: "tradingview-breakout-alerts".into(),
            extra_args: vec![],
            prompt_template: "Use the skill provided in your system prompt to analyse {symbol}.\n\
                Live scanner snapshot and headlines:\n{context}\n\
                Give a concise, actionable read: trend, key levels, catalysts, invalidation."
                .into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Profile {
    pub description: String,
    pub universe: Vec<String>,
    /// "us" (default) or "asx": which market "all" scans. ASX universes imply "asx".
    pub market: Option<String>,
    pub symbols: Vec<String>,
    pub min_price: Option<f64>,
    pub max_price: Option<f64>,
    pub min_volume: Option<f64>,
    pub min_avg_volume: Option<f64>,
    pub min_rel_volume: Option<f64>,
    pub min_change_pct: Option<f64>,
    pub max_change_pct: Option<f64>,
    pub min_abs_change_pct: Option<f64>,
    pub min_gap_pct: Option<f64>,
    pub max_gap_pct: Option<f64>,
    pub min_premarket_change_pct: Option<f64>,
    pub max_premarket_change_pct: Option<f64>,
    pub min_market_cap_b: Option<f64>,
    pub max_market_cap_b: Option<f64>,
    pub min_pe: Option<f64>,
    pub max_pe: Option<f64>,
    pub min_rsi: Option<f64>,
    pub max_rsi: Option<f64>,
    pub above_sma50: Option<bool>,
    pub above_sma200: Option<bool>,
    pub above_ema20: Option<bool>,
    pub within_pct_of_52w_high: Option<f64>,
    pub within_pct_of_52w_low: Option<f64>,
    pub earnings_within_days: Option<u32>,
    pub min_rating: Option<f64>,
    pub max_rating: Option<f64>,
    pub sectors: Vec<String>,
    pub exclude: Vec<String>,
    pub sort_by: Option<String>,
    pub sort_desc: Option<bool>,
    pub limit: Option<usize>,
    pub extra_filters: Vec<RawFilter>,
    pub extra_columns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawFilter {
    pub left: String,
    pub operation: String,
    pub right: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Level {
    pub symbol: String,
    pub above: Option<f64>,
    pub below: Option<f64>,
    #[serde(default)]
    pub note: String,
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str(EXAMPLE_CONFIG).expect("built-in config is valid")
    }
}

impl Config {
    /// Save to ~/.config/tvscan/config.toml (used by the desktop app's Settings).
    pub fn save_user(&self) -> Result<PathBuf> {
        let p = Self::user_path().context("no home directory")?;
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        let text = toml::to_string_pretty(self)?;
        crate::store::record_changed("config", "", "", &serde_json::json!({ "toml": text }));
        std::fs::write(&p, text)?;
        Ok(p)
    }

    /// The data folder: $TVSCAN_HOME if set, else ~/.config/tvscan. Settings, history
    /// (tvscan.db), models, journals and agent memory all live here, so copying or restoring
    /// this one folder moves the whole of tvscan.
    pub fn data_dir() -> Option<PathBuf> {
        if let Some(h) = std::env::var_os("TVSCAN_HOME").filter(|h| !h.is_empty()) {
            return Some(PathBuf::from(h));
        }
        dirs::home_dir().map(|h| h.join(".config").join("tvscan"))
    }

    pub fn user_path() -> Option<PathBuf> {
        Self::data_dir().map(|d| d.join("config.toml"))
    }

    /// Load config: explicit path > ./tvscan.toml > ~/.config/tvscan/config.toml > built-in.
    pub fn load(explicit: Option<&Path>) -> Result<(Self, String)> {
        if let Some(p) = explicit {
            return Ok((Self::from_file(p)?, p.display().to_string()));
        }
        let local = PathBuf::from("tvscan.toml");
        if local.exists() {
            return Ok((Self::from_file(&local)?, local.display().to_string()));
        }
        if let Some(user) = Self::user_path() {
            if user.exists() {
                return Ok((Self::from_file(&user)?, user.display().to_string()));
            }
        }
        let cfg: Config = toml::from_str(EXAMPLE_CONFIG).context("built-in config is invalid")?;
        Ok((cfg, "built-in defaults".into()))
    }

    fn from_file(p: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
        cfg.add_builtin_market_profiles();
        Ok(cfg)
    }

    /// Configs saved before ASX support have no ASX profiles: add the built-in ones
    /// (never overwriting a profile of the same name).
    fn add_builtin_market_profiles(&mut self) {
        if let Ok(def) = toml::from_str::<Config>(EXAMPLE_CONFIG) {
            for (k, v) in def.profiles {
                if k.starts_with("asx_") && !self.profiles.contains_key(&k) {
                    self.profiles.insert(k, v);
                }
            }
        }
    }

    pub fn profile(&self, name: Option<&str>) -> Result<(String, Profile)> {
        let name = name.unwrap_or(&self.general.default_profile).to_string();
        if name == MY_STOCKS && !self.profiles.contains_key(MY_STOCKS) {
            let syms = self.my_stocks();
            if syms.is_empty() {
                bail!("My stocks is empty: add tickers on the dashboard, with `tvscan stocks add AAPL MSFT`, or as watchlist = [\"AAPL\"] in the config");
            }
            let limit = Some(syms.len().max(1));
            return Ok((
                name,
                Profile { description: "Stocks you added yourself".into(), universe: vec!["custom".into()], symbols: syms, sort_by: Some("change".into()), sort_desc: Some(true), limit, ..Default::default() },
            ));
        }
        match self.profiles.get(&name) {
            Some(p) => Ok((name, p.clone())),
            None => {
                let names: Vec<_> = self.profiles.keys().cloned().collect();
                bail!("profile '{name}' not found. Available: {}", names.join(", "))
            }
        }
    }
}

#[cfg(test)]
mod algo_pairs_tests {
    use super::AlgoCfg;

    #[test]
    fn pairs_limit_strategies_per_stock() {
        let mut a = AlgoCfg { strategies: vec!["rsi2".into(), "supertrend".into()], ..Default::default() };
        assert!(a.allows("NASDAQ:AAPL", "rsi2") && a.allows("ASX:BHP", "supertrend"));
        a.pairs = vec!["AAPL|rsi2".into(), "BHP.AX|supertrend".into()];
        assert!(a.allows("NASDAQ:AAPL", "rsi2"));
        assert!(!a.allows("AAPL", "supertrend"));
        assert!(a.allows("ASX:BHP", "supertrend"));
        assert!(!a.allows("NYSE:BHP", "supertrend"));
    }
}


impl Config {
    /// The market the Day Trader and the algo trade: the ASX when ASX trading is ticked.
    pub fn trade_market(&self) -> crate::market::Market {
        if self.asx_mode { crate::market::Market::Asx } else { crate::market::Market::Us }
    }

    /// The stocks the algo trades: its own list, else My stocks, without duplicates.
    /// With ASX trading on, only ASX stocks: in the algo's own list a ticker without an exchange
    /// ("CBA") means its ASX listing and US-exchange tickers ("NASDAQ:AAPL") are left out; from
    /// My stocks only the tickers already marked ASX ("ASX:BHP", "BHP.AX") are used.
    pub fn algo_symbols(&self) -> Vec<String> {
        use crate::market::{canon, qsym, Market};
        let own = !self.algo.symbols.is_empty();
        let v = if own { self.algo.symbols.clone() } else { self.my_stocks() };
        let v: Vec<String> = if self.asx_mode {
            v.into_iter()
                .filter_map(|t| {
                    if crate::futures::spec(&t).is_some() {
                        return None;
                    }
                    let c = canon(&t);
                    if Market::of(&c) == Market::Asx {
                        Some(c)
                    } else if own && !c.contains(':') && !c.trim().is_empty() {
                        Some(format!("ASX:{}", c.trim()))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            v
        };
        let mut seen = std::collections::HashSet::new();
        v.into_iter().filter(|t| seen.insert(qsym(t))).collect()
    }
}

#[cfg(test)]
mod asx_mode_tests {
    use super::Config;

    #[test]
    fn asx_mode_maps_bare_tickers_and_drops_us() {
        let mut c = Config::default();
        c.algo.symbols = vec!["CBA".into(), "BHP.AX".into(), "ASX:NAB".into(), "NASDAQ:AAPL".into(), "cba".into()];
        assert_eq!(c.algo_symbols(), vec!["CBA".to_string(), "BHP.AX".into(), "ASX:NAB".into(), "NASDAQ:AAPL".into()]);
        c.asx_mode = true;
        assert_eq!(c.algo_symbols(), vec!["ASX:CBA".to_string(), "BHP.AX".into(), "ASX:NAB".into()]);
    }

    #[test]
    fn asx_mode_takes_only_asx_from_my_stocks() {
        let mut c = Config::default();
        c.watchlist = vec!["META".into(), "ASX:WES".into(), "CSL.AX".into()];
        c.asx_mode = true;
        let v = c.algo_symbols();
        assert!(v.contains(&"ASX:WES".to_string()) && v.contains(&"CSL.AX".to_string()));
        assert!(!v.iter().any(|t| t.contains("META")));
    }
}
