//! Interactive Brokers through IB Gateway or Trader Workstation (the socket "TWS API").
//!
//! You run IB Gateway (or TWS) yourself and log in there; tvscan connects to its API port
//! on this Mac (127.0.0.1). It never sees your IBKR password and only sends an order when
//! you confirm it in the app.

use crate::ibkr::{Fill, IbkrCfg, LiveOrder, OrderType as TicketType, Outcome, Position, Side, Status, Ticket};
use anyhow::{bail, Context, Result};
use ibapi::accounts::PositionUpdate;
use ibapi::contracts::{Contract, ContractMonth};
use ibapi::accounts::{AccountSummaryResult, AccountSummaryTags};
use ibapi::orders::{Action, ExecutionFilter, ExecutionSide, Executions, OcaType, Order, OrderOutcome, OrderType, Orders, TimeInForce};
use ibapi::Client;
use ibapi::subscriptions::SubscriptionItemStreamExt;
use futures::StreamExt;
use std::collections::HashMap;
use std::time::Duration;

pub struct Tws {
    client: Client,
    pub addr: String,
}

/// Start of `Placed::status` when the order went out but IBKR did not answer in time: the
/// order may be live and must be tracked, not treated as rejected.
pub const NO_ANSWER: &str = "sent, but no answer from IBKR yet";

/// Order ids of a sent order and its bracket legs, and IBKR's first answer.
#[derive(Debug, Clone)]
pub struct Placed {
    pub parent: i32,
    pub stop: Option<i32>,
    pub target: Option<i32>,
    pub status: std::result::Result<String, String>,
}

/// One of this client's orders as IBKR last reported it.
#[derive(Debug, Clone, Default)]
pub struct MyOrder {
    pub symbol: String,
    pub status: String,
    /// Still able to fill (not Filled, Cancelled or Inactive).
    pub working: bool,
    pub filled: f64,
    pub remaining: f64,
}

/// Which IBKR program usually listens on a port.
pub fn port_label(port: u16) -> &'static str {
    match port {
        4001 => "IB Gateway, live",
        4002 => "IB Gateway, paper",
        7496 => "TWS, live",
        7497 => "TWS, paper",
        _ => "custom port",
    }
}

fn help(cfg: &IbkrCfg) -> String {
    format!(
        "Start IB Gateway (or TWS) and log in. In IB Gateway open Configure > Settings > API > Settings: \
         turn on \"Enable ActiveX and Socket Clients\", check the socket port is {} ({}; live is 4001, paper is 4002), \
         and allow connections from 127.0.0.1.",
        cfg.tws_port,
        port_label(cfg.tws_port)
    )
}

/// Is anything listening on the API port? (Quick check before the API handshake.)
pub async fn port_open(cfg: &IbkrCfg) -> bool {
    let addr = format!("{}:{}", cfg.tws_host, cfg.tws_port);
    matches!(tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(&addr)).await, Ok(Ok(_)))
}

/// Find a running IB Gateway / TWS: the configured port first, then the standard ones.
pub async fn detect(cfg: &IbkrCfg) -> Option<u16> {
    let mut ports = vec![cfg.tws_port];
    for p in [4001, 4002, 7496, 7497] {
        if !ports.contains(&p) {
            ports.push(p);
        }
    }
    for p in ports {
        let c = IbkrCfg { tws_port: p, ..cfg.clone() };
        if port_open(&c).await {
            return Some(p);
        }
    }
    None
}

/// A readable name for an installed gateway ("IB Gateway 10.30", "TWS").
pub fn app_name(p: &std::path::Path) -> String {
    let stem = p.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    match stem.to_ascii_lowercase().as_str() {
        "ibgateway" => "IB Gateway".into(),
        "tws" => "TWS".into(),
        _ => stem,
    }
}

/// Where IB Gateway / TWS is installed (newest first), for the "Start IB Gateway" button.
pub fn find_apps() -> Vec<std::path::PathBuf> {
    if cfg!(windows) {
        // IBKR's Windows installers use C:\Jts\ibgateway\<version>\ibgateway.exe and C:\Jts\<version>\tws.exe.
        let mut out = vec![];
        for e in walkdir::WalkDir::new("C:\\Jts").max_depth(3).into_iter().flatten() {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            if n == "ibgateway.exe" || n == "tws.exe" {
                out.push(e.path().to_path_buf());
            }
        }
        // Gateway before TWS, newest version first.
        out.sort_by(|a, b| {
            let gw = |p: &std::path::PathBuf| p.to_string_lossy().to_ascii_lowercase().contains("ibgateway");
            gw(b).cmp(&gw(a)).then(b.cmp(a))
        });
        return out;
    }
    let mut roots = vec![std::path::PathBuf::from("/Applications")];
    if let Some(h) = dirs::home_dir() {
        roots.push(h.join("Applications"));
    }
    let mut out = vec![];
    for r in roots {
        for e in walkdir::WalkDir::new(r).max_depth(2).into_iter().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.ends_with(".app") && (n.starts_with("IB Gateway") || n.starts_with("Trader Workstation")) && !n.contains("Uninstall") {
                out.push(e.path().to_path_buf());
            }
        }
    }
    out.sort_by(|a, b| b.cmp(a));
    out
}

