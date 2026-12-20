//! Risk Manager: one pre-trade gate for both engines that place orders (the Algo auto-trader
//! and the Day Trader), plus the global kill switch.
//!
//! Every new entry goes through [`check`] just before it is sent. The gate looks at the IBKR
//! account (NetLiq, buying power, today's P&L, day trades left), at what both engines already
//! hold, and at how many entries were made today, and returns a [`Veto`] with a plain-English
//! reason when a rule says no. Closing orders never go through it: a close is always allowed.
//!
//! The rules are pure (snapshot + proposed trade → decision), so each one is unit-tested; the
//! IBKR read ([`fetch`]) is a thin async wrapper. When the account can't be read the gate blocks
//! new entries and never blocks closes.

use crate::autotrade::AlgoState;
use crate::daytrade::DayState;
use crate::market::Market;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The `[risk]` section of the config: limits shared by the Algo and the Day Trader. Every
/// field has a default, so config files written before this section existed still load.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct RiskCfg {
    /// Off: only the kill switch and the shared daily halt apply (not recommended).
    pub enabled: bool,
    /// Most one trade may lose at its stop, in % of IBKR NetLiq.
    pub risk_per_trade_pct: f64,
    /// Daily loss limit, % of NetLiq (realised + unrealised). Hitting it flattens both engines
    /// and stops them for the rest of the day.
    pub daily_loss_pct: f64,
    /// Most risk open at once across both engines (sum of entry-to-stop losses), % of NetLiq.
    pub max_open_risk_pct: f64,
    /// Most new entries a day, both engines together.
    pub max_entries_per_day: usize,
    /// Most entries a day in one stock, both engines together.
    pub max_attempts_per_symbol: usize,
    /// Largest position, % of NetLiq (stocks; a future's notional value is not capital used).
    pub max_position_pct: f64,
    /// Pattern-day-trader line, in USD: below it, no intraday entry once IBKR shows no day
    /// trades left.
    pub pdt_min_equity: f64,
    /// Skip an entry when the bid/ask spread is wider than this % of the price…
    pub max_spread_pct: f64,
    /// …or wider than this share of the trade's risk (entry to stop). Checked only where a
    /// bid and ask are known.
    pub max_spread_r: f64,
    /// Account data older than this (seconds) is treated as unreadable.
    pub snapshot_max_age_secs: i64,
    /// With positions open, raise an alert when IB Gateway, prices or an engine's loop have
    /// been silent this long (seconds).
    pub stale_alert_secs: i64,
}

impl Default for RiskCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            risk_per_trade_pct: 0.5,
            daily_loss_pct: 2.0,
            max_open_risk_pct: 2.0,
            max_entries_per_day: 6,
            max_attempts_per_symbol: 2,
            max_position_pct: 20.0,
            pdt_min_equity: 25_000.0,
            max_spread_pct: 0.15,
            max_spread_r: 0.1,
            snapshot_max_age_secs: 300,
            stale_alert_secs: 120,
        }
    }
}

// ───────────────────────────── account snapshot ─────────────────────────────

/// The IBKR account as the gate sees it. Money is in the account's base currency.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccountSnapshot {
    pub account: String,
    /// Base currency ("USD", "AUD").
    pub currency: String,
    pub net_liq: f64,
    pub buying_power: f64,
    /// Today's realised + unrealised P&L of the whole account, when IBKR sent it.
    pub day_pnl: Option<f64>,
    /// IBKR's DayTradesRemaining; None when not sent, negative when unlimited.
    pub day_trades_left: Option<i32>,
    /// Base-currency value of one unit of each currency ("AUD" → 0.66 for a USD account).
    pub fx: BTreeMap<String, f64>,
    /// When it was read (unix seconds).
    pub at: i64,
}

impl AccountSnapshot {
    /// Build from IBKR account-summary rows (account, tag, value, currency) for `account`
    /// (empty: the first account listed). Err when there is no NetLiquidation for it.
    pub fn from_rows(account: &str, rows: &[(String, String, String, String)], day_pnl: Option<f64>, at: i64) -> Result<Self> {
        let acct = if account.is_empty() { rows.first().map(|r| r.0.clone()).unwrap_or_default() } else { account.to_string() };
        let mut s = AccountSnapshot { account: acct.clone(), day_pnl, at, ..Default::default() };
        let mut have_nl = false;
        for (_, tag, value, ccy) in rows.iter().filter(|r| r.0 == acct) {
            let v: Option<f64> = value.trim().parse().ok().filter(|x: &f64| x.is_finite());
            match tag.as_str() {
                "NetLiquidation" => {
                    if let Some(v) = v {
                        s.net_liq = v;
                        s.currency = ccy.clone();
                        have_nl = true;
                    }
                }
                "BuyingPower" => s.buying_power = v.unwrap_or(0.0),
                "DayTradesRemaining" => s.day_trades_left = value.trim().parse::<i32>().ok(),
                "ExchangeRate" if !ccy.is_empty() && ccy != "BASE" => {
                    if let Some(v) = v.filter(|x| *x > 0.0) {
                        s.fx.insert(ccy.clone(), v);
                    }
                }
                _ => {}
            }
        }
        if !have_nl {
            anyhow::bail!("IBKR sent no NetLiquidation for account {acct}");
        }
        if !s.currency.is_empty() {
            s.fx.insert(s.currency.clone(), 1.0);
        }
        Ok(s)
    }

    /// `amount` in `currency` converted to the base currency; None when the rate is unknown.
    pub fn to_base(&self, amount: f64, currency: &str) -> Option<f64> {
        if currency == self.currency {
            return Some(amount);
        }
        self.fx.get(currency).map(|r| amount * r)
    }

    /// Like [`AccountSnapshot::to_base`], at 1:1 when the rate is unknown.
    pub fn to_base_or_par(&self, amount: f64, currency: &str) -> f64 {
        self.to_base(amount, currency).unwrap_or(amount)
    }
}

/// Read the account from IB Gateway: the account summary and today's P&L.
pub async fn fetch(tws: &crate::tws::Tws, account: &str) -> Result<AccountSnapshot> {
    let rows = tws.account_rows().await.context("account summary")?;
    // The P&L feed is a bonus: the engines' own P&L is used when it is missing.
    let acct = if account.is_empty() { rows.first().map(|r| r.0.clone()).unwrap_or_default() } else { account.to_string() };
    let pnl = tws.day_pnl(&acct).await.unwrap_or(None);
    AccountSnapshot::from_rows(&acct, &rows, pnl, chrono::Utc::now().timestamp())
}

/// Account data kept between passes, re-read from IBKR at most every `every` seconds (and at
/// most every 10 seconds after a failed read).
#[derive(Debug, Default)]
pub struct AccountWatch {
    pub last: Option<AccountSnapshot>,
    /// The last read's error; empty when it worked.
    pub error: String,
    tried: i64,
}

impl AccountWatch {
    /// The latest snapshot, read again from IBKR when older than `every` seconds.
    pub async fn refresh(&mut self, tws: &crate::tws::Tws, account: &str, now: i64, every: i64) -> Option<&AccountSnapshot> {
        let fresh = self.last.as_ref().is_some_and(|s| now - s.at < every && (account.is_empty() || s.account == account));
        if !fresh && now - self.tried >= 10 {
            self.tried = now;
            match fetch(tws, account).await {
                Ok(s) => {
                    self.last = Some(s);
                    self.error.clear();
                }
                Err(e) => self.error = format!("{e:#}"),
            }
        }
        self.last.as_ref()
    }
}

// ───────────────────────────── the gate ─────────────────────────────

/// Which engine asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Algo,
    DayTrader,
}

impl Source {
    pub fn name(&self) -> &'static str {
        match self {
            Source::Algo => "algo",
            Source::DayTrader => "day trader",
        }
    }
}

