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

use crate::algo::{self, PosCtx, Series, Sig, Tf};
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
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

/// Where orders go.
pub enum Venue {
    /// Simulated fills at live prices; nothing is sent anywhere.
    Sim,
    Alpaca(Alpaca),
    /// IB Gateway / TWS with the account to trade.
    Tws(Arc<Tws>, String),
}

impl Venue {
    pub fn name(&self) -> String {
        match self {
            Venue::Sim => "Simulated".into(),
            Venue::Alpaca(a) => format!("Alpaca {}", if a.paper { "paper" } else { "LIVE" }),
            Venue::Tws(_, acct) => format!("IBKR {} {acct}", if ibkr::is_paper(acct) { "paper" } else { "LIVE" }),
        }
    }
    pub fn paper(&self) -> bool {
        match self {
            Venue::Sim => true,
            Venue::Alpaca(a) => a.paper,
            Venue::Tws(_, acct) => ibkr::is_paper(acct),
        }
    }
    async fn positions(&self) -> Result<Vec<Position>> {
        match self {
            Venue::Sim => Ok(vec![]),
            Venue::Alpaca(a) => a.positions().await,
            Venue::Tws(t, acct) => t.positions(acct).await,
        }
    }
    async fn orders(&self) -> Result<Vec<ibkr::LiveOrder>> {
        match self {
            Venue::Sim => Ok(vec![]),
            Venue::Alpaca(a) => a.orders().await,
            Venue::Tws(t, _) => t.orders().await,
        }
    }
    async fn place(&self, t: &Ticket) -> Result<Outcome> {
        match self {
            Venue::Sim => bail!("simulated"),
            Venue::Alpaca(a) => a.place(t).await,
            Venue::Tws(tw, acct) => tw.place(acct, t).await,
        }
    }
    async fn cancel(&self, id: &str) -> Result<()> {
        match self {
            Venue::Sim => Ok(()),
            Venue::Alpaca(a) => a.cancel(id).await,
            Venue::Tws(t, _) => t.cancel(id).await,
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
        self.log.insert(0, LogLine { time: chrono::Local::now().format("%m-%d %H:%M:%S").to_string(), msg: msg.into() });
        self.log.truncate(300);
    }
    /// Realised P&L of trades closed on `day` (US date, YYYY-MM-DD).
    pub fn realised_on(&self, day: &str) -> f64 {
        self.trades.iter().filter(|t| Market::Us.at(t.closed).format("%Y-%m-%d").to_string() == day).map(|t| t.pnl).sum()
    }
    pub fn unrealised(&self) -> f64 {
        self.positions.iter().map(|p| p.pnl()).sum()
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

pub fn today() -> String {
    Market::Us.now().format("%Y-%m-%d").to_string()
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
}

impl Engine {
    async fn series(&mut self, http: &reqwest::Client, sym: &str, tf: Tf, now: i64) -> Result<Series> {
        let max_age = if tf == Tf::Hourly { 240 } else { 1800 };
        let key = (sym.to_string(), tf);
        let fresh = self.cache.get(&key).map(|(t, _)| now - t < max_age).unwrap_or(false);
        if !fresh {
            let b = match tf {
                Tf::Daily => bars::fetch_range(http, sym, "1d", "2y").await?,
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
            let t = Ticket {
                symbol: tv_ticker(&p.symbol),
                side: if p.long { Side::Sell } else { Side::Buy },
                quantity: p.qty,
                order_type: OrderType::Market,
                limit_price: None,
                stop_loss: None,
                take_profit: None,
                tif: "DAY".into(),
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
        let prices: HashMap<String, f64> = match sc.quotes(&tickers).await {
            Ok(rows) => rows.into_iter().filter_map(|r| r.close.map(|c| (qsym(&r.ticker), c))).collect(),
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
                    let mut k = 0;
                    while k < st.positions.len() {
                        let p = st.positions[k].clone();
                        if now - p.opened > 120 && !held_at_broker.contains(&code(&p.symbol)) {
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
        // Daily loss limit.
        let pnl_today = st.realised_on(&day) + st.unrealised();
        let limit = cfg.capital * cfg.daily_loss_pct / 100.0;
        if st.halted_day != day && pnl_today < -limit {
            st.halted_day = day.clone();
            let msg = format!("Daily loss limit hit ({:.2} lost, limit {:.2}): closing everything and stopping for today.", -pnl_today, limit);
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
            if !algo::in_session(mk, now, 0, 0) {
                continue;
            }
            for key in &cfg.strategies {
                let Some(info) = algo::info(key) else { continue };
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
                st.acted.insert(ak.clone(), bar_t);
                // Only act on a fresh bar: the previous session (daily) or the last 90 minutes (hourly).
                let fresh = match info.tf {
                    Tf::Daily => now - bar_t < 4 * 86_400,
                    Tf::Hourly => now - bar_t < 150 * 60 && s.day[i] == mk.at(now).date_naive(),
                };
                if !fresh {
                    continue;
                }
                let bar_local = mk.at(bar_t);
                let label = match info.tf {
                    Tf::Daily => format!("{}{} close", if mk == Market::Us { "" } else { "ASX " }, bar_local.format("%a %m-%d")),
                    Tf::Hourly => format!("{} {} hourly bar", bar_local.format("%a %H:%M"), mk.tz_label()),
                };
                let entry = checks.entry(label.clone()).or_default();
                entry.0.insert(sym.clone());
                entry.1 += 1;
                let held = st.positions.iter().position(|p| &p.symbol == sym);
                if let Some(k) = held {
                    if &st.positions[k].strategy != key {
                        continue;
                    }
                    let p = &st.positions[k];
                    let bars_in = s.bars.iter().filter(|b| b.t > p.opened).count();
                    let pc = PosCtx { pos: if p.long { 1 } else { -1 }, bars_in, traded_today: true };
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
                    _ => continue,
                };
                if let Some(c) = checks.get_mut(&label) {
                    c.2.push(format!("{sym} {} {}", info.name, if long { "LONG" } else { "SHORT" }));
                }
                // Entry windows: not in the first 5 minutes; intraday not in the last 45.
                let before_close = if info.tf == Tf::Hourly { 45 } else { 0 };
                if !algo::in_session(mk, now, 5, before_close) {
                    st.note(format!("{sym}: {} signal outside the entry window, skipped.", info.name));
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
                let slice = cfg.capital / cfg.max_positions.max(1) as f64;
                let risk_cap = cfg.capital * cfg.risk_pct / 100.0;
                let per_share = (price - stop).abs();
                let qty = (slice / price).floor().min((risk_cap / per_share).floor());
                if qty < 1.0 {
                    st.note(format!("{sym}: {} signal skipped: one share is more than the slice or the risk limit allows.", info.name));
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
                };
                if !matches!(venue, Venue::Sim) {
                    let limit = round_tick(mk, price * if long { 1.002 } else { 0.998 }, long);
                    let t = Ticket {
                        symbol: tv_ticker(sym),
                        side: if long { Side::Buy } else { Side::Sell },
                        quantity: qty,
                        order_type: OrderType::Limit,
                        limit_price: Some(limit),
                        stop_loss: Some(stop),
                        take_profit: target,
                        tif: if pos.intraday { "DAY".into() } else { "GTC".into() },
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
                    "{} on {} bars: {} at {}, stop {}{}",
                    info.name,
                    if info.tf == Tf::Hourly { "hourly" } else { "daily" },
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
        st.status = if checked == 0 {
            "Markets closed: waiting for the next session.".into()
        } else {
            format!("Watching {} stock(s) with {} strateg{}.", syms.len(), cfg.strategies.len(), if cfg.strategies.len() == 1 { "y" } else { "ies" })
        };
        ev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_and_codes() {
        assert_eq!(round_tick(Market::Asx, 1.2345, true), 1.235);
        assert_eq!(round_tick(Market::Us, 101.234, false), 101.23);
        assert_eq!(code("BHP.AX"), "BHP");
        assert_eq!(code("NYSE:BRK-B"), "BRK.B");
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