impl Tws {
    pub async fn connect(cfg: &IbkrCfg) -> Result<Tws> {
        let addr = format!("{}:{}", cfg.tws_host, cfg.tws_port);
        if !port_open(cfg).await {
            bail!("Nothing is listening on {addr}, so IB Gateway / TWS isn't running or its API is off. {}", help(cfg));
        }
        let client = tokio::time::timeout(Duration::from_secs(10), Client::connect(&addr, cfg.tws_client_id))
            .await
            .map_err(|_| anyhow::anyhow!("IB Gateway at {addr} accepted the connection but did not finish the API handshake. {}", help(cfg)))?
            .with_context(|| {
                format!(
                    "IB Gateway at {addr} refused the API connection (client id {} may already be in use by another program, \
                     or 127.0.0.1 is not a trusted IP). {}",
                    cfg.tws_client_id,
                    help(cfg)
                )
            })?;
        Ok(Tws { client, addr })
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub fn status(&self) -> Status {
        let ok = self.is_connected();
        Status {
            authenticated: ok,
            connected: ok,
            competing: false,
            message: format!("{} (server v{})", self.addr, self.client.server_version()),
        }
    }

    pub async fn accounts(&self) -> Result<Vec<String>> {
        Ok(self.client.managed_accounts().await?)
    }

    /// Positions (market price and P&L are filled in by the caller from live quotes).
    pub async fn positions(&self, account: &str) -> Result<Vec<Position>> {
        let mut sub = self.client.positions().await?.filter_data();
        let mut out = vec![];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), sub.next()).await {
                Ok(Some(Ok(PositionUpdate::Position(p)))) => {
                    if (account.is_empty() || p.account == account) && p.position != 0.0 {
                        out.push(Position {
                            symbol: p.contract.symbol.to_string(),
                            quantity: p.position,
                            avg_cost: p.average_cost,
                            ..Default::default()
                        });
                    }
                }
                Ok(Some(Ok(PositionUpdate::End))) => return Ok(out),
                // A list that stops without its end marker is incomplete: never report it as
                // "nothing held", or open positions look closed.
                Ok(None) => bail!("IB Gateway ended the position list early"),
                Err(_) => bail!("IB Gateway did not finish the position list within 5 seconds"),
                Ok(Some(Err(e))) => return Err(e.into()),
            }
        }
    }

    /// Fills of `symbol` in `account` since `since` (unix seconds), oldest first, from every
    /// client and from orders placed outside the API. IBKR keeps at most 7 days of them.
    pub async fn fills(&self, account: &str, symbol: &str, since: i64) -> Result<Vec<Fill>> {
        let now = chrono::Utc::now().timestamp();
        let days = ((now - since).max(0) / 86_400 + 1).min(7) as i32;
        let filter = ExecutionFilter {
            account: account.to_string(),
            symbol: symbol.to_string(),
            time: time::OffsetDateTime::from_unix_timestamp(since.max(now - 7 * 86_400)).ok(),
            last_n_days: days,
            ..Default::default()
        };
        let mut sub = self.client.executions(filter).await?.filter_data();
        let mut out = vec![];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), sub.next()).await {
                Ok(Some(Ok(Executions::ExecutionData(d)))) => {
                    let e = &d.execution;
                    if e.shares > 0.0 && e.price > 0.0 && d.contract.symbol.to_string().eq_ignore_ascii_case(symbol) {
                        out.push(Fill {
                            symbol: d.contract.symbol.to_string(),
                            bought: e.side == ExecutionSide::Bought,
                            shares: e.shares,
                            price: e.price,
                            exec_id: e.execution_id.clone(),
                            order_id: e.order_id,
                            client_id: e.client_id,
                        });
                    }
                }
                Ok(Some(Ok(_))) => {}
                // The list ends with IBKR's end marker.
                Ok(None) => return Ok(out),
                Err(_) => bail!("IB Gateway did not finish the fill list within 5 seconds"),
                Ok(Some(Err(e))) => return Err(e.into()),
            }
        }
    }

    /// Open orders from every client connected to this gateway. A list that doesn't finish in
    /// time is returned as far as it got (for display).
    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
        self.orders_inner(false).await
    }

    /// Like [`Tws::orders`], but a list that doesn't finish in time is an error, never a short
    /// list: for decisions that must not miss an order.
    pub async fn orders_complete(&self) -> Result<Vec<LiveOrder>> {
        self.orders_inner(true).await
    }

    async fn orders_inner(&self, strict: bool) -> Result<Vec<LiveOrder>> {
        let mut sub = self.client.all_open_orders().await?.filter_data();
        let mut list: Vec<LiveOrder> = vec![];
        let mut status: HashMap<i32, String> = HashMap::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(3), sub.next()).await {
                Ok(Some(Ok(Orders::OpenOrder(d)))) => {
                    let o = &d.order;
                    let price = match (o.limit_price, o.aux_price) {
                        (Some(l), _) if l > 0.0 => format!("{l:.2}"),
                        (_, Some(a)) if a > 0.0 => format!("stop {a:.2}"),
                        _ => "MKT".into(),
                    };
                    list.push(LiveOrder {
                        order_id: o.order_id.to_string(),
                        symbol: d.contract.symbol.to_string(),
                        side: format!("{:?}", o.action).to_uppercase(),
                        quantity: o.total_quantity,
                        order_type: o.order_type.as_ref().map(|t| format!("{t:?}")).unwrap_or_default(),
                        price,
                        status: format!("{}", d.order_state.status),
                    });
                }
                Ok(Some(Ok(Orders::OrderStatus(s)))) => {
                    status.insert(s.order_id, format!("{}", s.status));
                }
                Ok(None) => break,
                Err(_) if strict => bail!("IB Gateway did not finish the open-order list within 3 seconds"),
                Err(_) => break,
                Ok(Some(Err(e))) => return Err(e.into()),
            }
        }
        for o in list.iter_mut() {
            if let Some(s) = o.order_id.parse::<i32>().ok().and_then(|id| status.get(&id)) {
                o.status = s.clone();
            }
        }
        Ok(list)
    }

    /// Send an order (with optional protective stop and profit target as child orders).
    /// Only called after the user reviewed and confirmed the ticket in the app.
    pub async fn place(&self, account: &str, t: &Ticket) -> Result<Outcome> {
        let p = self.place_tracked(account, t).await?;
        match p.status {
            Ok(status) => Ok(Outcome::Placed { order_id: p.parent.to_string(), status }),
            Err(e) => Err(anyhow::anyhow!(e)),
        }
    }

    /// This connection's API client id (order ids are per client).
    /// Regular-session 5-minute TRADES bars for the last `days` days from IB Gateway, oldest first,
    /// each stamped with its start time (the bar still forming included). ASX stocks use the
    /// ASX listing in AUD. Needs IBKR market data for the exchange: without it IBKR answers
    /// with an error (no bars), never with delayed bars.
    pub async fn bars_5m(&self, sym: &str, days: i32) -> Result<Vec<crate::bars::Bar>> {
        use ibapi::market_data::historical::{BarSize, BarTimestamp, Duration, WhatToShow};
        use ibapi::market_data::TradingHours;
        let bare = crate::scanner::bare(sym).trim_end_matches(".AX").to_string();
        let contract = match crate::market::Market::of(sym) {
            crate::market::Market::Asx => asx_contract(&bare),
            crate::market::Market::Us => Contract::stock(bare.as_str()).build(),
        };
        let data = self
            .client
            .historical_data(&contract, BarSize::Min5)
            .what_to_show(WhatToShow::Trades)
            .duration(Duration::days(days.max(1)))
            .trading_hours(TradingHours::Regular)
            .fetch()
            .await
            .map_err(|e| anyhow::anyhow!("IBKR 5-minute bars for {sym}: {e}"))?;
        let mut out: Vec<crate::bars::Bar> = data
            .bars
            .iter()
            .filter_map(|b| {
                let t = match b.date {
                    BarTimestamp::DateTime(d) => d.unix_timestamp(),
                    BarTimestamp::Date(_) => return None,
                };
                Some(crate::bars::Bar { t, o: b.open, h: b.high, l: b.low, c: b.close, v: b.volume.unwrap_or(0.0).max(0.0) })
            })
            .collect();
        out.sort_by_key(|b| b.t);
        out.dedup_by_key(|b| b.t);
        Ok(out)
    }

    pub fn client_id(&self) -> i32 {
        self.client.client_id()
    }

    /// This client's open orders by order id, read to IBKR's end-of-list marker. An
    /// incomplete or timed-out list is an error, never a short list, so a working order is
    /// never taken for a finished one.
    pub async fn my_orders(&self) -> Result<HashMap<i32, MyOrder>> {
        let mut sub = self.client.open_orders().await?.filter_data();
        let mut out: HashMap<i32, MyOrder> = HashMap::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), sub.next()).await {
                Ok(Some(Ok(Orders::OpenOrder(d)))) => {
                    let e = out.entry(d.order.order_id).or_default();
                    e.symbol = d.contract.symbol.to_string();
                    e.status = format!("{}", d.order_state.status);
                    e.working = !d.order_state.status.is_terminal();
                }
                Ok(Some(Ok(Orders::OrderStatus(s)))) => {
                    let e = out.entry(s.order_id).or_default();
                    e.status = format!("{}", s.status);
                    e.working = !s.status.is_terminal();
                    e.filled = s.filled;
                    e.remaining = s.remaining;
                }
                Ok(None) => return Ok(out),
                Err(_) => bail!("IB Gateway did not finish the open-order list within 5 seconds"),
                Ok(Some(Err(e))) => return Err(e.into()),
            }
        }
    }

    /// Send an order (and its bracket legs) and return every order id. Err only when nothing
    /// was sent; once the orders are submitted the ids come back even if IBKR's answer is a
    /// rejection or never arrives (then `status` is Err), so the caller can track them.
    pub async fn place_tracked(&self, account: &str, t: &Ticket) -> Result<Placed> {
        self.place_inner(account, t, false, None).await
    }

    /// Like `place_tracked` (or `place_tracked_ah` when `ah`), with the bracket's stop and target
    /// in the named one-cancels-all group, so a closing order sent later with
    /// [`Tws::place_close_oca`] joins them: whichever fills first reduces the others, and the
    /// shares keep their stop until the close has filled.
    pub async fn place_tracked_oca(&self, account: &str, t: &Ticket, ah: bool, oca: &str) -> Result<Placed> {
        self.place_inner(account, t, ah, Some(oca)).await
    }

    /// Send a closing order (no bracket legs) in the one-cancels-all group `oca`. With
    /// `backstop` (stop price), a protective stop for the same shares goes out first in the same
    /// group, for a position whose own stop is gone: the shares are never left without one, and
    /// whichever of the two fills first reduces the other. `parent` is the close's order id,
    /// `stop` the new stop's. Err only when nothing was sent.
    pub async fn place_close_oca(&self, account: &str, t: &Ticket, oca: &str, backstop: Option<f64>) -> Result<Placed> {
        t.validate()?;
        let contract = self.order_contract(&t.symbol).await?;
        let side = if t.side == Side::Buy { Action::Buy } else { Action::Sell };
        let mut orders = vec![];
        let mut stop_id = None;
        if let Some(px) = backstop {
            let id = self.client.next_order_id();
            stop_id = Some(id);
            // Outside regular hours a plain stop never triggers: a stop-limit 1% (at least $0.05) past it.
            let past = (px * 0.01).max(0.05);
            let lim = (((if side == Action::Sell { px - past } else { px + past }) * 100.0).round()) / 100.0;
            orders.push(Order {
                order_id: id,
                action: side,
                total_quantity: t.quantity,
                order_type: Some(if t.outside_rth { OrderType::StopLimit } else { OrderType::Stop }),
                aux_price: Some(px),
                limit_price: t.outside_rth.then_some(lim),
                tif: TimeInForce::GoodTillCanceled,
                account: account.to_string(),
                outside_rth: t.outside_rth,
                oca_group: oca.to_string(),
                oca_type: OcaType::ReduceWithBlock,
                transmit: true,
                ..Default::default()
            });
        }
        let close_id = self.client.next_order_id();
        orders.push(close_order(account, close_id, t, oca));
        match self.client.submit_orders(orders.iter().map(|o| (o.order_id, &contract, o))).await {
            Ok(()) => {}
            // Stopped partway: whatever may have gone out (the backstop stop above all) is
            // returned so the caller tracks it, never left as an untracked GTC order. The close
            // may or may not be at IBKR: tracked the same way as an unanswered order.
            Err(ibapi::Error::OrdersPartiallySent { sent, source, .. }) => {
                return Ok(partial_placed(close_id, stop_id, &sent, &source.to_string()));
            }
            Err(e) => return Err(e.into()),
        }
        let status = match self.client.wait_for_fill(close_id, Duration::from_secs(4)).await {
            Ok(o) => outcome_text(o),
            Err(e) => Err(format!("{NO_ANSWER}: {e}")),
        };
        Ok(Placed { parent: close_id, stop: stop_id, target: None, status })
    }

    /// Modify a working close sent by [`Tws::place_close_oca`] (same order id, same group):
    /// re-price it without cancelling, since cancelling one member of a one-cancels-all group
    /// cancels every member, its stop included. IBKR refuses a modify that changes the order
    /// type; a refused modify leaves the order working as it was.
    pub async fn modify_close_oca(&self, account: &str, order_id: i32, t: &Ticket, oca: &str) -> Result<()> {
        t.validate()?;
        let contract = self.order_contract(&t.symbol).await?;
        let o = close_order(account, order_id, t, oca);
        self.client.submit_order(order_id, &contract, &o).await?;
        Ok(())
    }

    /// NetLiquidation, BuyingPower, DayTradesRemaining and the exchange rates of every currency
    /// (IBKR's `$LEDGER:ALL`), as (account, tag, value, currency) rows, read to IBKR's end marker.
    pub async fn account_rows(&self) -> Result<Vec<(String, String, String, String)>> {
        let tags = [AccountSummaryTags::NET_LIQUIDATION, AccountSummaryTags::BUYING_POWER, AccountSummaryTags::DAY_TRADES_REMAINING, "$LEDGER:ALL"];
        let mut sub = self.client.account_summary("All", &tags).await?.filter_data();
        let mut out = vec![];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), sub.next()).await {
                Ok(Some(Ok(AccountSummaryResult::Summary(r)))) => out.push((r.account, r.tag, r.value, r.currency)),
                Ok(Some(Ok(AccountSummaryResult::End))) => return Ok(out),
                Ok(None) => bail!("IB Gateway ended the account summary early"),
                Err(_) => bail!("IB Gateway did not finish the account summary within 5 seconds"),
                Ok(Some(Err(e))) => return Err(e.into()),
            }
        }
    }

    /// Today's profit or loss of the whole account (realised + unrealised, base currency), from
    /// IBKR's P&L feed. None when IBKR sends no figure within 3 seconds.
    pub async fn day_pnl(&self, account: &str) -> Result<Option<f64>> {
        let mut sub = self.client.pnl(account).subscribe().await?.filter_data();
        match tokio::time::timeout(Duration::from_secs(3), sub.next()).await {
            Ok(Some(Ok(p))) => Ok(p.daily_pnl.filter(|v| v.is_finite() && v.abs() < 1e12)),
            Ok(Some(Err(e))) => Err(e.into()),
            _ => Ok(None),
        }
    }

    /// Like `place_tracked`, for after-hours trading: every order may fill outside regular
    /// hours, and the stop is a stop-limit (a plain stop never triggers outside regular hours)
    /// with its limit 1% past the stop (at least $0.05) so it can still fill on a jump.
    pub async fn place_tracked_ah(&self, account: &str, t: &Ticket) -> Result<Placed> {
        self.place_inner(account, t, true, None).await
    }

    /// A lone GTC stop-limit for a US stock that may trigger outside regular hours: protection
    /// for shares held overnight when their bracket stop is gone. Returns the order id.
    pub async fn place_stop_limit(&self, account: &str, symbol: &str, sell: bool, qty: f64, stop: f64, limit: f64) -> Result<i32> {
        let sym = crate::scanner::bare(symbol);
        let contract = Contract::stock(sym.as_str()).build();
        let id = self.client.next_order_id();
        let o = Order {
            order_id: id,
            action: if sell { Action::Sell } else { Action::Buy },
            total_quantity: qty,
            order_type: Some(OrderType::StopLimit),
            aux_price: Some(stop),
            limit_price: Some(limit),
            tif: TimeInForce::GoodTillCanceled,
            account: account.to_string(),
            outside_rth: true,
            transmit: true,
            ..Default::default()
        };
        self.client.submit_orders([(id, &contract, &o)].into_iter()).await?;
        Ok(id)
    }

    /// The contract to send orders for. ASX stocks: SMART routing (IB Gateway rejects
    /// direct-routed orders by default, error 10311), pinned to the ASX listing in AUD so IBKR
    /// never picks a US namesake. Futures: the contract month the symbol pins
    /// ("MNQ=F@202603"), else IBKR's front month.
    async fn order_contract(&self, symbol: &str) -> Result<Contract> {
        Ok(if crate::futures::is_future(symbol) {
            self.future_contract(symbol).await?.0
        } else {
            let sym = crate::scanner::bare(symbol).trim_end_matches(".AX").to_string();
            match crate::market::Market::of(symbol) {
                crate::market::Market::Asx => asx_contract(&sym),
                crate::market::Market::Us => Contract::stock(sym.as_str()).build(),
            }
        })
    }

    async fn place_inner(&self, account: &str, t: &Ticket, ah: bool, oca: Option<&str>) -> Result<Placed> {
        t.validate()?;
        let contract = self.order_contract(&t.symbol).await?;
        let (side, exit) = if t.side == Side::Buy { (Action::Buy, Action::Sell) } else { (Action::Sell, Action::Buy) };
        let tif = if t.tif == "GTC" { TimeInForce::GoodTillCanceled } else { TimeInForce::Day };
        let has_children = t.stop_loss.is_some() || t.take_profit.is_some();
        let parent_id = self.client.next_order_id();
        let parent = Order {
            order_id: parent_id,
            action: side,
            total_quantity: t.quantity,
            order_type: Some(if t.order_type == TicketType::Market { OrderType::Market } else { OrderType::Limit }),
            limit_price: if t.order_type == TicketType::Limit { t.limit_price } else { None },
            tif,
            account: account.to_string(),
            transmit: !has_children,
            outside_rth: t.outside_rth || ah,
            ..Default::default()
        };
        let mut orders = vec![parent];
        let children: Vec<(OrderType, f64)> = [t.stop_loss.map(|p| (OrderType::Stop, p)), t.take_profit.map(|p| (OrderType::Limit, p))]
            .into_iter()
            .flatten()
            .collect();
        let n = children.len();
        let (mut stop_id, mut target_id) = (None, None);
        for (k, (kind, px)) in children.into_iter().enumerate() {
            let stop = kind == OrderType::Stop;
            let id = self.client.next_order_id();
            if stop { stop_id = Some(id) } else { target_id = Some(id) }
            // After hours the stop is a stop-limit, its limit 1% (at least $0.05) past the stop.
            let past = (px * 0.01).max(0.05);
            let stop_limit = if exit == Action::Sell { px - past } else { px + past };
            let stop_limit = (stop_limit * 100.0).round() / 100.0;
            orders.push(Order {
                order_id: id,
                parent_id,
                action: exit,
                total_quantity: t.quantity,
                order_type: Some(if stop && ah { OrderType::StopLimit } else { kind }),
                limit_price: if stop { if ah { Some(stop_limit) } else { None } } else { Some(px) },
                aux_price: if stop { Some(px) } else { None },
                tif: TimeInForce::GoodTillCanceled,
                account: account.to_string(),
                outside_rth: ah,
                oca_group: oca.unwrap_or_default().to_string(),
                oca_type: if oca.is_some() { OcaType::ReduceWithBlock } else { OcaType::None },
                // The last child transmits the whole bracket.
                transmit: k + 1 == n,
                ..Default::default()
            });
        }
        match self.client.submit_orders(orders.iter().map(|o| (o.order_id, &contract, o))).await {
            Ok(()) => {}
            // Stopped partway: the bracket was never transmitted (only its last leg transmits it),
            // so cancel every leg that may be held at IBKR and report nothing placed.
            Err(ibapi::Error::OrdersPartiallySent { sent, source, .. }) => {
                for id in &sent {
                    let _ = self.client.cancel_order(*id).await;
                }
                bail!("the order was only partly sent to IB Gateway ({source}); the legs sent ({sent:?}) were cancelled");
            }
            Err(e) => return Err(e.into()),
        }
        let placed = |status: std::result::Result<String, String>| Placed { parent: parent_id, stop: stop_id, target: target_id, status };
        // Wait briefly for IBKR to accept or reject the entry order.
        let outcome = match self.client.wait_for_fill(parent_id, Duration::from_secs(4)).await {
            Ok(o) => o,
            Err(e) => return Ok(placed(Err(format!("{NO_ANSWER}: {e}")))),
        };
        Ok(placed(outcome_text(outcome)))
    }

    /// A futures contract, fully defined by IBKR, and its month ("202603"). The symbol's pinned
    /// month ("MNQ=F@202603") when it has one, else the contract IBKR treats as the front month.
    pub async fn future_contract(&self, sym: &str) -> Result<(Contract, String)> {
        let (f, month) = crate::futures::parse(sym).with_context(|| format!("{sym} is not a future tvscan knows"))?;
        let wait = Duration::from_secs(15);
        let details = match &month {
            None => {
                let c = Contract::continuous_futures(f.root).on_exchange(f.exchange).build();
                tokio::time::timeout(wait, self.client.front_month(&c))
                    .await
                    .map_err(|_| anyhow::anyhow!("IB Gateway did not answer the front-month lookup for {}", f.root))?
                    .with_context(|| format!("IBKR has no front month for {} on {}", f.root, f.exchange))?
            }
            Some(m) => {
                let (y, mo) = (m[..4].parse::<u16>()?, m[4..].parse::<u8>()?);
                let c = Contract::futures(f.root).expires_in(ContractMonth::new(y, mo)?).on_exchange(f.exchange).build();
                let rows = tokio::time::timeout(wait, self.client.contract_details(&c).fetch())
                    .await
                    .map_err(|_| anyhow::anyhow!("IB Gateway did not answer the contract lookup for {} {m}", f.root))??;
                rows.into_iter()
                    .find(|d| d.contract.trading_class.is_empty() || d.contract.trading_class == f.root)
                    .with_context(|| format!("IBKR lists no {} contract for {m}", f.root))?
            }
        };
        let got = details.contract.last_trade_date_or_contract_month.as_ref().map(|e| e.to_string()).unwrap_or_default();
        let got: String = got.chars().filter(|c| c.is_ascii_digit()).take(6).collect();
        if got.len() != 6 {
            bail!("IBKR returned {} without a contract month", f.root);
        }
        if let Some(m) = &month {
            if &got != m {
                bail!("IBKR returned {} {got}, not the {m} contract asked for", f.root);
            }
        }
        Ok((details.contract, got))
    }

    /// The live bid, ask and last of a stock from IB Gateway, for the risk gate's spread check
    /// and the entry score. A short streaming request (not a snapshot, which IBKR can take up to
    /// 11 s to end) read for at most [`QUOTE_WAIT`], then cancelled; the answer, or its absence,
    /// is cached per symbol for [`QUOTE_TTL_S`] seconds.
    ///
    /// The request uses the session's market data type (real-time unless something switched it).
    /// Without a live subscription IBKR either refuses (error 354/10089: no quote) or, if delayed
    /// data was switched on, sends 15-20 minute old ticks: those are marked `delayed` and
    /// [`BidAsk::live`] ignores them, so the spread check stays inactive rather than judging a
    /// stale spread. Futures are not quoted (their contract lookup can take seconds): None.
    pub async fn quote(&self, sym: &str) -> Option<BidAsk> {
        if crate::futures::is_future(sym) {
            return None;
        }
        let key = quote_key(sym);
        let now = std::time::Instant::now();
        if let Some(hit) = quote_cache_get(&key, now) {
            return hit;
        }
        let got = self.quote_uncached(sym).await;
        quote_cache_put(&key, now, got);
        got
    }

    async fn quote_uncached(&self, sym: &str) -> Option<BidAsk> {
        use ibapi::market_data::realtime::{Quote, TickTypes};
        use ibapi::market_data::MarketDataType;
        use ibapi::subscriptions::SubscriptionItem;
        let bare = crate::scanner::bare(sym).trim_end_matches(".AX").to_string();
        let contract = match crate::market::Market::of(sym) {
            crate::market::Market::Asx => asx_contract(&bare),
            crate::market::Market::Us => Contract::stock(bare.as_str()).build(),
        };
        let deadline = tokio::time::Instant::now() + QUOTE_WAIT;
        let mut sub = tokio::time::timeout_at(deadline, self.client.market_data(&contract).subscribe()).await.ok()?.ok()?;
        let mut q = Quote::default();
        let mut delayed_seen = false;
        loop {
            match tokio::time::timeout_at(deadline, sub.next()).await {
                Ok(Some(Ok(SubscriptionItem::Data(t)))) => {
                    if matches!(t, TickTypes::SnapshotEnd) {
                        break;
                    }
                    delayed_seen |= delayed_tick(&t);
                    q.apply(&t);
                    if q.bid.is_some_and(|b| b > 0.0) && q.ask.is_some_and(|a| a > 0.0) {
                        break;
                    }
                }
                Ok(Some(Ok(_))) => {}
                // Refused (no permission), stream closed or the wait is over.
                Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
            }
        }
        sub.cancel().await;
        let delayed = delayed_seen || matches!(q.market_data_type, Some(MarketDataType::Delayed | MarketDataType::DelayedFrozen | MarketDataType::Frozen));
        let pos = |x: Option<f64>| x.filter(|v| v.is_finite() && *v > 0.0);
        let out = BidAsk { bid: pos(q.bid), ask: pos(q.ask), last: pos(q.last), delayed };
        (out.bid.is_some() || out.ask.is_some() || out.last.is_some()).then_some(out)
    }

    /// IBKR's front-month contract for a future, as its month ("202603").
    pub async fn front_month(&self, sym: &str) -> Result<String> {
        let f = crate::futures::spec(sym).with_context(|| format!("{sym} is not a future tvscan knows"))?;
        Ok(self.future_contract(&f.key()).await?.1)
    }

    pub async fn cancel(&self, order_id: &str) -> Result<()> {
        let id: i32 = order_id.parse().context("bad order id")?;
        let _ = self.client.cancel_order(id).await?;
        Ok(())
    }
}

