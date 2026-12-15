//! Interactive Brokers Client Portal Web API (the "IBKR Gateway" / clientportal.gw).
//!
//! You run the gateway yourself and log in to it in your browser (https://localhost:5000).
//! tvscan never stores your IBKR password and only sends an order when you confirm it in the app.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IbkrCfg {
    /// "tws" = IB Gateway / Trader Workstation socket API (recommended),
    /// "web" = Client Portal Gateway REST API.
    pub mode: String,
    /// Client Portal Gateway base URL ("web" mode)
    pub url: String,
    /// Preferred account id (empty = first account)
    pub account: String,
    /// IB Gateway / TWS API host and port ("tws" mode). IB Gateway: 4001 live, 4002 paper.
    /// TWS: 7496 live, 7497 paper.
    pub tws_host: String,
    pub tws_port: u16,
    /// API client id. Must differ from any other program connected to the same gateway.
    pub tws_client_id: i32,
}

impl Default for IbkrCfg {
    fn default() -> Self {
        Self {
            mode: "tws".into(),
            url: "https://localhost:5000/v1/api".into(),
            account: String::new(),
            tws_host: "127.0.0.1".into(),
            tws_port: 4002,
            tws_client_id: 77,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub authenticated: bool,
    pub connected: bool,
    pub competing: bool,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderType {
    Market,
    Limit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub symbol: String,
    pub side: Side,
    pub quantity: f64,
    pub order_type: OrderType,
    pub limit_price: Option<f64>,
    /// Bracket: protective stop (child order)
    pub stop_loss: Option<f64>,
    /// Bracket: profit target (child order)
    pub take_profit: Option<f64>,
    pub tif: String,
    /// Also fill in pre-market and after-hours (US 4:00–9:30 and 16:00–20:00 ET). Limit orders only.
    #[serde(default)]
    pub outside_rth: bool,
}

impl Ticket {
    pub fn validate(&self) -> Result<()> {
        if self.symbol.trim().is_empty() {
            bail!("enter a symbol");
        }
        if !(self.quantity > 0.0) || self.quantity.fract() != 0.0 {
            bail!("quantity must be a whole number above 0");
        }
        if self.order_type == OrderType::Limit && !self.limit_price.map(|p| p > 0.0).unwrap_or(false) {
            bail!("limit order needs a limit price");
        }
        let ref_px = self.limit_price;
        if let (Some(sl), Some(px)) = (self.stop_loss, ref_px) {
            if (self.side == Side::Buy && sl >= px) || (self.side == Side::Sell && sl <= px) {
                bail!("stop loss is on the wrong side of the entry price");
            }
        }
        if let (Some(tp), Some(px)) = (self.take_profit, ref_px) {
            if (self.side == Side::Buy && tp <= px) || (self.side == Side::Sell && tp >= px) {
                bail!("take profit is on the wrong side of the entry price");
            }
        }
        Ok(())
    }

    /// Plain-English description shown before you confirm.
    pub fn describe(&self) -> String {
        let side = if self.side == Side::Buy { "BUY" } else { "SELL" };
        let px = match self.order_type {
            OrderType::Market => "at MARKET".to_string(),
            OrderType::Limit => format!("LIMIT {:.2}", self.limit_price.unwrap_or(0.0)),
        };
        let mut s = format!("{side} {} {} {px} ({})", self.quantity, self.symbol.to_uppercase(), self.tif);
        if let Some(sl) = self.stop_loss {
            s.push_str(&format!(", stop loss {sl:.2}"));
        }
        if let Some(tp) = self.take_profit {
            s.push_str(&format!(", take profit {tp:.2}"));
        }
        if let (Some(sl), Some(px)) = (self.stop_loss, self.limit_price) {
            s.push_str(&format!(". Max loss at stop ≈ ${:.2}", (px - sl).abs() * self.quantity * crate::futures::mult(&self.symbol)));
        }
        s
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Outcome {
    /// IBKR wants an explicit yes to warnings (reply id + messages).
    NeedsConfirm { reply_id: String, messages: Vec<String> },
    Placed { order_id: String, status: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Position {
    pub symbol: String,
    pub quantity: f64,
    pub avg_cost: f64,
    pub market_price: f64,
    pub market_value: f64,
    pub unrealized_pnl: f64,
}

/// One execution (fill) reported by the broker.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Fill {
    pub symbol: String,
    /// true for a buy, false for a sell.
    pub bought: bool,
    pub shares: f64,
    /// Fill price, before commission.
    pub price: f64,
    /// IBKR execution id. A correction keeps the id up to its last "." and raises the part
    /// after it ("….01" is corrected by "….02").
    pub exec_id: String,
    /// The API order id and client id of the order that filled (0 for orders placed outside
    /// the API). Order ids are per client: compare both.
    #[serde(default)]
    pub order_id: i32,
    #[serde(default)]
    pub client_id: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LiveOrder {
    pub order_id: String,
    pub symbol: String,
    pub side: String,
    pub quantity: f64,
    pub order_type: String,
    pub price: String,
    pub status: String,
}

pub struct Ibkr {
    base: String,
    http: reqwest::Client,
}

pub fn is_paper(account: &str) -> bool {
    account.to_ascii_uppercase().starts_with("DU")
}

impl Ibkr {
    pub fn new(cfg: &IbkrCfg) -> Result<Self> {
        let base = cfg.url.trim_end_matches('/').to_string();
        let local = base.contains("://localhost") || base.contains("://127.0.0.1");
        // The gateway uses a self-signed certificate; accept it only for a gateway on this computer.
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(local)
            .timeout(std::time::Duration::from_secs(20))
            // Fail fast when something else holds the port (AirPlay accepts but never finishes TLS).
            .connect_timeout(std::time::Duration::from_secs(5))
            .user_agent("tvscan")
            .build()?;
        Ok(Self { base, http })
    }

    async fn get(&self, path: &str) -> Result<Value> {
        let r = self.http.get(format!("{}{path}", self.base)).send().await.with_context(|| {
            format!("cannot reach the IBKR gateway at {}. Is it running and are you logged in?{}", self.base, self.port_hint())
        })?;
        let st = r.status();
        if r.headers().get("server").and_then(|v| v.to_str().ok()).map(|s| s.contains("AirTunes")).unwrap_or(false) {
            bail!("{} is macOS AirPlay Receiver, not the IBKR gateway.{}", self.base, self.port_hint());
        }
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !st.is_success() {
            bail!("IBKR {path}: {st} {}", v["error"].as_str().unwrap_or(""));
        }
        Ok(v)
    }

    /// macOS AirPlay Receiver listens on port 5000, the Client Portal Gateway's default.
    fn port_hint(&self) -> &'static str {
        if self.base.contains(":5000") {
            " Note: on macOS, AirPlay Receiver uses port 5000. Either turn it off (System Settings > General > AirDrop & Handoff > AirPlay Receiver) \
             or run the gateway on another port (listenPort in root/conf.yaml, e.g. 5055) and change the URL here to https://localhost:5055/v1/api."
        } else {
            ""
        }
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("cannot reach the IBKR gateway at {}. Is it running and are you logged in?{}", self.base, self.port_hint()))?;
        let st = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !st.is_success() {
            bail!("IBKR {path}: {st} {}", v["error"].as_str().unwrap_or(&v.to_string()));
        }
        Ok(v)
    }

    pub async fn status(&self) -> Result<Status> {
        let v = self.post("/iserver/auth/status", json!({})).await?;
        Ok(Status {
            authenticated: v["authenticated"].as_bool().unwrap_or(false),
            connected: v["connected"].as_bool().unwrap_or(false),
            competing: v["competing"].as_bool().unwrap_or(false),
            message: v["message"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// Keep the session alive (call every minute or so).
    pub async fn tickle(&self) -> Result<()> {
        self.post("/tickle", json!({})).await.map(|_| ())
    }

    pub async fn accounts(&self) -> Result<Vec<String>> {
        let v = self.get("/iserver/accounts").await?;
        Ok(v["accounts"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect())
    }

    /// Stock contract id for a ticker: the US listing, or the ASX listing for "ASX:BHP" / "BHP.AX".
    pub async fn conid(&self, symbol: &str) -> Result<i64> {
        let asx = crate::market::Market::of(symbol) == crate::market::Market::Asx;
        let sym = crate::scanner::bare(symbol).trim_end_matches(".AX").to_string();
        let v = self.get(&format!("/iserver/secdef/search?symbol={sym}&secType=STK")).await?;
        let list = v.as_array().cloned().unwrap_or_default();
        let us = ["NASDAQ", "NYSE", "ARCA", "AMEX", "BATS"];
        let on = |c: &Value, exs: &[&str]| c["symbol"].as_str() == Some(sym.as_str()) && exs.iter().any(|e| c["description"].as_str().unwrap_or("").contains(e));
        // ASX stocks must resolve to the ASX listing; no fallback to another market.
        let pick = if asx {
            list.iter().find(|c| on(c, &["ASX"])).context("ASX listing not found at IBKR")?
        } else {
            list.iter().find(|c| on(c, &us)).or_else(|| list.first()).context("symbol not found at IBKR")?
        };
        pick["conid"]
            .as_i64()
            .or_else(|| pick["conid"].as_str().and_then(|s| s.parse().ok()))
            .context("IBKR returned no contract id")
    }

    pub async fn place(&self, account: &str, t: &Ticket) -> Result<Outcome> {
        if crate::futures::is_future(&t.symbol) {
            anyhow::bail!("{} can't trade futures in tvscan: connect IB Gateway or TWS for futures", "The IBKR Client Portal link");
        }
        t.validate()?;
        let conid = self.conid(&t.symbol).await?;
        let side = if t.side == Side::Buy { "BUY" } else { "SELL" };
        let exit = if t.side == Side::Buy { "SELL" } else { "BUY" };
        let parent_id = format!("tvscan-{}", chrono::Utc::now().timestamp_millis());
        let mut parent = json!({
            "conid": conid, "side": side, "quantity": t.quantity, "tif": t.tif,
            "orderType": if t.order_type == OrderType::Market { "MKT" } else { "LMT" },
            "cOID": parent_id,
        });
        if t.order_type == OrderType::Limit {
            parent["price"] = json!(t.limit_price);
        }
        let mut orders = vec![parent];
        if let Some(sl) = t.stop_loss {
            orders.push(json!({ "conid": conid, "side": exit, "quantity": t.quantity, "tif": "GTC",
                                "orderType": "STP", "price": sl, "parentId": parent_id }));
        }
        if let Some(tp) = t.take_profit {
            orders.push(json!({ "conid": conid, "side": exit, "quantity": t.quantity, "tif": "GTC",
                                "orderType": "LMT", "price": tp, "parentId": parent_id }));
        }
        let v = self.post(&format!("/iserver/account/{account}/orders"), json!({ "orders": orders })).await?;
        parse_outcome(v)
    }

    /// Answer "yes" to IBKR's order warnings (only after the user agreed in the app).
    pub async fn confirm(&self, reply_id: &str) -> Result<Outcome> {
        let v = self.post(&format!("/iserver/reply/{reply_id}"), json!({ "confirmed": true })).await?;
        parse_outcome(v)
    }

    pub async fn positions(&self, account: &str) -> Result<Vec<Position>> {
        let v = self.get(&format!("/portfolio/{account}/positions/0")).await?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .map(|p| Position {
                symbol: p["contractDesc"].as_str().or(p["ticker"].as_str()).unwrap_or_default().to_string(),
                quantity: p["position"].as_f64().unwrap_or(0.0),
                avg_cost: p["avgCost"].as_f64().unwrap_or(0.0),
                market_price: p["mktPrice"].as_f64().unwrap_or(0.0),
                market_value: p["mktValue"].as_f64().unwrap_or(0.0),
                unrealized_pnl: p["unrealizedPnl"].as_f64().unwrap_or(0.0),
            })
            .collect())
    }

    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
        let v = self.get("/iserver/account/orders").await?;
        Ok(v["orders"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| LiveOrder {
                order_id: o["orderId"].to_string().trim_matches('"').to_string(),
                symbol: o["ticker"].as_str().unwrap_or_default().to_string(),
                side: o["side"].as_str().unwrap_or_default().to_string(),
                quantity: o["totalSize"].as_f64().or(o["remainingQuantity"].as_f64()).unwrap_or(0.0),
                order_type: o["orderType"].as_str().unwrap_or_default().to_string(),
                price: o["price"].to_string().trim_matches('"').to_string(),
                status: o["status"].as_str().unwrap_or_default().to_string(),
            })
            .collect())
    }

    pub async fn cancel(&self, account: &str, order_id: &str) -> Result<()> {
        let r = self
            .http
            .delete(format!("{}/iserver/account/{account}/order/{order_id}", self.base))
            .send()
            .await?;
        if !r.status().is_success() {
            bail!("cancel failed: {}", r.status());
        }
        Ok(())
    }
}

fn parse_outcome(v: Value) -> Result<Outcome> {
    let first = v.as_array().and_then(|a| a.first()).cloned().unwrap_or(v.clone());
    if let Some(e) = first["error"].as_str() {
        bail!("IBKR rejected the order: {e}");
    }
    if let (Some(id), Some(msgs)) = (first["id"].as_str(), first["message"].as_array()) {
        return Ok(Outcome::NeedsConfirm {
            reply_id: id.to_string(),
            messages: msgs.iter().filter_map(|m| m.as_str().map(String::from)).collect(),
        });
    }
    if let Some(oid) = first.get("order_id").or(first.get("orderId")) {
        return Ok(Outcome::Placed {
            order_id: oid.to_string().trim_matches('"').to_string(),
            status: first["order_status"].as_str().unwrap_or("submitted").to_string(),
        });
    }
    bail!("unexpected IBKR response: {v}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn outcomes() {
        let v = json!([{"id": "abc", "message": ["Are you sure?"]}]);
        assert!(matches!(parse_outcome(v).unwrap(), Outcome::NeedsConfirm { .. }));
        let v = json!([{"order_id": "123", "order_status": "PreSubmitted"}]);
        assert!(matches!(parse_outcome(v).unwrap(), Outcome::Placed { .. }));
        let t = Ticket { symbol: "AAPL".into(), side: Side::Buy, quantity: 10.0, order_type: OrderType::Limit,
                         limit_price: Some(100.0), stop_loss: Some(105.0), take_profit: None, tif: "DAY".into(), outside_rth: false };
        assert!(t.validate().is_err());
        assert!(is_paper("DU123456") && !is_paper("U123456"));
    }
}
