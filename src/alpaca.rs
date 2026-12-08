//! Alpaca (https://alpaca.markets) trading through its REST API.
//!
//! Paper trading by default. You create API keys in your Alpaca dashboard and paste them into
//! the Trade tab, where they are kept in the macOS Keychain. tvscan reads the account,
//! positions and open orders, and sends an order only after you review and confirm it in the
//! app, the same as for Interactive Brokers.

use crate::ibkr::{LiveOrder, OrderType, Outcome, Position, Side, Ticket};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

const PAPER_URL: &str = "https://paper-api.alpaca.markets";
const LIVE_URL: &str = "https://api.alpaca.markets";
const KEYCHAIN_SERVICE: &str = "tvscan";

fn kc_user(paper: bool, what: &str) -> String {
    format!("alpaca-{}-{what}", if paper { "paper" } else { "live" })
}

/// (key id, secret) for paper or live, from the Keychain or ALPACA_KEY_ID / ALPACA_SECRET_KEY.
pub fn keys(paper: bool) -> Option<(String, String)> {
    let env = (std::env::var("ALPACA_KEY_ID").ok(), std::env::var("ALPACA_SECRET_KEY").ok());
    if let (Some(k), Some(s)) = env {
        if !k.is_empty() && !s.is_empty() {
            return Some((k, s));
        }
    }
    let get = |w: &str| keyring::Entry::new(KEYCHAIN_SERVICE, &kc_user(paper, w)).ok()?.get_password().ok().filter(|s| !s.is_empty());
    Some((get("key-id")?, get("secret")?))
}

