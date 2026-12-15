//! The auto-trader behind the Algo Trading tab: runs the strategies you picked on your stocks
//! and opens and closes positions on its own, within the money and risk limits you set.
//!
//! Safety rules, enforced here and not only in the UI:
//! - It trades only while armed, and only in the mode you chose: "sim" (simulated fills at live
//!   prices, no broker), "paper" (refuses a live account) or "live" (needs allow_live).
//! - Every position gets a protective stop. Each trade can lose at most `risk_pct` of capital at
//!   its stop, and positions never use more than the capital.
//! - After losing `daily_loss_pct` of capital in a day it closes everything and stops for the day.
//! - Intraday positions are closed 10 minutes before the close.
//! - It never touches a stock you already hold or have orders in at the broker, and it only
//!   closes positions it opened itself.

use crate::algo::{self, Phase, PosCtx, Series, Sig, Tf};
use crate::alpaca::Alpaca;
use crate::bars::{self, Bar};
use crate::config::AlgoCfg;
use crate::futures;
use crate::ibkr::{self, OrderType, Outcome, Position, Side, Ticket};
use crate::market::{qsym, tv_ticker, Market};
use crate::scanner::Scanner;
use crate::tws::Tws;
use anyhow::{bail, Result};
use chrono::Timelike;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Where orders go.
pub enum Venue {
    /// Simulated fills at live prices; nothing is sent anywhere.
    Sim,
    Alpaca(Alpaca),
    /// IB Gateway / TWS with the account to trade.
    Tws(Arc<Tws>, String),
    /// moomoo, Tiger or Saxo.
    Api(crate::brokers::Api),
}

impl Venue {
    pub fn name(&self) -> String {
        match self {
            Venue::Sim => "Simulated".into(),
            Venue::Alpaca(a) => format!("Alpaca {}", if a.paper { "paper" } else { "LIVE" }),
            Venue::Tws(_, acct) => format!("IBKR {} {acct}", if ibkr::is_paper(acct) { "paper" } else { "LIVE" }),
            Venue::Api(a) => a.name(),
        }
    }
    pub fn paper(&self) -> bool {
        match self {
            Venue::Sim => true,
            Venue::Alpaca(a) => a.paper,
            Venue::Tws(_, acct) => ibkr::is_paper(acct),
            Venue::Api(a) => a.paper(),
        }
    }
    async fn positions(&self) -> Result<Vec<Position>> {
        match self {
            Venue::Sim => Ok(vec![]),
            Venue::Alpaca(a) => a.positions().await,
            Venue::Tws(t, acct) => t.positions(acct).await,
            Venue::Api(a) => a.positions().await,
        }
    }
    async fn orders(&self) -> Result<Vec<ibkr::LiveOrder>> {
        match self {
            Venue::Sim => Ok(vec![]),
            Venue::Alpaca(a) => a.orders().await,
            Venue::Tws(t, _) => t.orders().await,
            Venue::Api(a) => a.orders().await,
        }
    }
    /// Fills of `sym` since `since` (unix seconds). Empty where the broker's fills aren't read
    /// (only IB Gateway / TWS for now).
    async fn fills(&self, sym: &str, since: i64) -> Result<Vec<ibkr::Fill>> {
        match self {
            Venue::Tws(t, acct) => t.fills(acct, &code(sym), since).await,
            _ => Ok(vec![]),
        }
    }
    /// Can trade futures (IB Gateway / TWS, and simulated fills).
    pub fn futures(&self) -> bool {
        matches!(self, Venue::Sim | Venue::Tws(..))
    }
    /// The contract month IBKR treats as the front month for a future ("202603"); empty when
    /// simulated.
    async fn front_month(&self, sym: &str) -> Result<String> {
        match self {
            Venue::Tws(t, _) => t.front_month(sym).await,
            Venue::Sim => Ok(String::new()),
            _ => bail!("{} can't trade futures in tvscan: use IBKR (IB Gateway or TWS)", self.name()),
        }
    }
    async fn place(&self, t: &Ticket) -> Result<Outcome> {
        if futures::is_future(&t.symbol) && !self.futures() {
            bail!("{} can't trade futures in tvscan: use IBKR (IB Gateway or TWS)", self.name());
        }
        match self {
            Venue::Sim => bail!("simulated"),
            Venue::Alpaca(a) => a.place(t).await,
            Venue::Tws(tw, acct) => tw.place(acct, t).await,
            Venue::Api(a) => a.place(t).await,
        }
    }
    async fn cancel(&self, id: &str) -> Result<()> {
        match self {
            Venue::Sim => Ok(()),
            Venue::Alpaca(a) => a.cancel(id).await,
            Venue::Tws(t, _) => t.cancel(id).await,
            Venue::Api(a) => a.cancel(id).await,
        }
    }
    /// Takes a stop and target with the entry. If not, tvscan watches the stop itself.
    pub fn brackets(&self) -> bool {
        match self {
            Venue::Api(a) => a.brackets(),
            _ => true,
        }
    }
}

/// What flat-by-the-close does with a position on this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlatBy {
    /// Not intraday, or not time yet.
    Keep,
    /// Send the closing order.
    Close,
    /// Due, but the broker doesn't list it on this pass: it may already be closed (its stop or
    /// target filled, or closed outside tvscan). Sending a closing order could open the opposite
    /// position, so leave it to the missing-position check.
    NotListed,
    /// Due, but the broker's position list couldn't be read: send nothing blind, try next pass.
    Unconfirmed,
}

/// Intraday positions are closed from 10 minutes before the close, and any still open from an
/// earlier day at once. `held` is the broker's list of held codes (None when it couldn't be
/// read); `sim` means simulated fills, where there is no broker to confirm with.
fn flat_by(p: &AlgoPos, now: i64, held: Option<&[String]>, sim: bool) -> FlatBy {
    if !p.intraday {
        return FlatBy::Keep;
    }
    let mk = Market::of(&p.symbol);
    let d = mk.at(now);
    let m = d.hour() * 60 + d.minute();
    if !(m + 10 >= mk.close_min() || mk.at(p.opened).date_naive() != d.date_naive()) {
        return FlatBy::Keep;
    }
    if sim {
        return FlatBy::Close;
    }
    match held {
        Some(h) if h.contains(&code(&p.symbol)) => FlatBy::Close,
        // Never seen at the broker: its entry order is still working or was cancelled; the
        // entry check cancels it, and there is nothing to close.
        Some(_) if !p.seen => FlatBy::Keep,
        Some(_) => FlatBy::NotListed,
        None => FlatBy::Unconfirmed,
    }
}

/// The average price a position of `qty` was closed at, from the broker's fills since it opened
/// (oldest first): the latest sells for a long, the latest buys for a short, up to `qty`. None
/// when those fills cover less than `qty` (part of the close isn't in the list).
fn exit_fill(fills: &[ibkr::Fill], long: bool, qty: f64) -> Option<f64> {
    if qty <= 0.0 {
        return None;
    }
    // A correction replaces the fill with the same id before its last ".".
    let mut kept: Vec<&ibkr::Fill> = vec![];
    for f in fills {
        let key = |x: &ibkr::Fill| x.exec_id.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_else(|| x.exec_id.clone());
        match kept.iter().position(|k| !f.exec_id.is_empty() && key(k) == key(f)) {
            Some(i) => kept[i] = f,
            None => kept.push(f),
        }
    }
    let (mut left, mut cost) = (qty, 0.0);
    for f in kept.iter().rev().filter(|f| f.bought != long) {
        let n = f.shares.min(left);
        cost += n * f.price;
        left -= n;
        if left <= 1e-9 {
            return Some(cost / qty);
        }
    }
    None
}