/// A closing order (no legs) in the one-cancels-all group `oca`.
fn close_order(account: &str, id: i32, t: &Ticket, oca: &str) -> Order {
    Order {
        order_id: id,
        action: if t.side == Side::Buy { Action::Buy } else { Action::Sell },
        total_quantity: t.quantity,
        order_type: Some(if t.order_type == TicketType::Market { OrderType::Market } else { OrderType::Limit }),
        limit_price: if t.order_type == TicketType::Limit { t.limit_price } else { None },
        tif: if t.tif == "GTC" { TimeInForce::GoodTillCanceled } else { TimeInForce::Day },
        account: account.to_string(),
        outside_rth: t.outside_rth,
        oca_group: oca.to_string(),
        oca_type: OcaType::ReduceWithBlock,
        transmit: true,
        ..Default::default()
    }
}

/// The ids of an OCA close (and backstop) whose send stopped partway: an id that may have gone
/// out is kept (so it is tracked); one never written is dropped. The status says it is unknown.
fn partial_placed(close_id: i32, stop_id: Option<i32>, sent: &[i32], why: &str) -> Placed {
    Placed {
        parent: if sent.contains(&close_id) { close_id } else { 0 },
        stop: stop_id.filter(|id| sent.contains(id)),
        target: None,
        status: Err(format!("{NO_ANSWER}: the send stopped partway ({why})")),
    }
}