/// A new entry an engine wants to send.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub source: Source,
    pub symbol: String,
    pub long: bool,
    pub qty: f64,
    /// Expected entry price and the stop, in the symbol's currency.
    pub entry: f64,
    pub stop: f64,
    /// Contract multiplier (1 for stocks).
    pub mult: f64,
    /// Closed the same day (counts against PDT).
    pub intraday: bool,
    /// Live bid and ask, when known (spread check).
    pub bid: Option<f64>,
    pub ask: Option<f64>,
}

impl Proposal {
    /// The symbol's currency: "AUD" for ASX stocks, else "USD".
    pub fn currency(&self) -> &'static str {
        currency_of(&self.symbol)
    }
    /// Loss at the stop, in the symbol's currency.
    pub fn risk(&self) -> f64 {
        (self.entry - self.stop).abs() * self.qty * self.mult
    }
}

/// "AUD" for ASX stocks, else "USD" (US stocks and futures).
pub fn currency_of(sym: &str) -> &'static str {
    if crate::futures::is_future(sym) {
        return "USD";
    }
    match Market::of(sym) {
        Market::Asx => "AUD",
        Market::Us => "USD",
    }
}

/// What both engines hold and did today, for the cross-engine rules.
#[derive(Debug, Clone, Default)]
pub struct Book {
    /// Loss at the stops of every open position and working entry, base currency.
    pub open_risk: f64,
    /// Today's P&L by the engines' own books, base currency.
    pub engines_day_pnl: f64,
    /// Entries today, both engines.
    pub entries_today: usize,
    /// Entries today in the proposal's stock.
    pub symbol_attempts: usize,
    /// Why both engines are stopped for today (daily loss limit), empty when they are not.
    pub halted: String,
    /// The kill switch, when on.
    pub kill: Option<KillState>,
    /// The market regime's size multiplier for new risk (src/regime.rs). Only values in (0, 1)
    /// shrink the per-trade limit; anything else (0 = unset) leaves it at 100%.
    pub regime_mult: f64,
}

/// Why the gate turned an entry down.
#[derive(Debug, Clone, PartialEq)]
pub enum Veto {
    /// The kill switch is on.
    Killed(String),
    /// Both engines are stopped for today.
    Halted(String),
    /// The account couldn't be read (or is too old), so no new entries.
    NoAccount(String),
    /// The order itself makes no sense (no size, stop at the entry...).
    Invalid(String),
    DailyLoss { lost: f64, limit: f64, ccy: String },
    TradeRisk { risk: f64, limit: f64, ccy: String },
    OpenRisk { open: f64, add: f64, limit: f64, ccy: String },
    Entries { n: usize, max: usize },
    Attempts { symbol: String, n: usize, max: usize },
    PositionSize { value: f64, limit: f64, ccy: String },
    BuyingPower { value: f64, bp: f64, ccy: String },
    Pdt { net_liq: f64, left: Option<i32>, ccy: String },
    Spread { pct: f64, of_r: f64 },
    /// No exchange rate from IBKR for the trade's currency.
    NoFx(String),
}

impl Veto {
    /// The reason in plain English.
    pub fn reason(&self) -> String {
        match self {
            Veto::Killed(why) => format!("the kill switch is on ({why}); re-arm it to trade again"),
            Veto::Halted(why) => format!("both engines are stopped for today: {why}"),
            Veto::NoAccount(why) => format!("the IBKR account could not be read ({why}), so no new entries until it can"),
            Veto::Invalid(why) => why.clone(),
            Veto::DailyLoss { lost, limit, ccy } => format!("today's loss {ccy} {lost:.2} has reached the daily limit of {ccy} {limit:.2}"),
            Veto::TradeRisk { risk, limit, ccy } => format!("it would risk {ccy} {risk:.2} at its stop, over the {ccy} {limit:.2} allowed per trade"),
            Veto::OpenRisk { open, add, limit, ccy } => format!("open risk would be {ccy} {:.2} ({ccy} {open:.2} already open + {ccy} {add:.2}), over the {ccy} {limit:.2} allowed at once", open + add),
            Veto::Entries { n, max } => format!("already {n} entries today (the most allowed is {max})"),
            Veto::Attempts { symbol, n, max } => format!("already {n} entries in {symbol} today (the most allowed is {max})"),
            Veto::PositionSize { value, limit, ccy } => format!("the position would be worth {ccy} {value:.2}, over the {ccy} {limit:.2} allowed in one stock"),
            Veto::BuyingPower { value, bp, ccy } => format!("the position would be worth {ccy} {value:.2}, more than the {ccy} {bp:.2} buying power left"),
            Veto::Pdt { net_liq, ccy, .. } => format!("pattern-day-trader rule: the account ({ccy} {net_liq:.2}) is under USD 25,000 and has no day trades left"),
            Veto::Spread { pct, of_r } => format!("the bid/ask spread is too wide ({pct:.2}% of the price, {of_r:.2}R)"),
            Veto::NoFx(ccy) => format!("IBKR sent no exchange rate for {ccy}, so the trade's risk can't be measured against the account"),
        }
    }
}

impl std::fmt::Display for Veto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason())
    }
}

/// The pre-trade decision. `need_account`: the engine trades the IBKR account the snapshot
/// describes, so a missing or old snapshot blocks the entry (other brokers skip the
/// account rules but keep the kill switch, the daily halt and the entry counts).
pub fn check(cfg: &RiskCfg, snap: Option<&AccountSnapshot>, need_account: bool, book: &Book, p: &Proposal, now: i64) -> std::result::Result<(), Veto> {
    if let Some(k) = &book.kill {
        return Err(Veto::Killed(k.describe()));
    }
    if !book.halted.is_empty() {
        return Err(Veto::Halted(book.halted.clone()));
    }
    if !cfg.enabled {
        return Ok(());
    }
    if !(p.qty >= 1.0 && p.entry > 0.0 && p.stop > 0.0 && p.mult > 0.0) || (p.entry - p.stop).abs() < 1e-9 || (p.long && p.stop > p.entry) || (!p.long && p.stop < p.entry) {
        return Err(Veto::Invalid(format!("the order is not valid (quantity {}, entry {:.4}, stop {:.4})", p.qty, p.entry, p.stop)));
    }
    if book.entries_today >= cfg.max_entries_per_day {
        return Err(Veto::Entries { n: book.entries_today, max: cfg.max_entries_per_day });
    }
    if book.symbol_attempts >= cfg.max_attempts_per_symbol {
        return Err(Veto::Attempts { symbol: p.symbol.clone(), n: book.symbol_attempts, max: cfg.max_attempts_per_symbol });
    }
    if let (Some(bid), Some(ask)) = (p.bid, p.ask) {
        if let Err((pct, of_r)) = spread_ok(bid, ask, (p.entry - p.stop).abs(), cfg) {
            return Err(Veto::Spread { pct, of_r });
        }
    }
    let Some(s) = snap else {
        return if need_account { Err(Veto::NoAccount("no account data".into())) } else { Ok(()) };
    };
    if now - s.at > cfg.snapshot_max_age_secs {
        return if need_account { Err(Veto::NoAccount(format!("the last account data is {} seconds old", now - s.at))) } else { Ok(()) };
    }
    if s.net_liq <= 0.0 {
        return Err(Veto::NoAccount(format!("NetLiquidation is {:.2}", s.net_liq)));
    }
    let ccy = s.currency.clone();
    let pct = |x: f64| s.net_liq * x / 100.0;
    // Daily loss: the worse of IBKR's figure and the engines' own.
    let day = s.day_pnl.map(|d| d.min(book.engines_day_pnl)).unwrap_or(book.engines_day_pnl);
    let day_limit = pct(cfg.daily_loss_pct);
    if day <= -day_limit {
        return Err(Veto::DailyLoss { lost: -day, limit: day_limit, ccy });
    }
    let Some(risk) = s.to_base(p.risk(), p.currency()) else { return Err(Veto::NoFx(p.currency().into())) };
    let trade_limit = pct(cfg.risk_per_trade_pct) * crate::regime::clamp_mult(book.regime_mult);
    if risk > trade_limit + 1e-9 {
        return Err(Veto::TradeRisk { risk, limit: trade_limit, ccy });
    }
    let open_limit = pct(cfg.max_open_risk_pct);
    if book.open_risk + risk > open_limit + 1e-9 {
        return Err(Veto::OpenRisk { open: book.open_risk, add: risk, limit: open_limit, ccy });
    }
    let value = s.to_base_or_par(p.entry * p.qty * p.mult, p.currency());
    if p.mult <= 1.0 {
        let cap = pct(cfg.max_position_pct);
        if value > cap + 1e-9 {
            return Err(Veto::PositionSize { value, limit: cap, ccy });
        }
        if s.buying_power > 0.0 && value > s.buying_power {
            return Err(Veto::BuyingPower { value, bp: s.buying_power, ccy });
        }
    }
    // Pattern-day-trader rule: US stocks only (not ASX, not futures). Unknown count: allowed
    // (see [`pdt_unknown`]).
    if pdt_applies(p) && s.net_liq < s.to_base_or_par(cfg.pdt_min_equity, "USD") && s.day_trades_left == Some(0) {
        return Err(Veto::Pdt { net_liq: s.net_liq, left: s.day_trades_left, ccy });
    }
    Ok(())
}

