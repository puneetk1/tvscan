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
    async fn place(&self, t: &Ticket) -> Result<Outcome> {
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

/// Bare exchange code as brokers report it: "BHP.AX" → "BHP", "NASDAQ:AAPL" → "AAPL".
fn code(sym: &str) -> String {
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
}

impl AlgoPos {
    pub fn pnl(&self) -> f64 {
        (self.last - self.entry) * self.qty * if self.long { 1.0 } else { -1.0 }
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

/// How many shares the algo buys for a trade at `price` with a stop at `stop`: the smaller of an
/// equal slice of capital (capital ÷ most positions) and the share count that loses at most
/// risk_pct of capital at the stop. When that is under one share, the second value says why in
/// plain words and how much capital these settings would need.
pub fn size(cfg: &AlgoCfg, mk: Market, price: f64, stop: f64) -> (f64, Option<String>) {
    let cur = mk.currency();
    let fp = |v: f64| format!("{cur}{}", crate::quant::fmt_px(v));
    let capital = cfg.capital_for(mk);
    let n = cfg.max_positions.max(1) as f64;
    let slice = capital / n;
    let risk_cap = capital * cfg.risk_pct / 100.0;
    let per_share = (price - stop).abs();
    if price <= 0.0 || per_share <= 0.0 {
        return (0.0, None);
    }
    let qty = (slice / price).floor().min((risk_cap / per_share).floor());
    if qty >= 1.0 {
        return (qty, None);
    }
    let mut why = vec![];
    if price > slice {
        why.push(format!("1 share costs {} but each position gets {} ({} ÷ {} positions)", fp(price), fp(slice), fp(capital), cfg.max_positions.max(1)));
    }
    if per_share > risk_cap {
        why.push(format!(
            "the stop is {} away per share but a trade may lose at most {} ({}% of {})",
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
}

impl Engine {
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
            let b = match tf {
                Tf::Daily => {
                    let mut d = bars::fetch_range(http, sym, "1d", "2y").await?;
                    // Days the source has no daily close for: rebuild them from hourly bars.
                    if let Ok(h) = bars::fetch_range(http, sym, "60m", "1mo").await {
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
                Tf::Hourly => bars::fetch_range(http, sym, "60m", "1mo").await?,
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
                symbol: tv_ticker(&p.symbol),
                side: if p.long { Side::Sell } else { Side::Buy },
                quantity: p.qty,
                order_type: if ext { OrderType::Limit } else { OrderType::Market },
                limit_price: ext.then(|| round_tick(mk, px * if p.long { 0.995 } else { 1.005 }, !p.long)),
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
        let cost = Market::of(&p.symbol).cost();
        let gross = (exit - p.entry) * p.qty * if p.long { 1.0 } else { -1.0 };
        let pnl = gross - cost * (p.entry + exit) * p.qty;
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
            pnl_pct: if p.entry > 0.0 { pnl / (p.entry * p.qty) * 100.0 } else { 0.0 },
            reason: reason.into(),
            venue: p.venue.clone(),
        };
        st.note(format!(
            "Closed {} {} {} @ {} ({reason}): {}{:.2}",
            if p.long { "long" } else { "short" },
            p.qty,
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
        let tickers: Vec<String> = syms.iter().map(|s| tv_ticker(s)).collect();
        let prices = match sc.quotes(&tickers).await {
            Ok(rows) => {
                self.ratings = ratings_of(&rows);
                live_prices(rows, now).0
            }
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
                            "{pending}{} sh @ {} · stop {}{}{} · P&L {:+.2}. Exits on the strategy's exit rule or the stop.",
                            p.qty,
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
                    if let (_, Some(msg)) = size(cfg, mk, row.entry, row.stop) {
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
        let tickers: Vec<String> = syms.iter().map(|s| tv_ticker(s)).collect();
        let (prices, ext_quote) = match sc.quotes(&tickers).await {
            Ok(rows) => {
                self.ratings = ratings_of(&rows);
                live_prices(rows, now)
            }
            Err(e) => {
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
                            // Gone: the stop or the target filled. Book it at whichever is closer.
                            let px = match p.target {
                                Some(tg) if (p.last - tg).abs() < (p.last - p.stop).abs() => tg,
                                _ => p.stop,
                            };
                            st.positions[k].last = px;
                            let why = if Some(px) == p.target { "target filled at the broker" } else { "stop filled at the broker" };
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
        // Intraday positions: out 10 minutes before the close.
        let mut k = 0;
        while k < st.positions.len() {
            let p = &st.positions[k];
            let mk = Market::of(&p.symbol);
            let d = mk.at(now);
            let m = d.hour() * 60 + d.minute();
            if p.intraday && (m + 10 >= mk.close_min() || mk.at(p.opened).date_naive() != d.date_naive()) {
                self.close(venue, st, k, "flat by the close", &mut ev).await;
                continue;
            }
            k += 1;
        }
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
                let s = match self.series(sc.http(), sym, info.tf, now).await {
                    Ok(s) if !s.is_empty() => s,
                    Ok(_) => continue,
                    Err(e) => {
                        st.note(format!("{sym}: no prices for {}: {e:#}", info.name));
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
                // A signal that arrives before its entry window opens (e.g. 9:30–9:35) waits for it
                // instead of being thrown away: the bar is marked done only once it was acted on.
                let wait_key = format!("{ak}|{bar_t}");
                let window = entry_window(mk, now, info.tf, ph);
                if window {
                    st.acted.insert(ak.clone(), bar_t);
                }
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
                if ph.extended() && !ext_quote.contains(sym) {
                    st.note(format!("{sym}: {} signal skipped: no {} price yet.", info.name, ph.label()));
                    continue;
                }
                if st.positions.len() >= cfg.max_positions.max(1) {
                    st.note(format!("{sym}: {} signal skipped: already {} positions (the most allowed).", info.name, st.positions.len()));
                    continue;
                }
                if held_at_broker.contains(&code(sym)) {
                    st.note(format!("{sym}: skipped: you already hold it at the broker, and the algo never touches your own positions."));
                    continue;
                }
                let Some(&price) = prices.get(sym) else { continue };
                if (long && stop >= price) || (!long && stop <= price) {
                    st.note(format!("{sym}: {} signal skipped: price {} is already past the stop.", info.name, crate::quant::fmt_px(price)));
                    continue;
                }
                if let Some(t) = target {
                    if (long && t <= price) || (!long && t >= price) {
                        continue;
                    }
                }
                // Size: an equal slice of capital, cut so the loss at the stop fits risk_pct.
                let (qty, too_small) = size(cfg, mk, price, stop);
                if qty < 1.0 {
                    st.note(format!("{sym}: {} signal skipped. {}", info.name, too_small.unwrap_or_else(|| "No valid size.".into())));
                    continue;
                }
                let stop = round_tick(mk, stop, !long);
                let target = target.map(|t| round_tick(mk, t, long));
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
                    let limit = round_tick(mk, price * if long { 1.0 + if ext { 0.003 } else { 0.002 } } else { 1.0 - if ext { 0.003 } else { 0.002 } }, long);
                    let t = Ticket {
                        symbol: tv_ticker(sym),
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
                st.note(format!("Opened {} {} {}: {why}", if long { "long" } else { "short" }, qty, sym));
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
    }

    #[test]
    fn sizing_explains_too_small() {
        let cfg = AlgoCfg { capital: 900.0, max_positions: 4, risk_pct: 1.0, ..Default::default() };
        // CASY-like: $735 share, stop $87 away.
        let (q, why) = size(&cfg, Market::Us, 735.0, 822.0);
        assert_eq!(q, 0.0);
        let why = why.unwrap();
        assert!(why.contains("1 share costs") && why.contains("stop is") && why.contains("Needs about"), "{why}");
        // Cheap stock, tight stop: fits.
        let (q, why) = size(&cfg, Market::Us, 20.0, 19.5);
        assert_eq!(q, 11.0);
        assert!(why.is_none());
        // Only the risk limit blocks it.
        let (q, why) = size(&cfg, Market::Us, 100.0, 120.0);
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
        assert_eq!(size(&cfg, Market::Asx, 40.0, 38.0).0, 10.0);
        // Same numbers on a US stock: slice US$150 → 3, risk US$6 → 3 shares.
        assert_eq!(size(&cfg, Market::Us, 40.0, 38.0).0, 3.0);
        let why = size(&cfg, Market::Asx, 600.0, 500.0).1.unwrap();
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