pub fn save_keys(paper: bool, key_id: &str, secret: &str) -> Result<()> {
    for (w, v) in [("key-id", key_id), ("secret", secret)] {
        let e = keyring::Entry::new(KEYCHAIN_SERVICE, &kc_user(paper, w))?;
        if v.trim().is_empty() {
            let _ = e.delete_credential();
        } else {
            e.set_password(v.trim())?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct Account {
    pub number: String,
    pub status: String,
    pub equity: f64,
    pub buying_power: f64,
    pub cash: f64,
}

#[derive(Clone)]
pub struct Alpaca {
    http: reqwest::Client,
    base: &'static str,
    key: String,
    secret: String,
    pub paper: bool,
}

fn f(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

impl Alpaca {
    pub fn new(http: reqwest::Client, paper: bool) -> Option<Self> {
        let (key, secret) = keys(paper)?;
        Some(Self { http, base: if paper { PAPER_URL } else { LIVE_URL }, key, secret, paper })
    }

    async fn req(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut r = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("APCA-API-KEY-ID", &self.key)
            .header("APCA-API-SECRET-KEY", &self.secret);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.context("could not reach Alpaca")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            bail!("Alpaca did not accept the API keys ({})", if self.paper { "paper" } else { "live" });
        }
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["message"].as_str().map(str::to_string)).unwrap_or(text);
            bail!("Alpaca {}: {}", status.as_u16(), msg.chars().take(300).collect::<String>());
        }
        Ok(if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text).context("bad Alpaca response")? })
    }

    pub async fn account(&self) -> Result<Account> {
        let v = self.req(reqwest::Method::GET, "/v2/account", None).await?;
        Ok(Account {
            number: v["account_number"].as_str().unwrap_or("").to_string(),
            status: v["status"].as_str().unwrap_or("").to_string(),
            equity: f(&v["equity"]),
            buying_power: f(&v["buying_power"]),
            cash: f(&v["cash"]),
        })
    }

    pub async fn positions(&self) -> Result<Vec<Position>> {
        let v = self.req(reqwest::Method::GET, "/v2/positions", None).await?;
        Ok(v.as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|p| Position {
                symbol: p["symbol"].as_str().unwrap_or("").to_string(),
                quantity: f(&p["qty"]),
                avg_cost: f(&p["avg_entry_price"]),
                market_price: f(&p["current_price"]),
                market_value: f(&p["market_value"]),
                unrealized_pnl: f(&p["unrealized_pl"]),
            })
            .collect())
    }

    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
        let v = self.req(reqwest::Method::GET, "/v2/orders?status=open&nested=true&limit=100", None).await?;
        let mut out = vec![];
        let mut push = |o: &Value| {
            let px = [("limit_price", "limit"), ("stop_price", "stop")]
                .iter()
                .filter_map(|(k, l)| o[*k].as_str().map(|p| format!("{l} {p}")))
                .collect::<Vec<_>>()
                .join(" ");
            out.push(LiveOrder {
                order_id: o["id"].as_str().unwrap_or("").to_string(),
                symbol: o["symbol"].as_str().unwrap_or("").to_string(),
                side: o["side"].as_str().unwrap_or("").to_uppercase(),
                quantity: f(&o["qty"]),
                order_type: o["type"].as_str().unwrap_or("").to_string(),
                price: px,
                status: o["status"].as_str().unwrap_or("").to_string(),
            });
        };
        for o in v.as_array().cloned().unwrap_or_default() {
            push(&o);
            for leg in o["legs"].as_array().cloned().unwrap_or_default() {
                push(&leg);
            }
        }
        Ok(out)
    }

    /// The JSON body Alpaca expects for this ticket (bracket when both stop and target are set,
    /// one-triggers-other when only one is).
    pub fn order_body(t: &Ticket) -> Value {
        let mut b = json!({
            "symbol": crate::scanner::bare(&t.symbol),
            "qty": format!("{}", t.quantity as u64),
            "side": if t.side == Side::Buy { "buy" } else { "sell" },
            "type": if t.order_type == OrderType::Limit { "limit" } else { "market" },
            "time_in_force": t.tif.to_lowercase(),
        });
        if t.order_type == OrderType::Limit {
            b["limit_price"] = json!(format!("{:.2}", t.limit_price.unwrap_or(0.0)));
        }
        if t.outside_rth {
            // Alpaca: extended hours needs a simple DAY limit order (no bracket legs).
            b["extended_hours"] = json!(true);
            b["time_in_force"] = json!("day");
        }
        match (t.stop_loss, t.take_profit) {
            (Some(sl), Some(tp)) => {
                b["order_class"] = json!("bracket");
                b["stop_loss"] = json!({ "stop_price": format!("{sl:.2}") });
                b["take_profit"] = json!({ "limit_price": format!("{tp:.2}") });
            }
            (Some(sl), None) => {
                b["order_class"] = json!("oto");
                b["stop_loss"] = json!({ "stop_price": format!("{sl:.2}") });
            }
            (None, Some(tp)) => {
                b["order_class"] = json!("oto");
                b["take_profit"] = json!({ "limit_price": format!("{tp:.2}") });
            }
            _ => {}
        }
        b
    }

    pub async fn place(&self, t: &Ticket) -> Result<Outcome> {
        t.validate()?;
        if crate::market::Market::of(&t.symbol) != crate::market::Market::Us {
            anyhow::bail!("Alpaca trades US stocks only: place ASX orders through Interactive Brokers or your own broker");
        }
        let v = self.req(reqwest::Method::POST, "/v2/orders", Some(Self::order_body(t))).await?;
        Ok(Outcome::Placed { order_id: v["id"].as_str().unwrap_or("").to_string(), status: v["status"].as_str().unwrap_or("submitted").to_string() })
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        self.req(reqwest::Method::DELETE, &format!("/v2/orders/{id}"), None).await?;
        Ok(())
    }
}

/// Brokers without an API connection here: tvscan builds and checks the order, you copy it
/// into the broker's own app or website.
pub const OTHER_BROKERS: &[(&str, &str)] = &[
    ("Charles Schwab / thinkorswim", "https://client.schwab.com/app/trade/tom/"),
    ("Fidelity", "https://digital.fidelity.com/ftgw/digital/trade-equity"),
    ("E*TRADE", "https://us.etrade.com/etx/hw/v2/accountshome"),
    ("Robinhood", "https://robinhood.com/"),
    ("Webull", "https://app.webull.com/trade"),
    ("moomoo", "https://www.moomoo.com/"),
    ("tastytrade", "https://trade.tastytrade.com/"),
    ("Tradier", "https://dash.tradier.com/"),
    ("Firstrade", "https://invest.firstrade.com/"),
    ("Other", ""),
];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bracket_body() {
        let t = Ticket { symbol: "NASDAQ:NVDA".into(), side: Side::Buy, quantity: 10.0, order_type: OrderType::Limit, limit_price: Some(100.0), stop_loss: Some(95.0), take_profit: Some(110.0), tif: "DAY".into(), outside_rth: false };
        let b = Alpaca::order_body(&t);
        assert_eq!(b["symbol"], "NVDA");
        assert_eq!(b["order_class"], "bracket");
        assert_eq!(b["stop_loss"]["stop_price"], "95.00");
        assert_eq!(b["time_in_force"], "day");
        assert_eq!(b["qty"], "10");
    }
}