/// Does the PDT rule cover this entry? Intraday US stocks only.
fn pdt_applies(p: &Proposal) -> bool {
    p.intraday && !crate::futures::is_future(&p.symbol) && p.currency() == "USD"
}

/// An entry the PDT rule covers, under the line, with no day-trade count from IBKR: allowed,
/// but worth a warning.
pub fn pdt_unknown(cfg: &RiskCfg, snap: Option<&AccountSnapshot>, p: &Proposal) -> bool {
    cfg.enabled && pdt_applies(p) && snap.is_some_and(|s| s.net_liq > 0.0 && s.net_liq < s.to_base_or_par(cfg.pdt_min_equity, "USD") && s.day_trades_left.is_none())
}

/// The largest whole quantity of `p` that fits the per-trade risk (scaled by the market
/// regime's size multiplier) and the position-size limits (so an engine can size down instead
/// of being turned down). None without usable account data.
pub fn fit_qty(cfg: &RiskCfg, snap: Option<&AccountSnapshot>, p: &Proposal) -> Option<f64> {
    let s = snap.filter(|s| s.net_liq > 0.0)?;
    if !cfg.enabled {
        return Some(p.qty);
    }
    let rate = s.to_base(1.0, p.currency())?;
    let per_unit_risk = (p.entry - p.stop).abs() * p.mult * rate;
    let mut q = p.qty;
    if per_unit_risk > 0.0 {
        q = q.min(s.net_liq * cfg.risk_per_trade_pct * crate::regime::size_mult_now(market_of(&p.symbol)) / 100.0 / per_unit_risk);
    }
    let per_unit_value = p.entry * p.mult * rate;
    if p.mult <= 1.0 && per_unit_value > 0.0 {
        q = q.min(s.net_liq * cfg.max_position_pct / 100.0 / per_unit_value);
        if s.buying_power > 0.0 {
            q = q.min(s.buying_power / per_unit_value);
        }
    }
    Some((q + 1e-9).floor().max(0.0))
}

/// The daily loss limit across the account, checked every pass (not only at entries): Some
/// with the reason when today's loss (the worse of IBKR's figure and the engines' own) has
/// reached `daily_loss_pct` of NetLiq.
pub fn daily_loss_hit(cfg: &RiskCfg, snap: Option<&AccountSnapshot>, engines_day_pnl: f64) -> Option<String> {
    let s = snap.filter(|s| s.net_liq > 0.0)?;
    if !cfg.enabled {
        return None;
    }
    let day = s.day_pnl.map(|d| d.min(engines_day_pnl)).unwrap_or(engines_day_pnl);
    let limit = s.net_liq * cfg.daily_loss_pct / 100.0;
    (day <= -limit).then(|| format!("daily loss limit hit: {} {:.2} lost today, limit {:.1}% of NetLiq ({} {limit:.2})", s.currency, -day, cfg.daily_loss_pct, s.currency))
}

/// Loss at the stops of everything both engines hold or are entering, in the base currency
/// (`fx` converts an amount in a currency; unknown rates count at par).
pub fn open_risk(algo: &AlgoState, day: &DayState, fx: impl Fn(f64, &str) -> f64) -> f64 {
    let a: f64 = algo.positions.iter().map(|p| fx((p.entry - p.stop).abs() * p.qty * crate::futures::mult(&p.symbol), currency_of(&p.symbol))).sum();
    let d: f64 = day
        .trades
        .iter()
        .filter(|t| t.open)
        .map(|t| {
            // A working entry may still fill in full.
            let q = if t.filled { t.held.max(0.0) } else { t.qty };
            fx(t.risk() * q, currency_of(&t.symbol))
        })
        .sum();
    a + d
}

/// Today's P&L by both engines' own books, in the base currency: only what changed on each
/// market's session date (trades closed that day; open positions since that day's first
/// price, or since entry when opened that day), so a loss carried in from an earlier day never
/// counts against today's limit.
pub fn engines_day_pnl(algo: &AlgoState, day: &DayState, now: i64, fx: impl Fn(f64, &str) -> f64) -> f64 {
    let a = fx(algo.today_change(Market::Us, now), "USD") + fx(algo.today_change(Market::Asx, now), "AUD");
    let d: f64 = day
        .trades
        .iter()
        .map(|t| {
            let today = |at: i64| at > 0 && session_day(market_of(&t.symbol), at) == session_day(market_of(&t.symbol), now);
            let v = if t.open {
                if today(t.opened) { t.open_pnl() } else { 0.0 }
            } else if t.filled && today(t.closed) {
                t.pnl
            } else {
                0.0
            };
            fx(v, currency_of(&t.symbol))
        })
        .sum();
    a + d
}

/// The market a symbol trades on (futures count as US).
pub fn market_of(sym: &str) -> Market {
    if crate::futures::is_future(sym) { Market::Us } else { Market::of(sym) }
}

/// The session date ("2026-12-21") of a market at `t`: New York for US, Sydney for ASX.
pub fn session_day(mk: Market, t: i64) -> String {
    mk.at(t).format("%Y-%m-%d").to_string()
}

/// The spread rule on its own: Err((spread % of the mid, spread in R)) when the bid/ask spread
/// is wider than `max_spread_pct` of the price or `max_spread_r` of the risk per share. A quote
/// that can't be judged (no bid, crossed, non-finite) passes: the check is only as good as the
/// quote, and a missing quote keeps the check inactive.
pub fn spread_ok(bid: f64, ask: f64, risk_per_share: f64, cfg: &RiskCfg) -> std::result::Result<(), (f64, f64)> {
    if !(bid.is_finite() && ask.is_finite() && bid > 0.0 && ask >= bid) {
        return Ok(());
    }
    let spread = ask - bid;
    let pct = spread / ((ask + bid) / 2.0) * 100.0;
    let of_r = if risk_per_share > 0.0 && risk_per_share.is_finite() { spread / risk_per_share } else { 0.0 };
    if pct > cfg.max_spread_pct || of_r > cfg.max_spread_r {
        return Err((pct, of_r));
    }
    Ok(())
}

/// Is the live quote already at or through the stop (the ask for a long, the bid for a short)?
/// Such an entry would be stopped out at once: it is skipped.
pub fn quote_through_stop(long: bool, bid: f64, ask: f64, stop: f64) -> bool {
    if long { ask <= stop } else { bid >= stop }
}

static NO_QUOTE_NOTED: std::sync::Mutex<Option<(String, std::collections::HashSet<String>)>> = std::sync::Mutex::new(None);