/// IBKR's first answer to a sent order, in words: Ok while it lives or filled, Err when refused or ended.
fn outcome_text(outcome: OrderOutcome) -> std::result::Result<String, String> {
    match outcome {
        OrderOutcome::Rejected(notice) => {
            let msg = notice.to_string();
            let hint = if msg.to_lowercase().contains("read-only") || msg.contains("321") {
                " IB Gateway's API is read-only: untick \"Read-Only API\" in Configure > Settings > API > Settings to allow orders."
            } else {
                ""
            };
            Err(format!("IBKR rejected the order: {msg}.{hint}"))
        }
        OrderOutcome::PendingCreation(notice) => Ok(format!("pending: {notice}")),
        OrderOutcome::Filled(s) => Ok(format!("filled {} @ {:.2}", s.filled, s.average_fill_price.unwrap_or(0.0))),
        OrderOutcome::Ended(s) => Err(format!("IBKR ended the order without filling it: {}", s.status)),
        OrderOutcome::TimedOut(Some(s)) => Ok(format!("{}", s.status)),
        OrderOutcome::TimedOut(None) => Ok("sent (no status yet, check Open orders)".into()),
    }
}

/// How long a quote request waits for both a bid and an ask.
pub const QUOTE_WAIT: Duration = Duration::from_secs(2);
/// How long a quote (or the lack of one) is reused, seconds.
pub const QUOTE_TTL_S: u64 = 5;

