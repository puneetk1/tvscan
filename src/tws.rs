//! Interactive Brokers through IB Gateway or Trader Workstation (the socket "TWS API").
//!
//! You run IB Gateway (or TWS) yourself and log in there; tvscan connects to its API port
//! on this Mac (127.0.0.1). It never sees your IBKR password and only sends an order when
//! you confirm it in the app.

use crate::ibkr::{IbkrCfg, LiveOrder, OrderType as TicketType, Outcome, Position, Side, Status, Ticket};
use anyhow::{bail, Context, Result};
use ibapi::accounts::PositionUpdate;
use ibapi::contracts::Contract;
use ibapi::orders::{Action, Order, OrderOutcome, OrderType, Orders, TimeInForce};
use ibapi::Client;
use ibapi::subscriptions::SubscriptionItemStreamExt;
use futures::StreamExt;
use std::collections::HashMap;
use std::time::Duration;

pub struct Tws {
    client: Client,
    pub addr: String,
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
                Ok(Some(Ok(PositionUpdate::End))) | Ok(None) | Err(_) => break,
                Ok(Some(Err(e))) => return Err(e.into()),
            }
        }
        Ok(out)
    }

    /// Open orders from every client connected to this gateway.
    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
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
                Ok(None) | Err(_) => break,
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
        t.validate()?;
        // ASX stocks: SMART routing (IB Gateway rejects direct-routed orders by default, error
        // 10311), pinned to the ASX listing in AUD so IBKR never picks a US namesake.
        let sym = crate::scanner::bare(&t.symbol).trim_end_matches(".AX").to_string();
        let contract = match crate::market::Market::of(&t.symbol) {
            crate::market::Market::Asx => asx_contract(&sym),
            crate::market::Market::Us => Contract::stock(sym.as_str()).build(),
        };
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
            outside_rth: t.outside_rth,
            ..Default::default()
        };
        let mut orders = vec![parent];
        let children: Vec<(OrderType, f64)> = [t.stop_loss.map(|p| (OrderType::Stop, p)), t.take_profit.map(|p| (OrderType::Limit, p))]
            .into_iter()
            .flatten()
            .collect();
        let n = children.len();
        for (k, (kind, px)) in children.into_iter().enumerate() {
            let stop = kind == OrderType::Stop;
            orders.push(Order {
                order_id: self.client.next_order_id(),
                parent_id,
                action: exit,
                total_quantity: t.quantity,
                order_type: Some(kind),
                limit_price: if stop { None } else { Some(px) },
                aux_price: if stop { Some(px) } else { None },
                tif: TimeInForce::GoodTillCanceled,
                account: account.to_string(),
                // The last child transmits the whole bracket.
                transmit: k + 1 == n,
                ..Default::default()
            });
        }
        self.client.submit_orders(orders.iter().map(|o| (o.order_id, &contract, o))).await?;
        // Wait briefly for IBKR to accept or reject the entry order.
        match self.client.wait_for_fill(parent_id, Duration::from_secs(4)).await? {
            OrderOutcome::Rejected(notice) => {
                let msg = notice.to_string();
                let hint = if msg.to_lowercase().contains("read-only") || msg.contains("321") {
                    " IB Gateway's API is read-only: untick \"Read-Only API\" in Configure > Settings > API > Settings to allow orders."
                } else {
                    ""
                };
                bail!("IBKR rejected the order: {msg}.{hint}")
            }
            OrderOutcome::PendingCreation(notice) => Ok(Outcome::Placed { order_id: parent_id.to_string(), status: format!("pending: {notice}") }),
            OrderOutcome::Filled(s) => Ok(Outcome::Placed { order_id: parent_id.to_string(), status: format!("filled {} @ {:.2}", s.filled, s.average_fill_price.unwrap_or(0.0)) }),
            OrderOutcome::Ended(s) => bail!("IBKR ended the order without filling it: {}", s.status),
            OrderOutcome::TimedOut(Some(s)) => Ok(Outcome::Placed { order_id: parent_id.to_string(), status: format!("{}", s.status) }),
            OrderOutcome::TimedOut(None) => Ok(Outcome::Placed { order_id: parent_id.to_string(), status: "sent (no status yet, check Open orders)".into() }),
        }
    }

    pub async fn cancel(&self, order_id: &str) -> Result<()> {
        let id: i32 = order_id.parse().context("bad order id")?;
        let _ = self.client.cancel_order(id).await?;
        Ok(())
    }
}

/// An ASX stock for orders: SMART-routed, primary listing ASX, in AUD.
fn asx_contract(sym: &str) -> Contract {
    Contract::stock(sym).on_exchange("SMART").primary("ASX").in_currency("AUD").build()
}

#[cfg(test)]
mod tests {
    #[test]
    fn asx_orders_are_smart_routed_on_the_asx_in_aud() {
        let c = format!("{:?}", super::asx_contract("NAB"));
        assert!(c.contains("\"SMART\""), "{c}");
        assert!(c.contains("\"ASX\"") && c.contains("\"AUD\""), "{c}");
        assert!(c.contains("\"NAB\""), "{c}");
    }
}