/// True the first time on `day` that `symbol` had no live bid/ask for the spread check (so the
/// engine logs it once per symbol per day). Keyed by the symbol in Yahoo form, which differs
/// per market ("BHP" vs "BHP.AX").
pub fn no_quote_note_once(symbol: &str, day: &str) -> bool {
    let symbol = crate::bars::yahoo_symbol(symbol);
    let symbol = symbol.as_str();
    let mut g = NO_QUOTE_NOTED.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().map(|(d, _)| d.as_str()) != Some(day) {
        *g = Some((day.to_string(), Default::default()));
    }
    g.as_mut().map(|(_, set)| set.insert(symbol.to_string())).unwrap_or(false)
}

/// Gather the book (both engines' states, today's entries, the kill switch) and run [`check`].
/// `algo` and `day` are the engines' current states: the caller's own in memory, the other's
/// as last saved. Ok carries a one-time warning to log (the PDT count is unknown).
pub fn gate(cfg: &RiskCfg, snap: Option<&AccountSnapshot>, need_account: bool, p: &Proposal, now: i64, algo: &AlgoState, day: &DayState) -> std::result::Result<Option<String>, Veto> {
    let ledger = RiskDay::load();
    let fx = |x: f64, c: &str| snap.map(|s| s.to_base_or_par(x, c)).unwrap_or(x);
    let book = Book {
        open_risk: open_risk(algo, day, fx),
        engines_day_pnl: engines_day_pnl(algo, day, now, fx),
        entries_today: ledger.entries_today(now),
        symbol_attempts: ledger.attempts(&p.symbol, now),
        halted: ledger.halted_for(market_of(&p.symbol), now).unwrap_or_default(),
        kill: killed(),
        regime_mult: crate::regime::size_mult_now(market_of(&p.symbol)),
    };
    check(cfg, snap, need_account, &book, p, now)?;
    Ok(pdt_unknown(cfg, snap, p).then(|| pdt_note_once(&session_day(Market::Us, now))).flatten())
}

static PDT_NOTED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The "PDT count unknown" warning, once per New York day per process.
fn pdt_note_once(day: &str) -> Option<String> {
    let mut g = PDT_NOTED.lock().unwrap_or_else(|e| e.into_inner());
    if *g == day {
        return None;
    }
    *g = day.to_string();
    Some("IBKR did not say how many day trades are left and the account is under USD 25,000: entries are allowed, but watch the pattern-day-trader count yourself".into())
}

// ───────────────────────────── today's shared ledger ─────────────────────────────

/// One entry sent, stamped with its market's session date.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EntryRec {
    pub symbol: String,
    pub source: String,
    pub t: i64,
    /// Session date of the symbol's market when it was sent (New York for US, Sydney for ASX).
    #[serde(default)]
    pub day: String,
}

/// A daily halt for one market's session date.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HaltRec {
    /// "US" or "ASX".
    pub market: String,
    pub day: String,
    pub why: String,
}

/// What both engines did on each market's current session date, kept in `risk_day.json` in the
/// data folder: the entries sent (for the daily and per-stock counts) and the shared daily
/// halts. Every entry and halt carries its own market's session date, so an ASX session is
/// never reset at New York midnight. Written under an exclusive file lock (the desktop app and
/// the web service both write it).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RiskDay {
    #[serde(default)]
    pub entries: Vec<EntryRec>,
    #[serde(default)]
    pub halts: Vec<HaltRec>,
}

fn ledger_path() -> Option<PathBuf> {
    crate::config::Config::data_dir().map(|d| d.join("risk_day.json"))
}

fn mk_key(mk: Market) -> &'static str {
    match mk {
        Market::Us => "US",
        Market::Asx => "ASX",
    }
}

fn mk_of_key(k: &str) -> Market {
    if k == "ASX" { Market::Asx } else { Market::Us }
}

impl RiskDay {
    /// The ledger as last saved (empty when missing or unreadable).
    pub fn load() -> Self {
        ledger_path().map(|p| Self::load_from(&p)).unwrap_or_default()
    }
    fn load_from(p: &Path) -> Self {
        std::fs::read(p).ok().and_then(|b| serde_json::from_slice::<RiskDay>(&b).ok()).unwrap_or_default()
    }
    fn save_to(&self, p: &Path) -> Result<()> {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = p.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }
    /// Load, change and save under an exclusive lock on `<file>.lock`, dropping entries and
    /// halts from earlier session dates.
    fn update_at(p: &Path, now: i64, f: impl FnOnce(&mut RiskDay)) -> Result<RiskDay> {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(p.with_extension("lock"))?;
        lock.lock()?;
        let mut r = Self::load_from(p);
        r.entries.retain(|e| e.day == session_day(market_of(&e.symbol), now));
        r.halts.retain(|h| h.day == session_day(mk_of_key(&h.market), now));
        f(&mut r);
        let out = r.save_to(p).map(|_| r);
        let _ = lock.unlock();
        out
    }
    /// Entries on each market's current session date, both engines.
    pub fn entries_today(&self, now: i64) -> usize {
        self.entries.iter().filter(|e| e.day == session_day(market_of(&e.symbol), now)).count()
    }
    /// Entries in `sym` (by its market-qualified ticker) on its market's current session date.
    pub fn attempts(&self, sym: &str, now: i64) -> usize {
        let want = crate::market::qsym(sym);
        let day = session_day(market_of(sym), now);
        self.entries.iter().filter(|e| e.day == day && crate::market::qsym(&e.symbol) == want).count()
    }
    /// Why `mk` is stopped for its current session date, if it is.
    pub fn halted_for(&self, mk: Market, now: i64) -> Option<String> {
        let day = session_day(mk, now);
        self.halts.iter().find(|h| h.market == mk_key(mk) && h.day == day).map(|h| h.why.clone())
    }
    /// Why any market is stopped today (the Algo trades both and stops as a whole).
    pub fn halted_any(&self, now: i64) -> Option<String> {
        self.halted_for(Market::Us, now).or_else(|| self.halted_for(Market::Asx, now))
    }
    /// Record an entry sent by `source`.
    pub fn record(sym: &str, source: Source, now: i64) {
        if let Some(p) = ledger_path() {
            let _ = Self::record_at(&p, sym, source, now);
        }
    }
    fn record_at(p: &Path, sym: &str, source: Source, now: i64) -> Result<RiskDay> {
        let day = session_day(market_of(sym), now);
        Self::update_at(p, now, |r| r.entries.push(EntryRec { symbol: sym.to_string(), source: source.name().into(), t: now, day }))
    }
    /// Stop both engines in both markets for the rest of each market's session date. Returns
    /// false when they already were.
    pub fn halt(why: &str, now: i64) -> bool {
        ledger_path().is_some_and(|p| Self::halt_at(&p, why, now))
    }
    fn halt_at(p: &Path, why: &str, now: i64) -> bool {
        let mut added = false;
        let _ = Self::update_at(p, now, |r| {
            for mk in [Market::Us, Market::Asx] {
                if r.halted_for(mk, now).is_none() {
                    r.halts.push(HaltRec { market: mk_key(mk).into(), day: session_day(mk, now), why: why.to_string() });
                    added = true;
                }
            }
        });
        added
    }
}

/// Stop both engines for the rest of today: the shared halt, then the Day Trader is told to
/// flatten (the Algo flattens on its next pass when it reads the halt). False when already done.
pub fn halt_both(why: &str, now: i64) -> bool {
    if !RiskDay::halt(why, now) {
        return false;
    }
    let _ = crate::daytrade::queue_cmd("flatten", "", "risk manager");
    true
}

// ───────────────────────────── kill switch ─────────────────────────────

/// The global kill switch, kept in `kill_switch.json` in the data folder so it survives a
/// restart. While it is on both engines flatten what they opened and send no new entries.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct KillState {
    pub at: i64,
    pub by: String,
    pub reason: String,
}