/// A level-1 quote from IBKR.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BidAsk {
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub last: Option<f64>,
    /// IBKR sent delayed or frozen data (no live subscription, or the market is closed).
    pub delayed: bool,
}

impl BidAsk {
    /// (bid, ask) when both are live and not crossed; None otherwise (spread check inactive).
    pub fn live(&self) -> Option<(f64, f64)> {
        match (self.bid, self.ask) {
            (Some(b), Some(a)) if !self.delayed && b > 0.0 && a >= b => Some((b, a)),
            _ => None,
        }
    }
}

/// The quote cache key: the symbol in Yahoo form, which differs per market ("BHP" in the US,
/// "BHP.AX" on the ASX), so two listings never share a quote.
pub fn quote_key(sym: &str) -> String {
    crate::bars::yahoo_symbol(sym)
}

/// Is this a delayed (or delayed-frozen) price tick? Some gateways send delayed ticks without a
/// MarketDataType tick first.
fn delayed_tick(t: &ibapi::market_data::realtime::TickTypes) -> bool {
    use ibapi::contracts::tick_types::TickType as K;
    use ibapi::market_data::realtime::TickTypes;
    let k = match t {
        TickTypes::Price(p) => &p.tick_type,
        TickTypes::PriceSize(p) => &p.price_tick_type,
        TickTypes::Size(z) => &z.tick_type,
        _ => return false,
    };
    matches!(k, K::DelayedBid | K::DelayedAsk | K::DelayedLast | K::DelayedBidSize | K::DelayedAskSize | K::DelayedLastSize)
}