/// Bare exchange code as brokers report it: "BHP.AX" → "BHP", "NASDAQ:AAPL" → "AAPL".
/// Futures: the root ("MNQ=F" → "MNQ"), as IBKR reports it.
fn code(sym: &str) -> String {
    if let Some(f) = futures::spec(sym) {
        return f.root.to_string();
    }
    crate::scanner::bare(sym).trim_end_matches(".AX").replace('-', ".")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlgoPos {
    pub symbol: String,
    pub strategy: String,
    pub long: bool,
    pub qty: f64,
    pub entry: f64,
    pub stop: f64,
    pub target: Option<f64>,
    pub opened: i64,
    pub intraday: bool,
    pub last: f64,
    pub order_id: String,
    pub venue: String,
    /// No stop order at the broker (opened in pre-market / after hours): tvscan watches the stop.
    #[serde(default)]
    pub soft: bool,
    /// The broker has shown this position as held (so the entry filled).
    #[serde(default)]
    pub seen: bool,
    /// Futures: the contract month the position is in ("202603"), so it is closed in that month
    /// even after the front month rolls. Empty for stocks and simulated futures.
    #[serde(default)]
    pub contract: String,
    /// Passes in a row the broker has not listed this position (it is booked as closed only
    /// after several, so one bad read never closes it).
    #[serde(default)]
    pub missing: u32,
}

impl AlgoPos {
    pub fn pnl(&self) -> f64 {
        (self.last - self.entry) * self.qty * futures::mult(&self.symbol) * if self.long { 1.0 } else { -1.0 }
    }
    /// The symbol to send orders for: the pinned contract month for a future.
    fn order_symbol(&self) -> String {
        if futures::is_future(&self.symbol) {
            futures::order_symbol(&self.symbol, &self.contract)
        } else {
            tv_ticker(&self.symbol)
        }
    }
}

/// Passes in a row a position must be missing at the broker before it is booked as closed.
const GONE_AFTER: u32 = 3;

/// "shares" or "contracts".
pub fn unit(sym: &str, qty: f64) -> &'static str {
    match (futures::is_future(sym), qty == 1.0) {
        (true, true) => "contract",
        (true, false) => "contracts",
        (false, true) => "share",
        (false, false) => "shares",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlgoTrade {
    pub symbol: String,
    pub strategy: String,
    pub long: bool,
    pub qty: f64,
    pub entry: f64,
    pub exit: f64,
    pub opened: i64,
    pub closed: i64,
    pub pnl: f64,
    pub pnl_pct: f64,
    pub reason: String,
    pub venue: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LogLine {
    pub time: String,
    pub msg: String,
}

/// One stock × strategy on the live board: what the algo sees right now and what it will do.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BoardRow {
    pub symbol: String,
    pub strategy: String,
    pub price: f64,
    /// "regular session", "pre-market", "after hours" or "closed".
    pub phase: String,
    /// Short state: "IN LONG", "LONG SIGNAL", "SHORT SIGNAL", "no setup", "waiting", …
    pub state: String,
    /// What the strategy reads now and how far it is from a signal.
    pub detail: String,
    /// What the algo does about it next.
    pub next: String,
    /// 1 = long-ish, -1 = short-ish, 0 = nothing.
    pub tone: i8,
    /// Which side the strategy can take next: "Long", "Short" or "Long or short".
    #[serde(default)]
    pub side: String,
    /// The call: "STRONG BUY", "BUY", "SELL", "STRONG SELL", "HOLD LONG", "WAIT", …
    #[serde(default)]
    pub call: String,
    /// TradingView technical rating ("Strong Buy" … "Strong Sell") and analyst consensus.
    #[serde(default)]
    pub rating: String,
    #[serde(default)]
    pub rating_tone: i8,
    #[serde(default)]
    pub analysts: String,
    /// Planned (or actual) entry, stop and target; 0 when there is none.
    #[serde(default)]
    pub entry: f64,
    #[serde(default)]
    pub stop: f64,
    #[serde(default)]
    pub target: f64,
    /// The entry is "about here" (the trigger is an indicator, not a price level).
    #[serde(default)]
    pub approx: bool,
    /// How it gets out.
    #[serde(default)]
    pub exit: String,
    /// Set when your capital, most positions or risk limit can't buy one share of this trade.
    #[serde(default)]
    pub too_small: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlgoState {
    pub positions: Vec<AlgoPos>,
    pub trades: Vec<AlgoTrade>,
    /// Last bar each "symbol|strategy" acted on, so a signal is used once.
    pub acted: BTreeMap<String, i64>,
    /// Day an intraday "symbol|strategy" last entered (one trade a day).
    pub traded_day: BTreeMap<String, String>,
    /// Day the daily loss limit stopped trading.
    pub halted_day: String,
    pub log: Vec<LogLine>,
    pub last_tick: String,
    pub status: String,
    /// What the latest new bar showed, e.g. "Checked the Fri 12-04 close: 12 stocks, … no signals."
    #[serde(default)]
    pub last_check: String,
    /// Live board, rebuilt on every pass (also while stopped, as a preview).
    #[serde(default)]
    pub board: Vec<BoardRow>,
    #[serde(default)]
    pub board_time: String,
    /// Market phases now, e.g. "US pre-market · ASX closed".
    #[serde(default)]
    pub phase: String,
    /// When it can next trade, when nothing is open.
    #[serde(default)]
    pub next: String,
}

impl AlgoState {
    fn path() -> Option<PathBuf> {
        crate::config::Config::data_dir().map(|d| d.join("algo_state.json"))
    }
    pub fn load() -> Self {
        Self::path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    pub fn save(&self) -> Result<()> {
        if let Some(p) = Self::path() {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        }
        Ok(())
    }
    pub fn note(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        crate::store::record("algo_log", "", "", &serde_json::json!({ "msg": msg }));
        self.log.insert(0, LogLine { time: chrono::Local::now().format("%m-%d %H:%M:%S").to_string(), msg });
        self.log.truncate(300);
    }
    /// Realised P&L of trades closed on `day` (US date, YYYY-MM-DD).
    pub fn realised_on(&self, day: &str) -> f64 {
        self.trades.iter().filter(|t| Market::Us.at(t.closed).format("%Y-%m-%d").to_string() == day).map(|t| t.pnl).sum()
    }
    pub fn unrealised(&self) -> f64 {
        self.positions.iter().map(|p| p.pnl()).sum()
    }
    /// Today's profit or loss (closed + open) of one market's trades, in that market's currency.
    pub fn today_in(&self, day: &str, mk: Market) -> f64 {
        let closed: f64 = self
            .trades
            .iter()
            .filter(|t| Market::of(&t.symbol) == mk && Market::Us.at(t.closed).format("%Y-%m-%d").to_string() == day)
            .map(|t| t.pnl)
            .sum();
        closed + self.positions.iter().filter(|p| Market::of(&p.symbol) == mk).map(|p| p.pnl()).sum::<f64>()
    }
    pub fn total_realised(&self) -> f64 {
        self.trades.iter().map(|t| t.pnl).sum()
    }
}

/// Something the app should tell you about (notification and alert).
#[derive(Debug, Clone)]
pub enum Event {
    Entry { pos: AlgoPos, why: String },
    Exit { trade: AlgoTrade },
    Halt { msg: String },
}

/// The always-on web service (`tvscan-web serve`) writes this heartbeat while its trading
/// engine runs. While it is fresh, the desktop app does not trade itself: it shows the web
/// engine's state, so two engines never place the same orders.
pub const WEB_ENGINE_FILE: &str = "web_engine.json";

/// Is the web service's engine running (heartbeat in the last 90 seconds)?
pub fn web_engine_active() -> bool {
    let Some(p) = crate::config::Config::data_dir().map(|d| d.join(WEB_ENGINE_FILE)) else { return false };
    let Some(v) = std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) else { return false };
    v["heartbeat"].as_i64().is_some_and(|t| chrono::Utc::now().timestamp() - t < 90)
}

pub fn today() -> String {
    Market::Us.now().format("%Y-%m-%d").to_string()
}

/// How many shares (or futures contracts) the algo buys for a trade at `price` with a stop at
/// `stop`: the smaller of an equal slice of capital (capital ÷ most positions) and the count that
/// loses at most risk_pct of capital at the stop. When that is under one, the second value says
/// why in plain words and how much capital these settings would need.
///
/// A futures contract counts at its full value (price × multiplier) against the slice, the same
/// as stocks: the algo never uses leverage, whatever margin the broker would allow.
pub fn size(cfg: &AlgoCfg, sym: &str, price: f64, stop: f64) -> (f64, Option<String>) {
    let mk = Market::of(sym);
    let mult = futures::mult(sym);
    let fut = futures::is_future(sym);
    let one = if fut { "contract" } else { "share" };
    let cur = mk.currency();
    let fp = |v: f64| format!("{cur}{}", crate::quant::fmt_px(v));
    let capital = cfg.capital_for(mk);
    let n = cfg.max_positions.max(1) as f64;
    let slice = capital / n;
    let risk_cap = capital * cfg.risk_pct / 100.0;
    let per_share = (price - stop).abs() * mult;
    let price = price * mult;
    if price <= 0.0 || per_share <= 0.0 {
        return (0.0, None);
    }
    let qty = (slice / price).floor().min((risk_cap / per_share).floor());
    if qty >= 1.0 {
        return (qty, None);
    }
    let mut why = vec![];
    if price > slice {
        why.push(format!(
            "1 {one} {} {} but each position gets {} ({} ÷ {} positions)",
            if fut { "is worth" } else { "costs" },
            fp(price),
            fp(slice),
            fp(capital),
            cfg.max_positions.max(1)
        ));
    }
    if per_share > risk_cap {
        why.push(format!(
            "the stop is {} away per {one} but a trade may lose at most {} ({}% of {})",
            fp(per_share),
            fp(risk_cap),
            cfg.risk_pct,
            fp(capital)
        ));
    }
    let need = (price * n).max(if cfg.risk_pct > 0.0 { per_share * 100.0 / cfg.risk_pct } else { f64::INFINITY });
    let which = if mk == Market::Asx { "ASX capital (AUD)" } else { "US capital (USD)" };
    let msg = format!("Too small to trade: {}. Needs about {} of {which} at these settings.", why.join("; and "), fp(need.ceil()));
    (0.0, Some(msg))
}

fn minute_of(mk: Market, t: i64) -> u32 {
    let d = mk.at(t);
    d.hour() * 60 + d.minute()
}

/// May the algo open or close a position on a `tf` signal now?
/// Regular session: from 5 minutes after the open; hourly strategies stop 45 minutes before the
/// close. Pre-market: any time. After hours: 16:15–19:45 ET (after the final daily bar).
fn entry_window(mk: Market, now: i64, tf: Tf, ph: Phase) -> bool {
    match ph {
        Phase::Regular => algo::in_session(mk, now, 5, if tf == Tf::Hourly { 45 } else { 0 }),
        Phase::Pre => tf == Tf::Daily,
        Phase::Post => tf == Tf::Daily && (mk.close_min() + 15..1185).contains(&minute_of(mk, now)),
        Phase::Closed => false,
    }
}

/// Live price per symbol (pre-market / after-hours price in those hours), and which symbols have
/// a real extended-hours price.
fn tech_label(r: f64) -> &'static str {
    match r {
        x if x >= 0.5 => "Strong Buy",
        x if x >= 0.1 => "Buy",
        x if x > -0.1 => "Neutral",
        x if x > -0.5 => "Sell",
        _ => "Strong Sell",
    }
}

fn ratings_of(rows: &[crate::scanner::Row]) -> HashMap<String, (Option<f64>, Option<f64>)> {
    rows.iter().map(|r| (qsym(&r.ticker), (r.rating, r.analyst_mark))).collect()
}

fn live_prices(rows: Vec<crate::scanner::Row>, now: i64) -> (HashMap<String, f64>, HashSet<String>) {
    let mut px = HashMap::new();
    let mut ext = HashSet::new();
    for r in rows {
        let Some(c) = r.close else { continue };
        let sym = qsym(&r.ticker);
        let pct = match algo::phase(Market::of(&sym), now) {
            Phase::Pre => r.premarket_change_pct,
            Phase::Post => r.postmarket_change_pct,
            _ => None,
        };
        match pct {
            Some(p) if p.is_finite() => {
                px.insert(sym.clone(), c * (1.0 + p / 100.0));
                ext.insert(sym);
            }
            _ => {
                px.insert(sym, c);
            }
        }
    }
    (px, ext)
}

/// Round to the symbol's price step (a future's tick, else the market's).
fn round_px(sym: &str, px: f64, up: bool) -> f64 {
    match futures::spec(sym) {
        Some(f) => f.round(px, up),
        None => round_tick(Market::of(sym), px, up),
    }
}

fn round_tick(mk: Market, px: f64, up: bool) -> f64 {
    let t = mk.tick(px);
    let q = px / t;
    let r = if up { q.ceil() } else { q.floor() } * t;
    (r * 1000.0).round() / 1000.0
}

#[derive(Default)]
pub struct Engine {
    cache: HashMap<(String, Tf), (i64, Vec<Bar>)>,
    /// "symbol|strategy|bar" signals already reported as waiting for the entry window.
    waiting: HashSet<String>,
    /// TradingView technical rating and analyst mark per symbol, from the last quote pass.
    ratings: HashMap<String, (Option<f64>, Option<f64>)>,
    /// Daily closes rebuilt from hourly bars per symbol ("Thu 12-10"), when the source had none.
    filled: HashMap<String, String>,
    /// Futures whose last quote failed (reported once until it works again).
    quote_errs: HashSet<String>,
    /// "symbol|strategy" whose price history failed, with the error: logged once, not on every
    /// pass, so one broken symbol can't push everything else out of the activity log.
    series_errs: HashMap<String, String>,
    /// Signals kept for a retry, with the reason, already reported once.
    retry_noted: HashSet<String>,
}

impl Engine {
    /// Live prices: stocks from TradingView (with pre-market / after-hours prices), futures from
    /// Yahoo (they trade nearly around the clock, so every price counts as an extended-hours one).
    async fn quotes(&mut self, sc: &Scanner, syms: &[String], now: i64, st: &mut AlgoState) -> Result<(HashMap<String, f64>, HashSet<String>)> {
        let tickers: Vec<String> = syms.iter().filter(|s| !futures::is_future(s)).map(|s| tv_ticker(s)).collect();
        let rows = sc.quotes(&tickers).await?;
        self.ratings = ratings_of(&rows);
        let (mut px, mut ext) = live_prices(rows, now);
        // Stocks TradingView has no quote for (new listings like SKHY): Yahoo's last price. It is
        // the regular-session price, so it does not count as a pre-market / after-hours price.
        let missing: Vec<String> = syms.iter().filter(|s| !futures::is_future(s) && !px.contains_key(*s)).cloned().collect();
        for sym in &missing {
            match bars::last_price(sc.http(), sym).await {
                Ok(p) => {
                    px.insert(sym.clone(), p);
                    self.quote_errs.remove(sym);
                }
                Err(e) => {
                    if self.quote_errs.insert(sym.clone()) {
                        st.note(format!("{sym}: no live price: {e:#}"));
                    }
                }
            }
        }
        for sym in syms.iter().filter(|s| futures::is_future(s)) {
            match bars::last_price(sc.http(), sym).await {
                Ok(p) => {
                    px.insert(sym.clone(), p);
                    ext.insert(sym.clone());
                    self.quote_errs.remove(sym);
                }
                Err(e) => {
                    if self.quote_errs.insert(sym.clone()) {
                        st.note(format!("{sym}: no live price: {e:#}"));
                    }
                }
            }
        }
        Ok((px, ext))
    }

    async fn series(&mut self, http: &reqwest::Client, sym: &str, tf: Tf, now: i64) -> Result<Series> {
        let max_age = if tf == Tf::Hourly { 240 } else { 1800 };
        let key = (sym.to_string(), tf);
        let mk = Market::of(sym);
        // A daily series fetched before today's close still has today's unfinished bar: fetch
        // again once the close has printed (10 minutes after), before after-hours trading uses it.
        let settled = |t: i64| {
            let (a, b) = (mk.at(t), mk.at(now));
            let m = |d: &chrono::DateTime<chrono_tz::Tz>| d.hour() * 60 + d.minute();
            !(tf == Tf::Daily && a.date_naive() == b.date_naive() && m(&a) < mk.close_min() + 10 && m(&b) >= mk.close_min() + 10)
        };
        let fresh = self.cache.get(&key).map(|(t, _)| now - t < max_age && settled(*t)).unwrap_or(false);
        if !fresh {
            // Futures: hourly bars on the half hour (9:30, 10:30, …) built from 30-minute bars,
            // so they line up with the session like stock bars do.
            let hourly = |http: &reqwest::Client| {
                let http = http.clone();
                let sym = sym.to_string();
                async move {
                    if futures::is_future(&sym) {
                        bars::fetch_range(&http, &sym, "30m", "1mo").await.map(|b| futures::half_hour_bars(&b))
                    } else {
                        bars::fetch_range(&http, &sym, "60m", "1mo").await
                    }
                }
            };
            let b = match tf {
                Tf::Daily => {
                    let mut d = bars::fetch_range(http, sym, "1d", "2y").await?;
                    // Days the source has no daily close for: rebuild them from hourly bars.
                    if let Ok(h) = hourly(http).await {
                        let filled = algo::fill_daily_from_hourly(&mut d, &h, mk, now);
                        if !filled.is_empty() {
                            let days: Vec<String> = filled.iter().map(|x| x.format("%a %m-%d").to_string()).collect();
                            self.filled.insert(sym.to_string(), days.join(", "));
                        } else {
                            self.filled.remove(sym);
                        }
                    }
                    d
                }
                Tf::Hourly => hourly(http).await?,
            };
            self.cache.insert(key.clone(), (now, b));
        }
        let b = &self.cache[&key].1;
        Ok(Series::new(tf, Market::of(sym), b, now))
    }

    /// Close one position (at the broker too) and record the trade.
    async fn close(&self, venue: &Venue, st: &mut AlgoState, k: usize, reason: &str, ev: &mut Vec<Event>) {
        let p = st.positions[k].clone();
        let mut exit = p.last;
        if !matches!(venue, Venue::Sim) {
            // Cancel the position's stop / target orders, then close at market.
            if let Ok(ords) = venue.orders().await {
                for o in ords.iter().filter(|o| code(&o.symbol) == code(&p.symbol)) {
                    let _ = venue.cancel(&o.order_id).await;
                }
            }
            // Outside regular hours brokers take limit orders only: price it to fill (0.5% through).
            let mk = Market::of(&p.symbol);
            let ext = algo::phase(mk, chrono::Utc::now().timestamp()).extended();
            let px = if p.last > 0.0 { p.last } else { p.entry };
            let t = Ticket {
                symbol: p.order_symbol(),
                side: if p.long { Side::Sell } else { Side::Buy },
                quantity: p.qty,
                order_type: if ext { OrderType::Limit } else { OrderType::Market },
                limit_price: ext.then(|| round_px(&p.symbol, px * if p.long { 0.995 } else { 1.005 }, !p.long)),
                stop_loss: None,
                take_profit: None,
                tif: "DAY".into(),
                outside_rth: ext,
            };
            match venue.place(&t).await {
                Ok(_) => {}
                Err(e) => {
                    st.note(format!("Could not close {} at {}: {e:#}. Close it yourself in the Trade tab.", p.symbol, venue.name()));
                    ev.push(Event::Halt { msg: format!("Could not close {}: {e:#}", p.symbol) });
                    return;
                }
            }
        }
        if exit <= 0.0 {
            exit = p.entry;
        }
        let mult = futures::mult(&p.symbol);
        let gross = (exit - p.entry) * p.qty * mult * if p.long { 1.0 } else { -1.0 };
        let costs = match futures::spec(&p.symbol) {
            Some(f) => 2.0 * f.cost_per_side() * p.qty,
            None => Market::of(&p.symbol).cost() * (p.entry + exit) * p.qty,
        };
        let pnl = gross - costs;
        let trade = AlgoTrade {
            symbol: p.symbol.clone(),
            strategy: p.strategy.clone(),
            long: p.long,
            qty: p.qty,
            entry: p.entry,
            exit,
            opened: p.opened,
            closed: chrono::Utc::now().timestamp(),
            pnl,
            pnl_pct: if p.entry > 0.0 { pnl / (p.entry * p.qty * mult) * 100.0 } else { 0.0 },
            reason: reason.into(),
            venue: p.venue.clone(),
        };
        st.note(format!(
            "Closed {} {} {} {} @ {} ({reason}): {}{:.2}",
            if p.long { "long" } else { "short" },
            p.qty,
            unit(&p.symbol, p.qty),
            p.symbol,
            crate::quant::fmt_px(exit),
            if pnl >= 0.0 { "+" } else { "-" },
            pnl.abs()
        ));
        st.positions.remove(k);
        crate::store::record("algo_trade", Market::of(&trade.symbol).key(), &trade.symbol, &serde_json::to_value(&trade).unwrap_or_default());
        st.trades.push(trade.clone());
        let n = st.trades.len();
        if n > 2000 {
            st.trades.drain(0..n - 2000);
        }
        ev.push(Event::Exit { trade });
    }

    /// Close every position the algo holds.
    pub async fn flatten(&self, venue: &Venue, st: &mut AlgoState, reason: &str) -> Vec<Event> {
        let mut ev = vec![];
        while !st.positions.is_empty() {
            let before = st.positions.len();
            self.close(venue, st, 0, reason, &mut ev).await;
            if st.positions.len() == before {
                // Could not close at the broker: leave the rest for you to handle.
                break;
            }
        }
        ev
    }

    /// Flat by the close: close intraday positions that are due (see [`flat_by`]). Runs on every
    /// pass, also when prices or the position list could not be read, so a bad read in the
    /// last minutes does not carry an intraday trade past the close.
    async fn flat_by_close(&self, venue: &Venue, st: &mut AlgoState, now: i64, held: Option<&[String]>, ev: &mut Vec<Event>) {
        let sim = matches!(venue, Venue::Sim);
        let mut k = 0;
        while k < st.positions.len() {
            let p = st.positions[k].clone();
            match flat_by(&p, now, held, sim) {
                FlatBy::Close => {
                    let before = st.positions.len();
                    self.close(venue, st, k, "flat by the close", ev).await;
                    if st.positions.len() < before {
                        continue;
                    }
                }
                FlatBy::Unconfirmed => {
                    st.note(format!(
                        "{}: due to close by the close, but {} did not return its positions: sent nothing, trying again next pass.",
                        p.symbol,
                        venue.name()
                    ));
                }
                FlatBy::Keep | FlatBy::NotListed => {}
            }
            k += 1;
        }
    }

    /// Close the algo's position in one stock (you pressed Close on the Algo Trading tab).
    pub async fn close_symbol(&self, venue: &Venue, st: &mut AlgoState, sym: &str, reason: &str) -> Vec<Event> {
        let mut ev = vec![];
        if let Some(k) = st.positions.iter().position(|p| p.symbol == sym) {
            self.close(venue, st, k, reason, &mut ev).await;
        }
        ev
    }

    /// Fill in the live board without trading (used while the algo is stopped).
    pub async fn preview(&mut self, sc: &Scanner, cfg: &AlgoCfg, symbols: &[String], st: &mut AlgoState) {
        let now = chrono::Utc::now().timestamp();
        let syms: Vec<String> = symbols.iter().map(|s| qsym(s)).collect();
        let prices = match self.quotes(sc, &syms, now, st).await {
            Ok((p, _)) => p,
            Err(_) => HashMap::new(),
        };
        self.build_board(sc, cfg, &syms, st, now, &prices).await;
    }

    /// What every stock × strategy shows right now and what the algo will do about it.
    async fn build_board(&mut self, sc: &Scanner, cfg: &AlgoCfg, syms: &[String], st: &mut AlgoState, now: i64, prices: &HashMap<String, f64>) {
        let px = |v: f64| crate::quant::fmt_px(v);
        let day = today();
        let mut rows = vec![];
        let mut markets: Vec<Market> = vec![];
        for sym in syms {
            let mk = Market::of(sym);
            if !markets.contains(&mk) {
                markets.push(mk);
            }
            let ph = algo::phase(mk, now);
            let tradable = ph == Phase::Regular || (cfg.extended_hours && ph.extended());
            for key in &cfg.strategies {
                let Some(info) = algo::info(key) else { continue };
                // Per-stock pairing: skip strategies not paired with this stock (but keep managing
                // a position one of them already holds).
                if !cfg.allows(sym, key) && !st.positions.iter().any(|p| &p.symbol == sym && &p.strategy == key) {
                    continue;
                }
                let mut row = BoardRow {
                    symbol: sym.clone(),
                    strategy: info.name.to_string(),
                    price: prices.get(sym).copied().unwrap_or(0.0),
                    phase: ph.label().to_string(),
                    ..Default::default()
                };
                let (tv, an) = self.ratings.get(sym).copied().unwrap_or((None, None));
                if let Some(r) = tv {
                    row.rating = tech_label(r).to_string();
                    row.rating_tone = if r >= 0.1 { 1 } else if r <= -0.1 { -1 } else { 0 };
                }
                if let Some(m) = an {
                    row.analysts = format!("Analysts: {}", crate::scanner::analyst_label(m));
                }
                let s = match self.series(sc.http(), sym, info.tf, now).await {
                    Ok(s) if !s.is_empty() => s,
                    Ok(_) => {
                        row.state = "no data".into();
                        row.detail = "no price history".into();
                        rows.push(row);
                        continue;
                    }
                    Err(e) => {
                        row.state = "no data".into();
                        row.detail = format!("{e:#}");
                        rows.push(row);
                        continue;
                    }
                };
                let i = s.len() - 1;
                let bar_t = s.bars[i].t;
                row.detail = algo::explain(key, &s, i);
                if info.tf == Tf::Daily {
                    if let Some(d) = self.filled.get(sym) {
                        row.detail.push_str(&format!(" · {d} close rebuilt from hourly bars (missing at the data source)"));
                    }
                }
                let (legs, exit) = algo::plan(key, &s, i);
                row.exit = exit;
                row.side = match (legs.iter().any(|l| l.long), legs.iter().any(|l| !l.long)) {
                    (true, true) => "Long or short",
                    (true, false) => "Long",
                    (false, true) => "Short",
                    _ => "",
                }
                .into();
                let live = if row.price > 0.0 { row.price } else { s.bars[i].c };
                if let Some(l) = legs.iter().min_by(|a, b| (a.entry - live).abs().partial_cmp(&(b.entry - live).abs()).unwrap_or(std::cmp::Ordering::Equal)) {
                    row.entry = l.entry;
                    row.stop = l.stop;
                    row.target = l.target.unwrap_or(0.0);
                    row.approx = l.approx;
                }
                let bar_name = if info.tf == Tf::Hourly { "hourly bar" } else { "daily close" };
                let hourly_off = ph.extended() && info.tf == Tf::Hourly;
                let when = if tradable && !hourly_off {
                    String::new()
                } else {
                    match algo::next_session(mk, now, cfg.extended_hours && info.tf == Tf::Daily) {
                        Some((p, t)) => format!(" at the {} ({})", p.label(), mk.at(t).format("%a %H:%M %Z")),
                        None => String::new(),
                    }
                };
                if let Some(p) = st.positions.iter().find(|p| &p.symbol == sym) {
                    if &p.strategy == key {
                        row.state = if p.long { "IN LONG".into() } else { "IN SHORT".into() };
                        row.tone = if p.long { 1 } else { -1 };
                        row.call = if p.long { "HOLD LONG".into() } else { "HOLD SHORT".into() };
                        row.side = if p.long { "Long".into() } else { "Short".into() };
                        row.entry = p.entry;
                        row.stop = p.stop;
                        row.target = p.target.unwrap_or(0.0);
                        row.approx = false;
                        let pending = if p.seen { "" } else { "order working, not filled yet · " };
                        row.next = format!(
                            "{pending}{} {} @ {} · stop {}{}{} · P&L {:+.2}. Exits on the strategy's exit rule or the stop.",
                            p.qty,
                            if futures::is_future(&p.symbol) { unit(&p.symbol, p.qty) } else { "sh" },
                            px(p.entry),
                            px(p.stop),
                            if p.soft { " (watched by tvscan)" } else { "" },
                            p.target.map(|t| format!(" · target {}", px(t))).unwrap_or_default(),
                            p.pnl()
                        );
                    } else {
                        row.state = "busy".into();
                        row.call = "—".into();
                        row.next = format!("{} already holds this stock (one position per stock).", algo::info(&p.strategy).map(|x| x.name).unwrap_or(""));
                    }
                    rows.push(row);
                    continue;
                }
                let ak = format!("{sym}|{key}");
                let traded_today = st.traded_day.get(&ak) == Some(&day);
                let sig = algo::decide(key, &s, i, PosCtx { pos: 0, bars_in: 0, traded_today });
                let acted = st.acted.get(&ak) == Some(&bar_t);
                let bar_when = mk.at(bar_t).format(if info.tf == Tf::Hourly { "%a %H:%M" } else { "%a %m-%d" });
                match sig {
                    Sig::Long { stop, target } | Sig::Short { stop, target } => {
                        let long = matches!(sig, Sig::Long { .. });
                        row.state = if long { "LONG SIGNAL".into() } else { "SHORT SIGNAL".into() };
                        row.tone = if long { 1 } else { -1 };
                        row.side = if long { "Long".into() } else { "Short".into() };
                        row.entry = live;
                        row.stop = stop;
                        row.target = target.unwrap_or(0.0);
                        row.approx = false;
                        // Strong when TradingView's technical rating points the same way.
                        let agrees = tv.map(|r| if long { r >= 0.1 } else { r <= -0.1 }).unwrap_or(false);
                        row.call = match (long, agrees) {
                            (true, true) => "STRONG BUY",
                            (true, false) => "BUY",
                            (false, true) => "STRONG SELL",
                            (false, false) => "SELL",
                        }
                        .into();
                        row.next = if acted {
                            format!("Signal on the {bar_when} {bar_name} was already handled: see the activity log.")
                        } else if hourly_off {
                            format!("Hourly strategy: trades in the regular session only{when}.")
                        } else if !tradable {
                            format!("Will {} with a stop near {}{when}, if the signal still holds.", if long { "buy" } else { "short" }, px(stop))
                        } else if !entry_window(mk, now, info.tf, ph) {
                            "Waiting for the entry window (5 minutes after the open, or 16:15 ET after hours).".into()
                        } else if !cfg.armed {
                            format!("Would {} now with a stop near {}: press Start to let it trade.", if long { "buy" } else { "short" }, px(stop))
                        } else {
                            format!("Entering on the next pass: {} with a stop near {}.", if long { "buy" } else { "short" }, px(stop))
                        };
                    }
                    _ => {
                        row.state = if traded_today { "done today".into() } else { "no setup".into() };
                        row.call = if traded_today { "DONE".into() } else { "WAIT".into() };
                        row.next = if hourly_off {
                            format!("Hourly strategy: regular session only{when}.")
                        } else {
                            format!("Last {bar_name}: {bar_when}. Checks the next {bar_name}{}.", if tradable { "" } else { when.as_str() })
                        };
                    }
                }
                if row.entry > 0.0 && row.stop > 0.0 {
                    if let (_, Some(msg)) = size(cfg, sym, row.entry, row.stop) {
                        if row.state.ends_with("SIGNAL") {
                            row.next = format!("Not traded: {}", msg.trim_start_matches("Too small to trade: "));
                        }
                        row.too_small = msg;
                    }
                }
                rows.push(row);
            }
        }
        // Signals first, then open positions, then the rest.
        rows.sort_by_key(|r| (if r.state.ends_with("SIGNAL") { 0 } else if r.state.starts_with("IN ") { 1 } else { 2 }, r.symbol.clone()));
        st.board = rows;
        st.board_time = chrono::Local::now().format("%H:%M:%S").to_string();
        st.phase = markets.iter().map(|m| format!("{} {}", if *m == Market::Us { "US" } else { "ASX" }, algo::phase(*m, now).label())).collect::<Vec<_>>().join(" · ");
        let open_any = markets.iter().any(|m| {
            let ph = algo::phase(*m, now);
            ph == Phase::Regular || (cfg.extended_hours && ph.extended())
        });
        st.next = if open_any {
            String::new()
        } else {
            markets
                .iter()
                .filter_map(|m| algo::next_session(*m, now, cfg.extended_hours).map(|(p, t)| (m, p, t)))
                .min_by_key(|x| x.2)
                .map(|(m, p, t)| {
                    let mins = (t - now) / 60;
                    format!(
                        "Next: {} {} opens {} (in {}h {:02}m).",
                        if *m == Market::Us { "US" } else { "ASX" },
                        p.label(),
                        m.at(t).format("%a %H:%M %Z"),
                        mins / 60,
                        mins % 60
                    )
                })
                .unwrap_or_default()
        };
    }

    /// One pass: update prices, manage stops, targets and limits, then act on new signals.
    pub async fn tick(&mut self, sc: &Scanner, cfg: &AlgoCfg, symbols: &[String], venue: &Venue, st: &mut AlgoState) -> Vec<Event> {
        self.tick_at(sc, cfg, symbols, venue, st, chrono::Utc::now().timestamp()).await
    }

    /// [`Engine::tick`] as if the time were `now` (unix seconds): bars after it are ignored.
    pub async fn tick_at(&mut self, sc: &Scanner, cfg: &AlgoCfg, symbols: &[String], venue: &Venue, st: &mut AlgoState, now: i64) -> Vec<Event> {
        let mut ev = vec![];
        let day = today();
        st.last_tick = chrono::Local::now().format("%H:%M:%S").to_string();
        // Mode checks.
        let mode_ok = match cfg.mode.as_str() {
            "sim" => matches!(venue, Venue::Sim),
            "paper" => !matches!(venue, Venue::Sim) && venue.paper(),
            "live" => cfg.allow_live && !matches!(venue, Venue::Sim),
            _ => false,
        };
        if !mode_ok {
            let msg = match cfg.mode.as_str() {
                "paper" if !matches!(venue, Venue::Sim) => format!("Paper mode, but {} is a live account: not trading.", venue.name()),
                "live" if !cfg.allow_live => "Live trading has not been switched on.".to_string(),
                "paper" | "live" => "No broker connected for this mode: connect Alpaca or IB Gateway on the Trade tab.".to_string(),
                _ => format!("Unknown mode {}", cfg.mode),
            };
            if st.status != msg {
                st.note(msg.clone());
                ev.push(Event::Halt { msg: msg.clone() });
            }
            st.status = msg;
            return ev;
        }
        // Live prices.
        let mut syms: Vec<String> = symbols.iter().map(|s| qsym(s)).collect();
        for p in &st.positions {
            if !syms.contains(&p.symbol) {
                syms.push(p.symbol.clone());
            }
        }
        let (prices, ext_quote) = match self.quotes(sc, &syms, now, st).await {
            Ok(x) => x,
            Err(e) => {
                // No prices, but intraday positions still have to be out by the close: confirm
                // them at the broker and close them at market (the last known price prices a
                // limit order outside regular hours).
                let held: Option<Vec<String>> = if matches!(venue, Venue::Sim) {
                    None
                } else {
                    venue.positions().await.ok().map(|bp| bp.iter().filter(|p| p.quantity != 0.0).map(|p| code(&p.symbol)).collect())
                };
                self.flat_by_close(venue, st, now, held.as_deref(), &mut ev).await;
                st.status = format!("Waiting for prices: {e:#}");
                return ev;
            }
        };
        for p in st.positions.iter_mut() {
            if let Some(px) = prices.get(&p.symbol) {
                p.last = *px;
            }
        }
        // Broker: positions closed by their stop or target orders.
        let mut held_at_broker: Vec<String> = vec![];
        if !matches!(venue, Venue::Sim) {
            match venue.positions().await {
                Ok(bp) => {
                    held_at_broker = bp.iter().filter(|p| p.quantity != 0.0).map(|p| code(&p.symbol)).collect();
                    let open_orders = venue.orders().await.unwrap_or_default();
                    let mut k = 0;
                    while k < st.positions.len() {
                        let p = st.positions[k].clone();
                        if held_at_broker.contains(&code(&p.symbol)) {
                            st.positions[k].seen = true;
                            st.positions[k].missing = 0;
                        } else if !p.seen && now - p.opened > 120 {
                            // Never filled: wait up to 30 minutes while the order is working, then cancel it.
                            let mine: Vec<&ibkr::LiveOrder> = open_orders.iter().filter(|o| code(&o.symbol) == code(&p.symbol)).collect();
                            if !mine.is_empty() && now - p.opened < 1800 {
                                k += 1;
                                continue;
                            }
                            for o in &mine {
                                let _ = venue.cancel(&o.order_id).await;
                            }
                            st.note(format!(
                                "{}: the {} entry order did not fill{}; cancelled, no position taken.",
                                p.symbol,
                                if p.long { "buy" } else { "short" },
                                if mine.is_empty() { "" } else { " within 30 minutes" }
                            ));
                            st.positions.remove(k);
                            continue;
                        }
                        if p.seen && now - p.opened > 120 && !held_at_broker.contains(&code(&p.symbol)) {
                            // Not listed: book it as closed only after it has been missing for
                            // GONE_AFTER passes in a row, so one incomplete read closes nothing.
                            st.positions[k].missing += 1;
                            if st.positions[k].missing < GONE_AFTER {
                                k += 1;
                                continue;
                            }
                            // Gone. Book it at the broker's actual closing fill when it reports one.
                            // Otherwise: with stop and target orders at the broker, one of them
                            // filled, so book it at whichever is closer; with no orders there (a
                            // stop watched by tvscan), it was closed outside tvscan, so book it at
                            // the last price.
                            let fill = match venue.fills(&p.symbol, p.opened).await {
                                Ok(f) => exit_fill(&f, p.long, p.qty),
                                Err(_) => None,
                            };
                            let (px, why) = match (p.soft, fill) {
                                (true, Some(f)) => (f, "closed outside tvscan; booked at the IBKR fill price"),
                                (true, None) => (p.last, "no longer held at the broker (closed outside tvscan)"),
                                (false, f) => {
                                    let near = f.unwrap_or(p.last);
                                    let target_hit = matches!(p.target, Some(tg) if (near - tg).abs() < (near - p.stop).abs());
                                    match (target_hit, f) {
                                        (true, Some(f)) => (f, "target filled at the broker"),
                                        (true, None) => (p.target.unwrap_or(p.last), "target filled at the broker"),
                                        (false, Some(f)) => (f, "stop filled at the broker"),
                                        (false, None) => (p.stop, "stop filled at the broker"),
                                    }
                                }
                            };
                            st.positions[k].last = px;
                            // Nothing to send: record only.
                            let mut tmp = vec![];
                            self.close(&Venue::Sim, st, k, why, &mut tmp).await;
                            ev.extend(tmp);
                            continue;
                        }
                        k += 1;
                    }
                }
                Err(e) => {
                    self.flat_by_close(venue, st, now, None, &mut ev).await;
                    st.status = format!("Could not read positions from {}: {e:#}", venue.name());
                    return ev;
                }
            }
            // Outside regular hours the broker's stop orders do not trigger, and positions opened
            // then have none: tvscan watches those stops and targets itself.
            let mut k = 0;
            while k < st.positions.len() {
                let p = &st.positions[k];
                let ext = algo::phase(Market::of(&p.symbol), now).extended();
                if (p.soft || ext) && p.seen && p.last > 0.0 {
                    let stop_hit = if p.long { p.last <= p.stop } else { p.last >= p.stop };
                    let tgt_hit = p.target.map(|t| if p.long { p.last >= t } else { p.last <= t }).unwrap_or(false);
                    if stop_hit || tgt_hit {
                        let why = if stop_hit { "stop hit (watched by tvscan)" } else { "target hit (watched by tvscan)" };
                        self.close(venue, st, k, why, &mut ev).await;
                        continue;
                    }
                }
                k += 1;
            }
        } else {
            // Simulated stops and targets at the live price.
            let mut k = 0;
            while k < st.positions.len() {
                let p = &st.positions[k];
                let stop_hit = if p.long { p.last <= p.stop } else { p.last >= p.stop };
                let tgt_hit = p.target.map(|t| if p.long { p.last >= t } else { p.last <= t }).unwrap_or(false);
                if p.last > 0.0 && (stop_hit || tgt_hit) {
                    self.close(venue, st, k, if stop_hit { "stop hit" } else { "target hit" }, &mut ev).await;
                    continue;
                }
                k += 1;
            }
        }
        // Daily loss limit, per currency: US trades against the USD capital, ASX against the AUD.
        let breach = [Market::Us, Market::Asx].into_iter().find_map(|mk| {
            let pnl = st.today_in(&day, mk);
            let limit = cfg.capital_for(mk) * cfg.daily_loss_pct / 100.0;
            (pnl < -limit).then_some((mk, pnl, limit))
        });
        if let (true, Some((mk, pnl_today, limit))) = (st.halted_day != day, breach) {
            st.halted_day = day.clone();
            let c = mk.currency();
            let msg = format!(
                "Daily loss limit hit on {} trades ({c}{:.2} lost, limit {c}{:.2}): closing everything and stopping for today.",
                if mk == Market::Asx { "ASX" } else { "US" },
                -pnl_today,
                limit
            );
            st.note(msg.clone());
            ev.push(Event::Halt { msg });
            ev.extend(self.flatten(venue, st, "daily loss limit").await);
        }
        // Intraday positions: out 10 minutes before the close (only those the broker still lists).
        self.flat_by_close(venue, st, now, Some(&held_at_broker), &mut ev).await;
        if st.halted_day == day {
            st.status = "Stopped for today: daily loss limit reached.".into();
            return ev;
        }
        // Signals.
        let mut checked = 0;
        // What each new bar showed, per bar ("Fri 12-04 close"): stocks, pairs checked, signals.
        let mut checks: BTreeMap<String, (std::collections::BTreeSet<String>, usize, Vec<String>)> = BTreeMap::new();
        for sym in &syms {
            let mk = Market::of(sym);
            let ph = algo::phase(mk, now);
            if !(ph == Phase::Regular || (cfg.extended_hours && ph.extended())) {
                continue;
            }
            for key in &cfg.strategies {
                let Some(info) = algo::info(key) else { continue };
                // Per-stock pairing: skip strategies not paired with this stock (but keep managing
                // a position one of them already holds).
                if !cfg.allows(sym, key) && !st.positions.iter().any(|p| &p.symbol == sym && &p.strategy == key) {
                    continue;
                }
                // Hourly strategies need regular-session bars; after hours, wait until the
                // final daily bar has printed (16:15) before using it.
                if ph.extended() && info.tf == Tf::Hourly {
                    continue;
                }
                if ph == Phase::Post && minute_of(mk, now) < mk.close_min() + 15 {
                    continue;
                }
                let ek = format!("{sym}|{key}");
                let s = match self.series(sc.http(), sym, info.tf, now).await {
                    Ok(s) if !s.is_empty() => {
                        if self.series_errs.remove(&ek).is_some() {
                            st.note(format!("{sym}: prices for {} are back.", info.name));
                        }
                        s
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if self.series_errs.get(&ek) != Some(&msg) {
                            st.note(format!("{sym}: no prices for {}: {msg} (logged once; it keeps retrying)", info.name));
                            self.series_errs.insert(ek, msg);
                        }
                        continue;
                    }
                };
                checked += 1;
                let i = s.len() - 1;
                let bar_t = s.bars[i].t;
                let ak = format!("{sym}|{key}");
                if st.acted.get(&ak) == Some(&bar_t) {
                    continue;
                }
                // Only act on a fresh bar: the previous session (daily) or the last 90 minutes (hourly).
                let fresh = match info.tf {
                    Tf::Daily => now - bar_t < 4 * 86_400,
                    Tf::Hourly => now - bar_t < 150 * 60 && s.day[i] == mk.at(now).date_naive(),
                };
                if !fresh {
                    st.acted.insert(ak.clone(), bar_t);
                    continue;
                }
                // A signal is marked done (acted) only once it was traded or turned down for a
                // lasting reason. One that arrives before its entry window opens (e.g. 9:30–9:35),
                // or that has no price to trade at yet, waits and is tried again on later passes.
                let wait_key = format!("{ak}|{bar_t}");
                let window = entry_window(mk, now, info.tf, ph);
                let bar_local = mk.at(bar_t);
                let label = match info.tf {
                    Tf::Daily => format!("{}{} close", if mk == Market::Us { "" } else { "ASX " }, bar_local.format("%a %m-%d")),
                    Tf::Hourly => format!("{} {} hourly bar", bar_local.format("%a %H:%M"), mk.tz_label()),
                };
                let first_look = !self.waiting.contains(&wait_key);
                if first_look {
                    let entry = checks.entry(label.clone()).or_default();
                    entry.0.insert(sym.clone());
                    entry.1 += 1;
                }
                let held = st.positions.iter().position(|p| &p.symbol == sym);
                if let Some(k) = held {
                    if &st.positions[k].strategy != key {
                        continue;
                    }
                    let p = &st.positions[k];
                    let bars_in = s.bars.iter().filter(|b| b.t > p.opened).count();
                    let pc = PosCtx { pos: if p.long { 1 } else { -1 }, bars_in, traded_today: true };
                    if !window {
                        continue;
                    }
                    st.acted.insert(ak.clone(), bar_t);
                    if algo::decide(key, &s, i, pc) == Sig::Exit {
                        if let Some(c) = checks.get_mut(&label) {
                            c.2.push(format!("{sym} {} EXIT", info.name));
                        }
                        let why = format!("{} exit signal", info.name);
                        self.close(venue, st, k, &why, &mut ev).await;
                    }
                    continue;
                }
                let traded_today = st.traded_day.get(&ak) == Some(&day);
                let sig = algo::decide(key, &s, i, PosCtx { pos: 0, bars_in: 0, traded_today });
                let (long, stop, target) = match sig {
                    Sig::Long { stop, target } => (true, stop, target),
                    Sig::Short { stop, target } => (false, stop, target),
                    _ => {
                        st.acted.insert(ak.clone(), bar_t);
                        continue;
                    }
                };
                if first_look {
                    if let Some(c) = checks.get_mut(&label) {
                        c.2.push(format!("{sym} {} {}", info.name, if long { "LONG" } else { "SHORT" }));
                    }
                }
                if !window {
                    if self.waiting.insert(wait_key) {
                        st.note(format!("{sym}: {} {} signal: waiting for the entry window (5 minutes after the open, or 16:15 ET after hours).", info.name, if long { "LONG" } else { "SHORT" }));
                    }
                    continue;
                }
                // Passing problems (no price yet, every position slot in use): keep the signal and
                // try again on the next pass, saying so once.
                let price = prices.get(sym).copied().filter(|p| *p > 0.0);
                let retry = if ph.extended() && !ext_quote.contains(sym) {
                    Some(format!("no {} price yet; tries again when there is one (at the latest at the regular session)", ph.label()))
                } else if price.is_none() {
                    Some("no live price yet; tries again on the next pass".to_string())
                } else if st.positions.len() >= cfg.max_positions.max(1) {
                    Some(format!("already {} positions (the most allowed); enters if one closes while the signal still holds", st.positions.len()))
                } else {
                    None
                };
                if let Some(why) = retry {
                    if self.retry_noted.insert(format!("{wait_key}|{why}")) {
                        st.note(format!("{sym}: {} {} signal waiting: {why}.", info.name, if long { "LONG" } else { "SHORT" }));
                    }
                    continue;
                }
                let price = price.unwrap_or_default();
                // From here on the signal is decided: traded, or turned down for good.
                st.acted.insert(ak.clone(), bar_t);
                if held_at_broker.contains(&code(sym)) {
                    st.note(format!("{sym}: skipped: you already hold it at the broker, and the algo never touches your own positions."));
                    continue;
                }
                if (long && stop >= price) || (!long && stop <= price) {
                    st.note(format!("{sym}: {} signal skipped: price {} is already past the stop.", info.name, crate::quant::fmt_px(price)));
                    continue;
                }
                if let Some(t) = target {
                    if (long && t <= price) || (!long && t >= price) {
                        st.note(format!("{sym}: {} signal skipped: price {} is already past the target.", info.name, crate::quant::fmt_px(price)));
                        continue;
                    }
                }
                // Size: an equal slice of capital, cut so the loss at the stop fits risk_pct.
                if futures::is_future(sym) && !venue.futures() {
                    st.note(format!("{sym}: {} signal skipped: {} can't trade futures in tvscan (use IBKR).", info.name, venue.name()));
                    continue;
                }
                let (qty, too_small) = size(cfg, sym, price, stop);
                if qty < 1.0 {
                    st.note(format!("{sym}: {} signal skipped. {}", info.name, too_small.unwrap_or_else(|| "No valid size.".into())));
                    continue;
                }
                let stop = round_px(sym, stop, !long);
                let target = target.map(|t| round_px(sym, t, long));
                // Futures: pin the contract month now, so the position is closed in the same one.
                let contract = if futures::is_future(sym) {
                    match venue.front_month(sym).await {
                        Ok(m) => m,
                        Err(e) => {
                            st.note(format!("{sym}: {} signal skipped: could not find the front-month contract: {e:#}", info.name));
                            continue;
                        }
                    }
                } else {
                    String::new()
                };
                let mut pos = AlgoPos {
                    symbol: sym.clone(),
                    strategy: key.clone(),
                    long,
                    qty,
                    entry: price,
                    stop,
                    target,
                    opened: now,
                    intraday: info.tf == Tf::Hourly,
                    last: price,
                    order_id: String::new(),
                    venue: venue.name(),
                    soft: false,
                    seen: false,
                    contract,
                    missing: 0,
                };
                let ext = ph.extended();
                // No attached stop (after hours, or a broker that can't attach one): tvscan watches it.
                let bare_entry = ext || !venue.brackets();
                pos.soft = bare_entry;
                if matches!(venue, Venue::Sim) {
                    pos.seen = true;
                } else {
                    // Regular hours: a bracket (entry + stop + target) at the broker. Pre-market and
                    // after hours: brokers take a plain limit order only, and tvscan watches the stop.
                    let limit = round_px(sym, price * if long { 1.0 + if ext { 0.003 } else { 0.002 } } else { 1.0 - if ext { 0.003 } else { 0.002 } }, long);
                    let t = Ticket {
                        symbol: pos.order_symbol(),
                        side: if long { Side::Buy } else { Side::Sell },
                        quantity: qty,
                        order_type: OrderType::Limit,
                        limit_price: Some(limit),
                        stop_loss: (!bare_entry).then_some(stop),
                        take_profit: if bare_entry { None } else { target },
                        tif: if pos.intraday || ext { "DAY".into() } else { "GTC".into() },
                        outside_rth: ext,
                    };
                    match venue.place(&t).await {
                        Ok(Outcome::Placed { order_id, status }) => {
                            pos.order_id = order_id;
                            st.note(format!("Sent to {}: {} ({status})", venue.name(), t.describe()));
                        }
                        Ok(Outcome::NeedsConfirm { messages, .. }) => {
                            st.note(format!("{sym}: the broker asked for a confirmation, so the order was not sent: {}", messages.join(" ")));
                            continue;
                        }
                        Err(e) => {
                            st.note(format!("{sym}: order rejected by {}: {e:#}", venue.name()));
                            continue;
                        }
                    }
                }
                let why = format!(
                    "{} on {} bars{}: {} at {}, stop {}{}",
                    info.name,
                    if info.tf == Tf::Hourly { "hourly" } else { "daily" },
                    if ext { format!(" ({}, stop watched by tvscan)", ph.label()) } else { String::new() },
                    if long { "long" } else { "short" },
                    crate::quant::fmt_px(price),
                    crate::quant::fmt_px(stop),
                    target.map(|t| format!(", target {}", crate::quant::fmt_px(t))).unwrap_or_default()
                );
                let what = if pos.contract.is_empty() { sym.clone() } else { format!("{sym} ({})", pos.contract) };
                st.note(format!("Opened {} {} {} {what}: {why}", if long { "long" } else { "short" }, qty, unit(sym, qty)));
                if info.tf == Tf::Hourly {
                    st.traded_day.insert(ak, day.clone());
                }
                st.positions.push(pos.clone());
                ev.push(Event::Entry { pos, why });
            }
        }
        // One line per new bar: what was checked and what it found (also when nothing fired).
        let mut last_summary = None;
        for (label, (stocks, pairs, sigs)) in &checks {
            let found = if sigs.is_empty() { "no signals".to_string() } else { format!("{} signal(s): {}", sigs.len(), sigs.join(", ")) };
            let line = format!("Checked the {label}: {} stock(s), {pairs} stock/strategy pair(s), {found}.", stocks.len());
            st.note(line.clone());
            last_summary = Some(line);
        }
        if let Some(l) = last_summary {
            st.last_check = l;
        }
        self.build_board(sc, cfg, &syms, st, now, &prices).await;
        st.status = if checked == 0 {
            format!("Not trading right now ({}). {}", st.phase, st.next)
        } else {
            format!("Watching {} stock(s) with {} strateg{}.", syms.len(), cfg.strategies.len(), if cfg.strategies.len() == 1 { "y" } else { "ies" })
        };
        ev
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    fn ny(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        chrono_tz::America::New_York.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp()
    }

    #[test]
    fn phases_and_next_session() {
        use crate::algo::{next_session, phase, Phase};
        let us = Market::Us;
        // Tue 2026-12-08
        assert_eq!(phase(us, ny(2026, 12, 8, 3, 59)), Phase::Closed);
        assert_eq!(phase(us, ny(2026, 12, 8, 5, 0)), Phase::Pre);
        assert_eq!(phase(us, ny(2026, 12, 8, 9, 30)), Phase::Regular);
        assert_eq!(phase(us, ny(2026, 12, 8, 16, 0)), Phase::Post);
        assert_eq!(phase(us, ny(2026, 12, 8, 20, 0)), Phase::Closed);
        assert_eq!(phase(us, ny(2026, 12, 12, 10, 0)), Phase::Closed); // Saturday
        assert_eq!(phase(Market::Asx, ny(2026, 12, 8, 17, 0)), Phase::Closed);
        // Monday 17:00 ET: regular opens Tue 9:30; with extended hours, after hours is open now
        // and the next new one is the pre-market at 4:00.
        let t = ny(2026, 12, 7, 17, 0);
        assert_eq!(next_session(us, t, false), Some((Phase::Regular, ny(2026, 12, 8, 9, 30))));
        assert_eq!(next_session(us, ny(2026, 12, 7, 21, 0), true), Some((Phase::Pre, ny(2026, 12, 8, 4, 0))));
        // Friday night: Monday.
        assert_eq!(next_session(us, ny(2026, 12, 11, 21, 0), false), Some((Phase::Regular, ny(2026, 12, 14, 9, 30))));
    }

    #[test]
    fn entry_windows() {
        let us = Market::Us;
        let w = |h, m, tf| entry_window(us, ny(2026, 12, 8, h, m), tf, algo::phase(us, ny(2026, 12, 8, h, m)));
        assert!(!w(9, 32, Tf::Daily));
        assert!(w(9, 36, Tf::Daily));
        assert!(!w(15, 30, Tf::Hourly));
        assert!(w(15, 30, Tf::Daily));
        assert!(!w(16, 10, Tf::Daily));
        assert!(w(16, 20, Tf::Daily));
        assert!(!w(16, 20, Tf::Hourly));
        assert!(w(6, 0, Tf::Daily));
        assert!(!w(6, 0, Tf::Hourly));
        assert!(!w(19, 50, Tf::Daily));
    }

    use super::*;

    #[test]
    fn ticks_and_codes() {
        assert_eq!(round_tick(Market::Asx, 1.2345, true), 1.235);
        assert_eq!(round_tick(Market::Us, 101.234, false), 101.23);
        assert_eq!(code("BHP.AX"), "BHP");
        assert_eq!(code("NYSE:BRK-B"), "BRK.B");
        assert_eq!(code("MNQ=F"), "MNQ");
        assert_eq!(round_px("MNQ=F", 25800.3, true), 25800.5);
        assert_eq!(round_px("AAPL", 101.234, false), 101.23);
    }

    #[test]
    fn futures_size_and_pnl() {
        // MNQ at 25,800 is worth $51,600 a contract: too big for a $20,000 / 6-slot algo.
        let cfg = AlgoCfg { capital: 20_000.0, max_positions: 6, risk_pct: 1.0, ..Default::default() };
        let (q, why) = size(&cfg, "MNQ=F", 25_800.0, 25_700.0);
        assert_eq!(q, 0.0);
        let why = why.unwrap();
        assert!(why.contains("1 contract is worth $51,600") || why.contains("1 contract is worth $51600"), "{why}");
        // $300,000 in one slot, 1% risk ($3,000): slice → 5 contracts, 100-point stop risks $200 each → 15.
        let big = AlgoCfg { capital: 300_000.0, max_positions: 1, risk_pct: 1.0, ..Default::default() };
        assert_eq!(size(&big, "MNQ=F", 25_800.0, 25_700.0).0, 5.0);
        // A 2,000-point stop risks $4,000 a contract: over the $3,000 limit.
        let (q, why) = size(&big, "MNQ=F", 25_800.0, 23_800.0);
        assert_eq!(q, 0.0);
        assert!(why.unwrap().contains("per contract"));
        // P&L uses $2 a point.
        let p = AlgoPos { symbol: "MNQ=F".into(), long: true, qty: 3.0, entry: 25_800.0, last: 25_850.0, ..Default::default() };
        assert_eq!(p.pnl(), 300.0);
        assert_eq!(p.order_symbol(), "MNQ=F");
        let p = AlgoPos { contract: "202603".into(), ..p };
        assert_eq!(p.order_symbol(), "MNQ=F@202603");
        assert_eq!(unit("MNQ=F", 1.0), "contract");
        assert_eq!(unit("AAPL", 2.0), "shares");
    }

    #[test]
    fn sizing_explains_too_small() {
        let cfg = AlgoCfg { capital: 900.0, max_positions: 4, risk_pct: 1.0, ..Default::default() };
        // CASY-like: $735 share, stop $87 away.
        let (q, why) = size(&cfg, "AAPL", 735.0, 822.0);
        assert_eq!(q, 0.0);
        let why = why.unwrap();
        assert!(why.contains("1 share costs") && why.contains("stop is") && why.contains("Needs about"), "{why}");
        // Cheap stock, tight stop: fits.
        let (q, why) = size(&cfg, "AAPL", 20.0, 19.5);
        assert_eq!(q, 11.0);
        assert!(why.is_none());
        // Only the risk limit blocks it.
        let (q, why) = size(&cfg, "AAPL", 100.0, 120.0);
        assert_eq!(q, 0.0);
        let why = why.unwrap();
        assert!(!why.contains("1 share costs") && why.contains("stop is"), "{why}");
    }

    #[test]
    fn capital_per_currency() {
        // Old settings: one number for both markets.
        let old = AlgoCfg { capital: 900.0, capital_aud: 0.0, max_positions: 4, risk_pct: 1.0, ..Default::default() };
        assert_eq!(old.capital_for(Market::Asx), 900.0);
        // Split: A$2,000 for ASX, US$600 for US.
        let cfg = AlgoCfg { capital: 600.0, capital_aud: 2000.0, max_positions: 4, risk_pct: 1.0, ..Default::default() };
        assert_eq!(cfg.capital_for(Market::Us), 600.0);
        assert_eq!(cfg.capital_for(Market::Asx), 2000.0);
        // A$40 share, A$2 stop: slice A$500 → 12, risk A$20 → 10 shares.
        assert_eq!(size(&cfg, "BHP.AX", 40.0, 38.0).0, 10.0);
        // Same numbers on a US stock: slice US$150 → 3, risk US$6 → 3 shares.
        assert_eq!(size(&cfg, "AAPL", 40.0, 38.0).0, 3.0);
        let why = size(&cfg, "BHP.AX", 600.0, 500.0).1.unwrap();
        assert!(why.contains("A$") && why.contains("ASX capital (AUD)"), "{why}");
    }

    #[test]
    fn day_pnl() {
        let mut st = AlgoState::default();
        let now = chrono::Utc::now().timestamp();
        st.trades.push(AlgoTrade { pnl: -50.0, closed: now, ..Default::default() });
        st.positions.push(AlgoPos { long: true, qty: 10.0, entry: 100.0, last: 98.0, ..Default::default() });
        assert_eq!(st.realised_on(&today()) + st.unrealised(), -70.0);
    }
}

#[cfg(test)]
mod live_futures {
    /// Network check against Yahoo: `cargo test --lib live_futures -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn futures_prices_load() {
        let http = reqwest::Client::builder().user_agent("Mozilla/5.0").build().unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut e = super::Engine::default();
        for sym in ["MNQ", "NQ"] {
            let key = crate::market::qsym(sym);
            let px = crate::bars::last_price(&http, &key).await.unwrap();
            let d = e.series(&http, &key, super::Tf::Daily, now).await.unwrap();
            let h = e.series(&http, &key, super::Tf::Hourly, now).await.unwrap();
            let lb = h.bars.last().unwrap();
            println!(
                "{key}: last {px}, {} daily bars (last {}), {} hourly bars (last {})",
                d.len(),
                crate::market::Market::Us.at(d.bars.last().unwrap().t).format("%a %m-%d"),
                h.len(),
                crate::market::Market::Us.at(lb.t).format("%a %m-%d %H:%M")
            );
            assert!(px > 1000.0 && d.len() > 200 && h.len() > 50);
            assert!(h.bars.iter().all(|b| crate::market::Market::Us.at(b.t).format("%M").to_string() == "30"));
        }
    }
}

#[cfg(test)]
mod replay_signals {
    /// Replays the configured strategies over the last weeks of real bars and prints every entry
    /// they would have taken: `cargo test --lib replay_signals -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn replay() {
        use super::{algo, Tf};
        let http = reqwest::Client::builder().user_agent("Mozilla/5.0").build().unwrap();
        let now = chrono::Utc::now().timestamp();
        let cfg = crate::config::Config::load(None).map(|(c, _)| c).unwrap_or_default();
        let mut e = super::Engine::default();
        let us = crate::market::Market::Us;
        let mut total = 0;
        for sym in cfg.algo.symbols.iter().map(|s| crate::market::qsym(s)) {
            for key in &cfg.algo.strategies {
                let Some(info) = algo::info(key) else { continue };
                let Ok(s) = e.series(&http, &sym, info.tf, now).await else { println!("{sym} {key}: no data"); continue };
                let n = s.len();
                // Daily: last 30 sessions. Hourly: last 20 sessions (~130 bars).
                let from = n.saturating_sub(if info.tf == Tf::Daily { 30 } else { 130 });
                let (mut pos, mut stop, mut opened, mut day_done) = (0i8, 0.0, 0usize, String::new());
                let mut hits = vec![];
                for i in from..n {
                    let b = s.bars[i];
                    let day = us.at(b.t).format("%m-%d").to_string();
                    if pos != 0 {
                        let stopped = if pos > 0 { b.l <= stop } else { b.h >= stop };
                        let ctx = algo::PosCtx { pos, bars_in: i - opened, traded_today: true };
                        if stopped || algo::decide(key, &s, i, ctx) == algo::Sig::Exit {
                            hits.push(format!("{} exit{}", us.at(b.t).format("%m-%d %H:%M"), if stopped { "(stop)" } else { "" }));
                            pos = 0;
                        }
                        continue;
                    }
                    let ctx = algo::PosCtx { pos: 0, bars_in: 0, traded_today: day_done == day };
                    match algo::decide(key, &s, i, ctx) {
                        algo::Sig::Long { stop: st, .. } => {
                            pos = 1;
                            stop = st;
                            opened = i;
                            day_done = day.clone();
                            hits.push(format!("{} LONG", us.at(b.t).format("%m-%d %H:%M")));
                            total += 1;
                        }
                        algo::Sig::Short { stop: st, .. } => {
                            pos = -1;
                            stop = st;
                            opened = i;
                            day_done = day.clone();
                            hits.push(format!("{} SHORT", us.at(b.t).format("%m-%d %H:%M")));
                            total += 1;
                        }
                        _ => {}
                    }
                }
                println!("{sym:6} {key:10} {:>6}: {}", if info.tf == Tf::Daily { "daily" } else { "hourly" }, if hits.is_empty() { "—".into() } else { hits.join(", ") });
            }
        }
        println!("entries in the window: {total}");
    }
}

#[cfg(test)]
mod log_once {
    /// A symbol with no price history is logged once, not on every pass (network:
    /// `cargo test --lib log_once -- --ignored`).
    #[tokio::test]
    #[ignore]
    async fn missing_prices_logged_once() {
        let sc = crate::scanner::Scanner::new().unwrap();
        let cfg = crate::config::AlgoCfg { mode: "sim".into(), strategies: vec!["rsi2".into(), "macd".into()], ..Default::default() };
        let mut e = super::Engine::default();
        let mut st = super::AlgoState::default();
        // Tue 2026-12-08 11:00 ET: regular session.
        let now = chrono::TimeZone::with_ymd_and_hms(&chrono_tz::America::New_York, 2026, 12, 8, 11, 0, 0).unwrap().timestamp();
        let syms = vec!["ZZQXNOTREAL".to_string()];
        for _ in 0..3 {
            e.tick_at(&sc, &cfg, &syms, &super::Venue::Sim, &mut st, now).await;
        }
        let n = st.log.iter().filter(|l| l.msg.contains("no prices")).count();
        assert_eq!(n, 2, "one line per strategy, not per pass: {:?}", st.log);
    }
}

#[cfg(test)]
mod signal_retry {
    /// A signal with no price to trade at is kept and tried again, not marked done (network for
    /// the quote lookup: `cargo test --lib signal_retry -- --ignored`).
    #[tokio::test]
    #[ignore]
    async fn signal_without_price_is_kept() {
        use super::{Bar, Tf};
        let sc = crate::scanner::Scanner::new().unwrap();
        let cfg = crate::config::AlgoCfg { mode: "sim".into(), strategies: vec!["donchian".into()], extended_hours: true, ..Default::default() };
        let ny = |d: u32, h: u32, m: u32| chrono::TimeZone::with_ymd_and_hms(&chrono_tz::America::New_York, 2026, 12, d, h, m, 0).unwrap().timestamp();
        // 60 flat daily bars, then Monday 12-07 closes well above the 20-day high: a LONG breakout.
        let last = ny(7, 9, 30);
        let mut bars: Vec<Bar> = (0..60).map(|k| Bar { t: last - (60 - k) * 86_400, o: 100.0, h: 101.0, l: 99.0, c: 100.0, v: 1e6 }).collect();
        bars.push(Bar { t: last, o: 100.0, h: 111.0, l: 100.0, c: 110.0, v: 1e6 });
        let sym = "ZZQXNOPRICE".to_string();
        let mut e = super::Engine::default();
        let mut st = super::AlgoState::default();
        for (k, now) in [ny(8, 6, 0), ny(8, 6, 1), ny(8, 10, 0), ny(8, 10, 1)].into_iter().enumerate() {
            e.cache.insert((sym.clone(), Tf::Daily), (now, bars.clone()));
            e.tick_at(&sc, &cfg, &[sym.clone()], &super::Venue::Sim, &mut st, now).await;
            assert!(!st.acted.contains_key(&format!("{sym}|donchian")), "pass {k}: the signal was thrown away: {:?}", st.log);
        }
        let waits: Vec<&String> = st.log.iter().map(|l| &l.msg).filter(|m| m.contains("signal waiting")).collect();
        // Pre-market: "no pre-market price yet" once; regular session: "no live price yet" once.
        assert_eq!(waits.len(), 2, "{waits:?}");
        assert!(waits.iter().any(|m| m.contains("pre-market")) && waits.iter().any(|m| m.contains("no live price")), "{waits:?}");
        assert!(st.positions.is_empty());
    }
}

#[cfg(test)]
mod exit_fill_tests {
    use super::exit_fill;
    use crate::ibkr::Fill;

    fn near(got: Option<f64>, want: f64) -> bool {
        got.map(|g| (g - want).abs() < 1e-9).unwrap_or(false)
    }

    fn f(bought: bool, shares: f64, price: f64, id: &str) -> Fill {
        Fill { symbol: "MSTR".into(), bought, shares, price, exec_id: id.into(), ..Default::default() }
    }

    #[test]
    fn short_closed_by_one_buy_uses_its_price() {
        // The 12-14 MSTR case: short 20, bought back 20 @ 61.68 outside tvscan.
        let fills = vec![f(false, 20.0, 75.0, "a.01"), f(true, 20.0, 61.68, "b.01")];
        assert!(near(exit_fill(&fills, false, 20.0), 61.68));
    }

    #[test]
    fn long_closed_in_parts_averages_the_latest_sells() {
        let fills = vec![f(true, 4.0, 250.0, "a.01"), f(false, 1.0, 266.0, "b.01"), f(false, 3.0, 264.0, "c.01")];
        assert!(near(exit_fill(&fills, true, 4.0), (266.0 + 3.0 * 264.0) / 4.0));
    }

    #[test]
    fn takes_only_the_latest_shares_needed() {
        // An older sell of 2 (a trim) plus a later sell of 4: the position of 4 closed at 270.
        let fills = vec![f(false, 2.0, 260.0, "a.01"), f(false, 4.0, 270.0, "b.01")];
        assert!(near(exit_fill(&fills, true, 4.0), 270.0));
    }

    #[test]
    fn too_few_shares_in_the_list_is_no_answer() {
        let fills = vec![f(false, 2.0, 264.0, "a.01")];
        assert_eq!(exit_fill(&fills, true, 4.0), None);
        assert_eq!(exit_fill(&[], true, 4.0), None);
    }

    #[test]
    fn opposite_side_fills_are_ignored() {
        // A long is closed by sells; buys after it are a new position, not the exit.
        let fills = vec![f(true, 4.0, 264.0, "a.01")];
        assert_eq!(exit_fill(&fills, true, 4.0), None);
    }

    #[test]
    fn a_correction_replaces_the_fill_it_corrects() {
        let fills = vec![f(true, 20.0, 61.00, "x.01"), f(true, 20.0, 61.68, "x.02")];
        assert!(near(exit_fill(&fills, false, 20.0), 61.68));
    }
}

#[cfg(test)]
mod flat_by_tests {
    use super::{flat_by, AlgoPos, FlatBy};
    use chrono::TimeZone;

    fn ny(d: u32, h: u32, mi: u32) -> i64 {
        chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, d, h, mi, 0).unwrap().timestamp()
    }

    fn pos(intraday: bool, opened: i64) -> AlgoPos {
        AlgoPos { symbol: "AVGO".into(), intraday, opened, seen: true, qty: 4.0, long: true, ..Default::default() }
    }

    #[test]
    fn closes_a_held_intraday_position_from_ten_minutes_before_the_close() {
        let p = pos(true, ny(15, 10, 0));
        let held = vec!["AVGO".to_string()];
        assert_eq!(flat_by(&p, ny(15, 15, 49), Some(&held), false), FlatBy::Keep);
        assert_eq!(flat_by(&p, ny(15, 15, 50), Some(&held), false), FlatBy::Close);
        assert_eq!(flat_by(&p, ny(15, 16, 30), Some(&held), false), FlatBy::Close);
    }

    #[test]
    fn closes_one_left_over_from_an_earlier_day_at_once() {
        let p = pos(true, ny(14, 10, 0));
        assert_eq!(flat_by(&p, ny(15, 9, 40), Some(&["AVGO".to_string()]), false), FlatBy::Close);
    }

    #[test]
    fn swing_positions_are_left_alone() {
        let p = pos(false, ny(15, 10, 0));
        assert_eq!(flat_by(&p, ny(15, 15, 55), Some(&["AVGO".to_string()]), false), FlatBy::Keep);
    }

    #[test]
    fn sends_nothing_blind_when_the_position_list_could_not_be_read() {
        let p = pos(true, ny(15, 10, 0));
        assert_eq!(flat_by(&p, ny(15, 15, 55), None, false), FlatBy::Unconfirmed);
    }

    #[test]
    fn does_not_close_what_the_broker_no_longer_lists() {
        // Its stop may have filled at 15:49: a closing sell now would open a short.
        let p = pos(true, ny(15, 10, 0));
        assert_eq!(flat_by(&p, ny(15, 15, 55), Some(&[]), false), FlatBy::NotListed);
        // Never filled at all: nothing to close.
        let never = AlgoPos { seen: false, ..pos(true, ny(15, 10, 0)) };
        assert_eq!(flat_by(&never, ny(15, 15, 55), Some(&[]), false), FlatBy::Keep);
    }

    #[test]
    fn simulated_positions_close_without_a_broker() {
        let p = pos(true, ny(15, 10, 0));
        assert_eq!(flat_by(&p, ny(15, 15, 55), None, true), FlatBy::Close);
    }
}