impl KillState {
    /// "pressed in the app at 10:31 (reason)".
    pub fn describe(&self) -> String {
        let when = chrono::DateTime::from_timestamp(self.at, 0).map(|t| t.with_timezone(&chrono::Local).format("%a %H:%M").to_string()).unwrap_or_default();
        let why = if self.reason.is_empty() { String::new() } else { format!(": {}", self.reason) };
        format!("switched on by {} {when}{why}", if self.by.is_empty() { "you" } else { &self.by })
    }
}

fn kill_path() -> Option<PathBuf> {
    crate::config::Config::data_dir().map(|d| d.join("kill_switch.json"))
}

/// The kill switch, when it is on.
pub fn killed() -> Option<KillState> {
    kill_path().and_then(|p| killed_at(&p))
}

/// A kill file that exists but can't be read still counts as on (fail safe).
fn killed_at(p: &Path) -> Option<KillState> {
    match std::fs::read(p) {
        Ok(b) => Some(serde_json::from_slice(&b).unwrap_or_else(|_| KillState { reason: "kill switch file unreadable".into(), ..Default::default() })),
        Err(_) => None,
    }
}

fn kill_at(p: &Path, by: &str, reason: &str, now: i64) -> Result<KillState> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let k = KillState { at: now, by: by.to_string(), reason: reason.to_string() };
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&k)?)?;
    std::fs::rename(&tmp, p)?;
    Ok(k)
}

fn rearm_at(p: &Path) -> Result<bool> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Day Trader commands the kill switch queues: "flatten" only.
const KILL_CMDS: &[&str] = &["flatten"];

/// Switch the kill switch on: saved first (so it holds even if the rest fails), then the Day
/// Trader is told to flatten. The Algo flattens on its next pass when it reads it.
pub fn kill(by: &str, reason: &str) -> Result<KillState> {
    let p = kill_path().context("no data folder")?;
    let k = kill_at(&p, by, reason, chrono::Utc::now().timestamp())?;
    crate::store::record("kill_switch", "", "", &serde_json::json!({ "on": true, "by": by, "reason": reason }));
    // Only "flatten": a "stop" could halt the Day Trader before its closes finish, and every
    // pass refuses entries while the switch is on.
    for c in KILL_CMDS {
        let _ = crate::daytrade::queue_cmd(c, "", by);
    }
    Ok(k)
}

/// Switch the kill switch off. Engines stay stopped until you start them again. Returns false
/// when it was not on.
pub fn rearm(by: &str) -> Result<bool> {
    let p = kill_path().context("no data folder")?;
    let was = rearm_at(&p)?;
    if was {
        crate::store::record("kill_switch", "", "", &serde_json::json!({ "on": false, "by": by }));
    }
    Ok(was)
}

// ───────────────────────────── reconnect and watchdog ─────────────────────────────

/// Exponential backoff for reconnecting to IB Gateway: 5 s, 10 s, 20 s, 40 s, then 60 s.
#[derive(Debug, Clone, Default)]
pub struct Backoff {
    fails: u32,
    next: i64,
}

impl Backoff {
    /// Wait before the next try after `fails` failures in a row.
    pub fn delay(fails: u32) -> i64 {
        if fails == 0 {
            return 0;
        }
        (5i64 << (fails - 1).min(4)).min(60)
    }
    /// May it try now?
    pub fn due(&self, now: i64) -> bool {
        now >= self.next
    }
    /// A try failed: the next waits longer. Returns the wait in seconds.
    pub fn fail(&mut self, now: i64) -> i64 {
        self.fails = self.fails.saturating_add(1);
        let d = Self::delay(self.fails);
        self.next = now + d;
        d
    }
    /// Connected again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    /// Seconds until the next try (0 when due).
    pub fn wait(&self, now: i64) -> i64 {
        (self.next - now).max(0)
    }
    pub fn fails(&self) -> u32 {
        self.fails
    }
}

/// When each engine last ran, last reached its broker and last had prices (unix seconds; 0 =
/// never), and how many positions it holds.
#[derive(Debug, Clone, Default)]
pub struct Health {
    pub name: &'static str,
    pub open: usize,
    pub beat: i64,
    pub broker: i64,
    pub prices: i64,
}

/// What is stale for an engine that holds positions; None when all is well.
#[derive(Debug, Clone, PartialEq)]
pub struct Stale {
    /// Stable identity of the problem (engine and what is stale, no durations): the watchdog
    /// alerts again only when it changes.
    pub key: String,
    /// In words, with how long.
    pub msg: String,
}

/// What is stale for an engine that holds positions; None when all is well.
pub fn stale(h: &Health, now: i64, max_age: i64) -> Option<Stale> {
    if h.open == 0 {
        return None;
    }
    let (mut keys, mut out) = (vec![], vec![]);
    if h.beat <= 0 {
        keys.push("loop");
        out.push("its loop has not run at all".to_string());
    }
    // A broker or price time of 0 is unknown (an engine built before the watchdog): not judged.
    for (k, what, t) in [("loop", "its loop has not run", h.beat), ("broker", "IB Gateway has not answered", h.broker), ("prices", "no fresh prices", h.prices)] {
        if t > 0 && now - t > max_age {
            keys.push(k);
            out.push(format!("{what} for {} min", (now - t + 30) / 60));
        }
    }
    (!out.is_empty()).then(|| Stale { key: format!("{}:{}", h.name, keys.join("+")), msg: format!("{} holds {} position(s) but {}.", h.name, h.open, out.join(", ")) })
}

/// Several engines' problems as one (keys and messages joined); None when none.
pub fn merge(list: Vec<Stale>) -> Option<Stale> {
    (!list.is_empty()).then(|| Stale { key: list.iter().map(|s| s.key.as_str()).collect::<Vec<_>>().join("|"), msg: list.iter().map(|s| s.msg.as_str()).collect::<Vec<_>>().join(" ") })
}

/// Turns stale checks into alerts: one when a problem starts or changes, a reminder every 10
/// minutes while it lasts, and one when it clears.
#[derive(Debug, Clone, Default)]
pub struct Watchdog {
    last: String,
    at: i64,
}