type QuoteCache = HashMap<String, (std::time::Instant, Option<BidAsk>)>;
static QUOTES: std::sync::Mutex<Option<QuoteCache>> = std::sync::Mutex::new(None);

fn quote_cache_get(key: &str, now: std::time::Instant) -> Option<Option<BidAsk>> {
    let g = QUOTES.lock().unwrap_or_else(|e| e.into_inner());
    let (at, q) = g.as_ref()?.get(key)?;
    (now.saturating_duration_since(*at) < Duration::from_secs(QUOTE_TTL_S)).then_some(*q)
}

fn quote_cache_put(key: &str, now: std::time::Instant, q: Option<BidAsk>) {
    let mut g = QUOTES.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    m.retain(|_, (at, _)| now.saturating_duration_since(*at) < Duration::from_secs(60));
    m.insert(key.to_string(), (now, q));
}

/// An ASX stock for orders: SMART-routed, primary listing ASX, in AUD.
fn asx_contract(sym: &str) -> Contract {
    Contract::stock(sym).on_exchange("SMART").primary("ASX").in_currency("AUD").build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_live_uncrossed_quote_is_used_for_the_spread() {
        let q = BidAsk { bid: Some(10.0), ask: Some(10.02), last: Some(10.01), delayed: false };
        assert_eq!(q.live(), Some((10.0, 10.02)));
        assert_eq!(BidAsk { delayed: true, ..q }.live(), None, "delayed data never judges a spread");
        assert_eq!(BidAsk { ask: None, ..q }.live(), None);
        assert_eq!(BidAsk { bid: Some(10.05), ..q }.live(), None, "crossed");
    }

    #[test]
    fn quotes_are_cached_for_five_seconds() {
        let t0 = std::time::Instant::now();
        let q = Some(BidAsk { bid: Some(1.0), ask: Some(1.01), last: None, delayed: false });
        quote_cache_put("ZZQ", t0, q);
        assert_eq!(quote_cache_get("ZZQ", t0 + Duration::from_secs(4)), Some(q));
        assert_eq!(quote_cache_get("ZZQ", t0 + Duration::from_secs(5)), None);
        quote_cache_put("ZZN", t0, None);
        assert_ne!(quote_key("ASX:BHP"), quote_key("NYSE:BHP"), "one key per market");
        assert_eq!(quote_key("ASX:BHP"), quote_key("BHP.AX"));
        assert_eq!(quote_cache_get("ZZN", t0), Some(None), "no quote is cached too");
    }

    #[test]
    fn a_partly_sent_close_keeps_every_id_that_may_be_live() {
        // The backstop went out, the close never did: the stop is tracked, the close is not.
        let p = super::partial_placed(21, Some(20), &[20], "connection lost");
        assert_eq!((p.parent, p.stop), (0, Some(20)));
        assert!(p.status.unwrap_err().starts_with(super::NO_ANSWER));
        // Both may be out: both tracked.
        let p = super::partial_placed(21, Some(20), &[20, 21], "x");
        assert_eq!((p.parent, p.stop), (21, Some(20)));
    }

    #[test]
    fn asx_orders_are_smart_routed_on_the_asx_in_aud() {
        let c = format!("{:?}", super::asx_contract("NAB"));
        assert!(c.contains("\"SMART\""), "{c}");
        assert!(c.contains("\"ASX\"") && c.contains("\"AUD\""), "{c}");
        assert!(c.contains("\"NAB\""), "{c}");
    }
}

#[cfg(test)]
mod live_bars {
    /// `cargo test --lib live_bars -- --ignored --nocapture` (client id 91, read only).
    #[tokio::test]
    #[ignore]
    async fn asx_bars_from_ib_gateway() {
        let mut cfg = crate::config::Config::load(None).map(|(c, _)| c).unwrap_or_default().ibkr;
        cfg.tws_client_id = 91;
        let tws = super::Tws::connect(&cfg).await.expect("connect");
        let t0 = std::time::Instant::now();
        let syms = ["CBA.AX", "BHP.AX", "NAB.AX", "CSL.AX", "MQG.AX"];
        let rs = futures::future::join_all(syms.iter().map(|s| tws.bars_5m(s, 1))).await;
        println!("5 in parallel, 1 day: {:?}", t0.elapsed());
        for (s, r) in syms.iter().zip(rs) {
            match r { Ok(b) => println!("{s}: {} bars, last starts {} min ago", b.len(), (chrono::Utc::now().timestamp() - b.last().unwrap().t) / 60), Err(e) => println!("{s}: ERROR {e:#}") }
        }
    }
}