impl Watchdog {
    /// The alert to raise now (title, message), if any. A problem with the same key as the last
    /// alert (only its durations changed) is repeated every 10 minutes, not every pass.
    pub fn step(&mut self, now: i64, problem: Option<Stale>) -> Option<(String, String)> {
        match problem {
            Some(p) => {
                if p.key != self.last || now - self.at >= 600 {
                    self.last = p.key.clone();
                    self.at = now;
                    Some(("tvscan · TRADING WATCHDOG".into(), format!("{} Check IB Gateway and the open positions now.", p.msg)))
                } else {
                    None
                }
            }
            None if !self.last.is_empty() => {
                self.last.clear();
                Some(("tvscan · watchdog".into(), "Back to normal: the engines, IB Gateway and prices are live again.".into()))
            }
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> AccountSnapshot {
        AccountSnapshot { account: "U1".into(), currency: "USD".into(), net_liq: 100_000.0, buying_power: 200_000.0, day_pnl: Some(0.0), day_trades_left: Some(-1), fx: [("USD".to_string(), 1.0), ("AUD".to_string(), 0.66)].into_iter().collect(), at: 1_000 }
    }
    fn prop() -> Proposal {
        // 100 shares, $2 risk each: $200 at the stop (0.2% of 100k), $5,000 value (5%).
        Proposal { source: Source::Algo, symbol: "AAPL".into(), long: true, qty: 100.0, entry: 50.0, stop: 48.0, mult: 1.0, intraday: true, bid: None, ask: None }
    }
    fn ok(b: &Book, p: &Proposal) -> std::result::Result<(), Veto> {
        check(&RiskCfg::default(), Some(&snap()), true, b, p, 1_010)
    }

    #[test]
    fn a_normal_trade_passes() {
        assert_eq!(ok(&Book::default(), &prop()), Ok(()));
    }

    #[test]
    fn config_without_a_risk_section_loads_with_the_defaults() {
        let c: crate::config::Config = toml::from_str("[algo]\narmed = false\n").unwrap();
        assert_eq!(c.risk.risk_per_trade_pct, 0.5);
        assert_eq!(c.risk.max_entries_per_day, 6);
        let part: RiskCfg = toml::from_str("daily_loss_pct = 1.0").unwrap();
        assert_eq!(part.daily_loss_pct, 1.0);
        assert_eq!(part.max_position_pct, 20.0);
    }

    #[test]
    fn per_trade_risk_is_half_a_percent_of_netliq() {
        let p = Proposal { qty: 251.0, ..prop() }; // $502 at the stop, limit $500
        assert!(matches!(ok(&Book::default(), &p), Err(Veto::TradeRisk { .. })));
        assert_eq!(ok(&Book::default(), &Proposal { qty: 250.0, ..prop() }), Ok(()));
        // fit_qty sizes it down to what fits.
        assert_eq!(fit_qty(&RiskCfg::default(), Some(&snap()), &p), Some(250.0));
    }

    #[test]
    fn stress_regime_halves_the_per_trade_risk() {
        let half = Book { regime_mult: 0.5, ..Default::default() };
        // $500 at the stop fits normally, not at half size ($250).
        assert!(matches!(ok(&half, &Proposal { qty: 250.0, ..prop() }), Err(Veto::TradeRisk { .. })));
        assert_eq!(ok(&half, &Proposal { qty: 125.0, ..prop() }), Ok(()));
        // A multiplier above 1 never raises the limit.
        let big = Book { regime_mult: 3.0, ..Default::default() };
        assert!(matches!(ok(&big, &Proposal { qty: 251.0, ..prop() }), Err(Veto::TradeRisk { .. })));
    }

    #[test]
    fn daily_loss_blocks_entries_and_trips_the_halt() {
        let mut s = snap();
        s.day_pnl = Some(-2_000.0);
        let r = check(&RiskCfg::default(), Some(&s), true, &Book::default(), &prop(), 1_010);
        assert!(matches!(r, Err(Veto::DailyLoss { .. })), "{r:?}");
        assert!(daily_loss_hit(&RiskCfg::default(), Some(&s), 0.0).is_some());
        // The engines' own loss counts when IBKR's figure is missing or smaller.
        s.day_pnl = None;
        assert!(daily_loss_hit(&RiskCfg::default(), Some(&s), -1_999.0).is_none());
        assert!(daily_loss_hit(&RiskCfg::default(), Some(&s), -2_000.0).is_some());
        s.day_pnl = Some(-100.0);
        assert!(daily_loss_hit(&RiskCfg::default(), Some(&s), -2_500.0).is_some());
        assert!(daily_loss_hit(&RiskCfg::default(), None, -1e9).is_none());
    }

    #[test]
    fn open_risk_across_both_engines_is_capped() {
        let b = Book { open_risk: 1_900.0, ..Default::default() };
        assert!(matches!(ok(&b, &prop()), Err(Veto::OpenRisk { .. })));
        let b = Book { open_risk: 1_800.0, ..Default::default() };
        assert_eq!(ok(&b, &prop()), Ok(()));
    }

    #[test]
    fn entry_counts_per_day_and_per_stock() {
        assert!(matches!(ok(&Book { entries_today: 6, ..Default::default() }, &prop()), Err(Veto::Entries { n: 6, max: 6 })));
        assert!(matches!(ok(&Book { symbol_attempts: 2, ..Default::default() }, &prop()), Err(Veto::Attempts { .. })));
        assert_eq!(ok(&Book { entries_today: 5, symbol_attempts: 1, ..Default::default() }, &prop()), Ok(()));
    }

    #[test]
    fn position_value_and_buying_power() {
        let mut s = snap();
        s.net_liq = 1_000_000.0;
        // $50 x 4,001 = $200,050 > 20% of 1M.
        let p = Proposal { qty: 4_001.0, stop: 49.99, ..prop() };
        assert!(matches!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &p, 1_010), Err(Veto::PositionSize { .. })));
        s.buying_power = 10_000.0;
        let p = Proposal { qty: 1_000.0, stop: 49.99, ..prop() };
        assert!(matches!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &p, 1_010), Err(Veto::BuyingPower { .. })));
        // A future's notional value is not capped.
        let f = Proposal { symbol: "MES=F".into(), qty: 1.0, entry: 6000.0, stop: 5990.0, mult: 5.0, ..prop() };
        assert_eq!(check(&RiskCfg::default(), Some(&snap()), true, &Book::default(), &f, 1_010), Ok(()));
    }

    #[test]
    fn pattern_day_trader_rule() {
        let mut s = snap();
        s.net_liq = 20_000.0;
        let p = Proposal { qty: 10.0, ..prop() };
        s.day_trades_left = Some(0);
        assert!(matches!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &p, 1_010), Err(Veto::Pdt { .. })));
        // ASX stocks and futures are not covered.
        let asx = Proposal { symbol: "BHP.AX".into(), qty: 10.0, entry: 45.0, stop: 44.0, ..prop() };
        assert_eq!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &asx, 1_010), Ok(()));
        let fut = Proposal { symbol: "MES=F".into(), qty: 1.0, entry: 6000.0, stop: 5999.0, mult: 5.0, ..prop() };
        assert_eq!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &fut, 1_010), Ok(()));
        // Unknown under the line: allowed, with a warning.
        s.day_trades_left = None;
        assert_eq!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &p, 1_010), Ok(()));
        assert!(pdt_unknown(&RiskCfg::default(), Some(&s), &p));
        assert!(!pdt_unknown(&RiskCfg::default(), Some(&s), &asx));
        assert!(pdt_note_once("2026-12-21").is_some());
        assert!(pdt_note_once("2026-12-21").is_none());
        // Day trades left, or a swing trade: fine.
        s.day_trades_left = Some(2);
        assert_eq!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &p, 1_010), Ok(()));
        s.day_trades_left = Some(0);
        assert_eq!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &Proposal { intraday: false, ..p.clone() }, 1_010), Ok(()));
        // Over the line nothing is counted.
        s.net_liq = 30_000.0;
        assert_eq!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &p, 1_010), Ok(()));
    }

    #[test]
    fn spread_ok_by_price_and_by_r() {
        let cfg = RiskCfg::default();
        assert_eq!(spread_ok(49.995, 50.005, 1.0, &cfg), Ok(()), "0.02%, 0.01R");
        let (pct, r) = spread_ok(49.95, 50.05, 5.0, &cfg).unwrap_err();
        assert!((pct - 0.2).abs() < 1e-9 && (r - 0.02).abs() < 1e-9, "0.2% of the price is too wide");
        let (_, r) = spread_ok(49.99, 50.01, 0.08, &cfg).unwrap_err();
        assert!((r - 0.25).abs() < 1e-9, "0.25R on an 8-cent stop is too wide");
        // Quotes that can't be judged pass (the check stays inactive).
        assert_eq!(spread_ok(0.0, 50.0, 1.0, &cfg), Ok(()));
        assert_eq!(spread_ok(50.1, 50.0, 1.0, &cfg), Ok(()), "crossed");
        assert_eq!(spread_ok(f64::NAN, 50.0, 1.0, &cfg), Ok(()));
    }

    #[test]
    fn a_quote_through_the_stop_is_caught() {
        assert!(quote_through_stop(true, 98.9, 99.0, 99.0), "long: the ask at the stop");
        assert!(!quote_through_stop(true, 99.0, 99.02, 99.0));
        assert!(quote_through_stop(false, 101.0, 101.05, 101.0), "short: the bid at the stop");
        assert!(!quote_through_stop(false, 100.9, 100.95, 101.0));
    }

    #[test]
    fn no_quote_noted_once_per_symbol_per_day() {
        assert!(no_quote_note_once("ZZTEST", "2026-12-21"));
        assert!(!no_quote_note_once("ZZTEST", "2026-12-21"));
        assert!(no_quote_note_once("ZZTEST2", "2026-12-21"));
        assert!(no_quote_note_once("ZZTEST", "2026-12-22"), "a new day logs again");
        assert!(no_quote_note_once("ASX:ZZTEST", "2026-12-22"), "another market's listing is another symbol");
        assert!(!no_quote_note_once("ZZTEST.AX", "2026-12-22"));
    }

    #[test]
    fn spread_checked_only_with_a_bid_and_ask() {
        // 0.2% wide: over 0.15%.
        let p = Proposal { bid: Some(49.95), ask: Some(50.05), ..prop() };
        assert!(matches!(ok(&Book::default(), &p), Err(Veto::Spread { .. })));
        // 0.04% wide but 0.25R on a $0.08 stop.
        let p = Proposal { bid: Some(49.99), ask: Some(50.01), stop: 49.92, qty: 10.0, ..prop() };
        assert!(matches!(ok(&Book::default(), &p), Err(Veto::Spread { .. })));
        assert_eq!(ok(&Book::default(), &Proposal { bid: Some(49.995), ask: Some(50.005), ..prop() }), Ok(()));
        assert_eq!(ok(&Book::default(), &prop()), Ok(()));
    }

    #[test]
    fn no_account_data_blocks_entries_for_ibkr_only() {
        let r = check(&RiskCfg::default(), None, true, &Book::default(), &prop(), 1_010);
        assert!(matches!(r, Err(Veto::NoAccount(_))));
        let old = check(&RiskCfg::default(), Some(&snap()), true, &Book::default(), &prop(), 1_000 + 301);
        assert!(matches!(old, Err(Veto::NoAccount(_))));
        // Another broker: the account rules are skipped.
        assert_eq!(check(&RiskCfg::default(), None, false, &Book::default(), &prop(), 1_010), Ok(()));
    }

    #[test]
    fn kill_and_halt_win_even_with_the_rules_off() {
        let off = RiskCfg { enabled: false, ..Default::default() };
        let b = Book { kill: Some(KillState { at: 1, by: "cli".into(), reason: "test".into() }), ..Default::default() };
        assert!(matches!(check(&off, None, true, &b, &prop(), 0), Err(Veto::Killed(_))));
        let b = Book { halted: "daily loss".into(), ..Default::default() };
        assert!(matches!(check(&off, None, true, &b, &prop(), 0), Err(Veto::Halted(_))));
        assert_eq!(check(&off, None, true, &Book::default(), &prop(), 0), Ok(()));
    }

    #[test]
    fn asx_trades_are_converted_and_need_a_rate() {
        // 1,000 shares x A$1 risk = A$1,000 = US$660: over the US$500 limit.
        let p = Proposal { symbol: "BHP.AX".into(), qty: 1_000.0, entry: 45.0, stop: 44.0, ..prop() };
        assert!(matches!(ok(&Book::default(), &p), Err(Veto::TradeRisk { .. })));
        // A$1 risk = US$0.66 a share fits 757, but A$45 = US$29.70 a share caps the value at 673.
        assert_eq!(fit_qty(&RiskCfg::default(), Some(&snap()), &p), Some(673.0));
        let mut s = snap();
        s.fx.remove("AUD");
        assert!(matches!(check(&RiskCfg::default(), Some(&s), true, &Book::default(), &Proposal { qty: 10.0, ..p }, 1_010), Err(Veto::NoFx(_))));
    }

    #[test]
    fn invalid_orders_are_refused() {
        assert!(matches!(ok(&Book::default(), &Proposal { stop: 51.0, ..prop() }), Err(Veto::Invalid(_))));
        assert!(matches!(ok(&Book::default(), &Proposal { qty: 0.0, ..prop() }), Err(Veto::Invalid(_))));
    }

    #[test]
    fn snapshot_from_ibkr_rows() {
        let r = |a: &str, t: &str, v: &str, c: &str| (a.to_string(), t.to_string(), v.to_string(), c.to_string());
        let rows = vec![
            r("U1", "NetLiquidation", "52000.5", "USD"),
            r("U1", "BuyingPower", "104000", "USD"),
            r("U1", "DayTradesRemaining", "-1", ""),
            r("U1", "ExchangeRate", "1.00", "BASE"),
            r("U1", "ExchangeRate", "0.655", "AUD"),
            r("U2", "NetLiquidation", "999", "USD"),
        ];
        let s = AccountSnapshot::from_rows("U1", &rows, Some(-12.0), 5).unwrap();
        assert_eq!((s.net_liq, s.buying_power, s.day_trades_left, s.currency.as_str()), (52000.5, 104000.0, Some(-1), "USD"));
        assert_eq!(s.to_base(100.0, "AUD"), Some(65.5));
        assert_eq!(s.to_base(100.0, "USD"), Some(100.0));
        assert_eq!(s.to_base(100.0, "EUR"), None);
        assert!(AccountSnapshot::from_rows("U9", &rows, None, 5).is_err());
        assert_eq!(AccountSnapshot::from_rows("", &rows, None, 5).unwrap().account, "U1");
    }

    #[test]
    fn open_risk_and_day_pnl_from_both_engines() {
        let mut algo = AlgoState::default();
        algo.positions.push(crate::autotrade::AlgoPos { symbol: "AAPL".into(), qty: 10.0, entry: 100.0, stop: 98.0, last: 99.0, long: true, ..Default::default() });
        algo.positions.push(crate::autotrade::AlgoPos { symbol: "BHP.AX".into(), qty: 100.0, entry: 45.0, stop: 44.0, last: 45.0, long: true, ..Default::default() });
        let mut day = DayState::default();
        // Entry still working: its full size counts.
        day.trades.push(crate::daytrade::DayTrade { symbol: "TSLA".into(), open: true, qty: 50.0, entry: 200.0, stop: 199.0, long: true, ..Default::default() });
        // Filled 20, marked down $0.50.
        day.trades.push(crate::daytrade::DayTrade { symbol: "AMD".into(), open: true, filled: true, held: 20.0, qty: 40.0, entry: 100.0, stop: 99.0, mark: 99.5, long: true, ..Default::default() });
        // Closed trades risk nothing.
        day.trades.push(crate::daytrade::DayTrade { symbol: "NVDA".into(), open: false, filled: true, qty: 40.0, entry: 100.0, stop: 90.0, pnl: -30.0, ..Default::default() });
        let s = snap();
        let fx = |x: f64, c: &str| s.to_base_or_par(x, c);
        // 20 + 100 x 0.66 + 50 + 20 = 156
        assert!((open_risk(&algo, &day, fx) - 156.0).abs() < 1e-9);
        // Mon 21 Dec 2026 15:00 New York; the trades above count as today's.
        let now = chrono::TimeZone::with_ymd_and_hms(&chrono_tz::America::New_York, 2026, 12, 21, 15, 0, 0).unwrap().timestamp();
        for t in day.trades.iter_mut() {
            t.opened = now - 3_600;
            t.closed = if t.open { 0 } else { now - 600 };
        }
        for p in algo.positions.iter_mut() {
            p.opened = now - 3_600;
        }
        // Algo open: -10 (AAPL); day: -10 (AMD) - 30 (NVDA).
        assert!((engines_day_pnl(&algo, &day, now, fx) - -50.0).abs() < 1e-9);
        // A Day Trader loss closed yesterday no longer counts.
        day.trades[2].closed = now - 86_400;
        assert!((engines_day_pnl(&algo, &day, now, fx) - -20.0).abs() < 1e-9);
    }

    #[test]
    fn a_swing_loss_from_earlier_days_is_not_todays_loss() {
        let now = chrono::TimeZone::with_ymd_and_hms(&chrono_tz::America::New_York, 2026, 12, 21, 11, 0, 0).unwrap().timestamp();
        // Bought at 100 last week; it closed at 90 on Friday.
        let mut p = crate::autotrade::AlgoPos { symbol: "AAPL".into(), qty: 10.0, entry: 100.0, stop: 80.0, long: true, opened: now - 7 * 86_400, last: 90.0, ..Default::default() };
        // First price today is 90 (the day's base), now 89: today's change is -10, not -110.
        p.mark(90.0, now - 3_600);
        p.mark(89.0, now);
        let mut algo = AlgoState::default();
        algo.positions.push(p.clone());
        assert!((algo.today_change(Market::Us, now) - -10.0).abs() < 1e-9);
        // Closed today at 89 with -110 in all: -100 of it came in from earlier days.
        let trade = crate::autotrade::AlgoTrade { symbol: "AAPL".into(), pnl: -110.0, prior: p.prior_pnl(&session_day(Market::Us, now)), closed: now, ..Default::default() };
        let done = AlgoState { trades: vec![trade], ..Default::default() };
        assert!((done.today_change(Market::Us, now) - -10.0).abs() < 1e-9);
        // Opened today: measured from the entry.
        let mut q = crate::autotrade::AlgoPos { symbol: "MSFT".into(), qty: 10.0, entry: 100.0, stop: 98.0, long: true, opened: now - 600, ..Default::default() };
        q.mark(101.0, now - 600);
        q.mark(99.0, now);
        assert!((AlgoState { positions: vec![q], ..Default::default() }.today_change(Market::Us, now) - -10.0).abs() < 1e-9);
    }

    #[test]
    fn ledger_counts_each_markets_own_session_date() {
        let dir = std::env::temp_dir().join(format!("tvscan-risk-{}", std::process::id()));
        let p = dir.join("risk_day.json");
        let _ = std::fs::remove_file(&p);
        let ny = |d: u32, h: u32| chrono::TimeZone::with_ymd_and_hms(&chrono_tz::America::New_York, 2026, 12, d, h, 0, 0).unwrap().timestamp();
        // Mon 21 Dec 15:00 New York = Tue 22 Dec 07:00 Sydney.
        let t = ny(21, 15);
        RiskDay::record_at(&p, "AAPL", Source::Algo, t).unwrap();
        RiskDay::record_at(&p, "NASDAQ:AAPL", Source::DayTrader, t).unwrap();
        RiskDay::record_at(&p, "BHP.AX", Source::Algo, t).unwrap();
        let r = RiskDay::load_from(&p);
        assert_eq!(r.entries_today(t), 3);
        assert_eq!(r.attempts("aapl", t), 2);
        assert_eq!(r.attempts("MSFT", t), 0);
        // New York midnight (Tue 22 Dec 16:00 Sydney, still the same ASX day): the US entries
        // are yesterday's, the ASX one still counts.
        let after = ny(22, 0) + 60;
        assert_eq!(r.entries_today(after), 1);
        assert_eq!(r.attempts("BHP.AX", after), 1);
        // A halt covers each market's current session date.
        assert!(RiskDay::halt_at(&p, "daily loss", t));
        assert!(!RiskDay::halt_at(&p, "again", t));
        let r = RiskDay::load_from(&p);
        assert_eq!(r.halted_for(Market::Us, t).as_deref(), Some("daily loss"));
        assert!(r.halted_for(Market::Us, after).is_none());
        assert_eq!(r.halted_for(Market::Asx, after).as_deref(), Some("daily loss"));
        assert!(r.halted_any(after).is_some());
        // The next write drops what is no longer today.
        RiskDay::record_at(&p, "MSFT", Source::Algo, ny(23, 10)).unwrap();
        let r = RiskDay::load_from(&p);
        assert_eq!(r.entries.len(), 1);
        assert!(r.halts.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_writes_from_two_threads_are_never_lost() {
        let dir = std::env::temp_dir().join(format!("tvscan-risk-lock-{}", std::process::id()));
        let p = dir.join("risk_day.json");
        let _ = std::fs::remove_file(&p);
        let t = chrono::TimeZone::with_ymd_and_hms(&chrono_tz::America::New_York, 2026, 12, 21, 11, 0, 0).unwrap().timestamp();
        let hs: Vec<_> = (0..4)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for k in 0..10 {
                        RiskDay::record_at(&p, &format!("S{i}{k}"), Source::Algo, t).unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(RiskDay::load_from(&p).entries.len(), 40);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_switch_persists_until_rearmed_and_fails_safe() {
        let dir = std::env::temp_dir().join(format!("tvscan-kill-{}", std::process::id()));
        let p = dir.join("kill_switch.json");
        let _ = std::fs::remove_file(&p);
        assert!(killed_at(&p).is_none());
        kill_at(&p, "cli", "testing", 100).unwrap();
        let k = killed_at(&p).unwrap();
        assert_eq!((k.by.as_str(), k.reason.as_str(), k.at), ("cli", "testing", 100));
        // A damaged file still counts as on.
        std::fs::write(&p, "{not json").unwrap();
        assert!(killed_at(&p).is_some());
        assert!(rearm_at(&p).unwrap());
        assert!(killed_at(&p).is_none());
        assert!(!rearm_at(&p).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_flattens_the_day_trader_but_never_stops_it_mid_close() {
        assert_eq!(KILL_CMDS, &["flatten"]);
    }

    #[test]
    fn backoff_doubles_to_a_minute() {
        let delays: Vec<i64> = (1..=7).map(Backoff::delay).collect();
        assert_eq!(delays, vec![5, 10, 20, 40, 60, 60, 60]);
        let mut b = Backoff::default();
        assert!(b.due(0));
        assert_eq!(b.fail(100), 5);
        assert!(!b.due(104) && b.due(105));
        assert_eq!(b.fail(105), 10);
        assert_eq!(b.wait(110), 5);
        b.reset();
        assert!(b.due(0) && b.fails() == 0);
    }

    #[test]
    fn watchdog_alerts_only_with_positions_and_repeats_every_ten_minutes() {
        let h = Health { name: "The algo", open: 1, beat: 1_000, broker: 1_000, prices: 1_000 };
        assert!(stale(&h, 1_100, 120).is_none());
        let msg = stale(&h, 1_200, 120).unwrap().msg;
        assert!(msg.contains("loop") && msg.contains("IB Gateway") && msg.contains("prices"), "{msg}");
        let gw = Health { broker: 800, ..h.clone() };
        let m = stale(&gw, 1_100, 120).unwrap().msg;
        assert!(m.contains("IB Gateway") && !m.contains("loop"), "{m}");
        assert!(stale(&Health { open: 0, ..gw.clone() }, 5_000, 120).is_none());
        // Unknown broker / price times are not judged; a loop that never ran is.
        assert!(stale(&Health { broker: 0, prices: 0, ..h.clone() }, 1_100, 120).is_none());
        assert!(stale(&Health { beat: 0, ..h.clone() }, 1_100, 120).unwrap().msg.contains("not run at all"));
        // The same problem growing older ("3 min", "4 min"...) keeps one key: alerted once, then
        // every 10 minutes, not every pass.
        let mut w = Watchdog::default();
        assert!(w.step(0, None).is_none());
        let mut alerts = 0;
        // Only IB Gateway is silent (since 800); the loop and prices stay fresh.
        let gw_at = |now: i64| Health { name: "The algo", open: 1, beat: now, broker: 800, prices: now };
        for k in 0..20 {
            let now = 1_200 + k * 30;
            let p = merge(stale(&gw_at(now), now, 120).into_iter().collect());
            if w.step(now, p).is_some() {
                alerts += 1;
            }
        }
        assert_eq!(alerts, 1, "durations alone must not re-alert");
        assert!(w.step(1_800, merge(stale(&gw_at(1_800), 1_800, 120).into_iter().collect())).is_some());
        // Something else going stale is a new alert at once.
        assert!(w.step(1_830, merge(stale(&Health { prices: 100, ..gw_at(1_830) }, 1_830, 120).into_iter().collect())).is_some());
        assert!(w.step(1_860, None).unwrap().1.contains("Back to normal"));
        assert!(w.step(1_890, None).is_none());
    }
}
