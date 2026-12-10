//! moomoo through its OpenAPI REST interface (https://open.moomoo.com/api).
//!
//! You sign in once in your browser on moomoo's own page and pick which accounts tvscan may
//! use (tvscan never sees your password). tvscan keeps the tokens in the system keychain and
//! refreshes them; the sign-in lasts about two weeks.
//!
//! Live and paper accounts are two separate moomoo APIs, both handled here. moomoo's API
//! cannot attach a stop-loss or take-profit to an order, so orders go out as plain entries:
//! the auto-trader then watches the stop itself (as it does after hours), and for manual
//! orders you set the stop in the moomoo app.

use crate::ibkr::{LiveOrder, OrderType, Outcome, Position, Side, Ticket};
use crate::oauth::{self, Tokens};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const BASE: &str = "https://webapi.moomoo.com";
pub const REDIRECT: &str = "http://localhost:60355/callback";
const WHO: &str = "moomoo";

/// "NASDAQ:AAPL" → "US.AAPL"; "ASX:BHP" → "AU.BHP".
pub fn code(sym: &str) -> String {
    let bare = crate::scanner::bare(sym).trim_end_matches(".AX").to_string();
    match crate::market::Market::of(sym) {
        crate::market::Market::Asx => format!("AU.{bare}"),
        crate::market::Market::Us => format!("US.{}", bare.replace('-', ".")),
    }
}

/// "US.AAPL" → "AAPL"; "AU.BHP" → "ASX:BHP".
fn from_code(c: &str) -> String {
    match c.split_once('.') {
        Some(("AU", b)) => format!("ASX:{b}"),
        Some((_, b)) => b.to_string(),
        None => c.to_string(),
    }
}

fn num(v: &Value) -> f64 {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0.0)
}

fn id_str(v: &Value) -> String {
    v.as_str().map(String::from).or_else(|| v.as_u64().map(|x| x.to_string())).or_else(|| v.as_i64().map(|x| x.to_string())).unwrap_or_default()
}

/// Sign in: register tvscan as an app with moomoo (once), open moomoo's consent page in the
/// browser, wait for the reply and keep the tokens.
pub async fn sign_in(http: &reqwest::Client) -> Result<()> {
    let client = match Tokens::load(WHO).map(|t| t.client).filter(|c| !c.is_empty()) {
        Some(c) => c,
        None => {
            let r: Value = http
                .post(format!("{BASE}/oauth2/register"))
                .json(&json!({
                    "redirect_uris": [REDIRECT],
                    "token_endpoint_auth_method": "none",
                    "grant_types": ["authorization_code", "refresh_token"],
                    "response_types": ["code"],
                    "client_name": "tvscan",
                }))
                .send()
                .await
                .context("could not reach moomoo")?
                .json()
                .await
                .context("bad reply from moomoo app registration")?;
            r["client_id"].as_str().map(String::from).context(format!("moomoo did not register the app: {r}"))?
        }
    };
    let (verifier, challenge) = oauth::pkce();
    let state = oauth::random_state();
    let url = format!(
        "{BASE}/oauth2/authorize/confirm?client_id={}&code_challenge={challenge}&code_challenge_method=S256&redirect_uri={}&response_type=code&state={state}",
        oauth::url_encode(&client),
        oauth::url_encode(REDIRECT)
    );
    let code = oauth::wait_for_code(&url, REDIRECT, &state).await?;
    let v: Value = http
        .post(format!("{BASE}/oauth2/token"))
        .form(&[("grant_type", "authorization_code"), ("code", &code), ("client_id", &client), ("redirect_uri", REDIRECT), ("code_verifier", &verifier)])
        .send()
        .await?
        .json()
        .await
        .context("bad token reply from moomoo")?;
    let mut t = Tokens::from_json(&v, "").with_context(|| format!("moomoo sign-in failed: {v}"))?;
    t.client = client;
    t.save(WHO)
}

pub fn signed_in() -> bool {
    Tokens::load(WHO).map(|t| !t.refresh.is_empty() || t.fresh()).unwrap_or(false)
}

pub fn sign_out() {
    Tokens::forget(WHO);
}

#[derive(Clone)]
pub struct Moomoo {
    http: reqwest::Client,
    pub paper: bool,
    tokens: Arc<Mutex<Tokens>>,
    /// The account orders go to (chosen on first use).
    acc: Arc<Mutex<Option<(String, String)>>>,
}

impl Moomoo {
    pub fn new(http: reqwest::Client, paper: bool) -> Result<Self, String> {
        let t = Tokens::load(WHO).filter(|t| !t.access.is_empty()).ok_or("Sign in to moomoo first (button above).")?;
        Ok(Moomoo { http, paper, tokens: Arc::new(Mutex::new(t)), acc: Arc::new(Mutex::new(None)) })
    }

    async fn token(&self) -> Result<String> {
        let t = self.tokens.lock().unwrap().clone();
        if t.fresh() {
            return Ok(t.access);
        }
        if t.refresh.is_empty() {
            bail!("moomoo sign-in expired: sign in again");
        }
        let v: Value = self
            .http
            .post(format!("{BASE}/oauth2/token"))
            .form(&[("grant_type", "refresh_token"), ("refresh_token", &t.refresh), ("client_id", &t.client)])
            .send()
            .await?
            .json()
            .await?;
        let mut n = Tokens::from_json(&v, &t.refresh).context("moomoo sign-in expired: sign in again")?;
        n.client = t.client.clone();
        let _ = n.save(WHO);
        *self.tokens.lock().unwrap() = n.clone();
        Ok(n.access)
    }

    /// GET/POST/DELETE and unwrap the envelope (live: {s,d}; paper: {ret_code,data}).
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let tok = self.token().await?;
        let mut rq = self.http.request(method, format!("{BASE}{path}")).bearer_auth(tok).timeout(std::time::Duration::from_secs(15));
        if let Some(b) = body {
            rq = rq.json(&b);
        }
        let r = rq.send().await.context("moomoo request failed")?;
        let status = r.status();
        let v: Value = r.json().await.with_context(|| format!("bad moomoo reply (HTTP {status})"))?;
        if let Some(s) = v["s"].as_str() {
            if s == "ok" {
                return Ok(v["d"].clone());
            }
            if v["need_order_confirm"].as_bool() == Some(true) {
                // Surface the broker's own question: the user answers it in moomoo.
                bail!("moomoo asks you to confirm this order in the moomoo app: {}", v["errmsg"].as_str().unwrap_or(""));
            }
            bail!("moomoo: {} ({})", v["errmsg"].as_str().unwrap_or("error"), v["errcode"]);
        }
        if let Some(rc) = v["ret_code"].as_i64() {
            if rc == 0 {
                return Ok(v["data"].clone());
            }
            bail!("moomoo: {} ({rc})", v["ret_msg"].as_str().unwrap_or("error"));
        }
        if let Some(c) = v["code"].as_i64() {
            bail!("moomoo sign-in rejected ({c}): sign in again");
        }
        bail!("moomoo: unexpected reply (HTTP {status})")
    }

    /// (account id, description) of the account to trade.
    pub async fn account(&self) -> Result<(String, String)> {
        if let Some(a) = self.acc.lock().unwrap().clone() {
            return Ok(a);
        }
        let a = if self.paper {
            let d = self.call(reqwest::Method::GET, "/api/v1.0/sim-trade/accounts", None).await?;
            let accts = d["accounts"].as_array().cloned().unwrap_or_default();
            let a = accts.iter().find(|a| a["market_id"].as_i64() == Some(100)).or(accts.first()).context("no moomoo paper account found")?;
            (id_str(&a["account_id"]), format!("paper {}", a["account_title"].as_str().unwrap_or("US")))
        } else {
            let d = self.call(reqwest::Method::GET, "/api/v1.0/accounts/authorized_trd_accs", None).await?;
            let accts = d["accounts"].as_array().cloned().unwrap_or_default();
            // Prefer one that can trade US (2) or AU (8) shares.
            let ok = |a: &&Value| a["enable_market"].as_array().map(|m| m.iter().any(|x| matches!(x.as_u64(), Some(2) | Some(8)))).unwrap_or(false);
            let a = accts.iter().find(ok).or(accts.first()).context("no moomoo account was authorised: sign in again and tick your account")?;
            let mk: Vec<&str> = a["enable_market"].as_array().map(|m| m.iter().filter_map(|x| match x.as_u64() { Some(2) => Some("US"), Some(8) => Some("AU"), _ => None }).collect()).unwrap_or_default();
            (id_str(&a["account_id"]), format!("LIVE {} {} ({})", a["security_firm"].as_str().unwrap_or(""), a["acc_type"].as_str().unwrap_or(""), mk.join("+")))
        };
        *self.acc.lock().unwrap() = Some(a.clone());
        Ok(a)
    }

    pub async fn summary(&self) -> Result<String> {
        let (id, desc) = self.account().await?;
        Ok(format!("moomoo {desc} account {id}"))
    }

    pub async fn positions(&self) -> Result<Vec<Position>> {
        let (id, _) = self.account().await?;
        if self.paper {
            let d = self.call(reqwest::Method::GET, &format!("/api/v1.0/sim-trade/{id}/positions?market=100"), None).await?;
            return Ok(d["positions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|p| Position { symbol: from_code(p["symbol"].as_str().unwrap_or("")), quantity: num(&p["qty"]), avg_cost: num(&p["cost_price"]), market_price: num(&p["cur_price"]), market_value: num(&p["mv"]), unrealized_pnl: num(&p["profit"]) })
                .collect());
        }
        let d = self.call(reqwest::Method::GET, &format!("/api/v1.0/accounts/{id}/positions"), None).await?;
        Ok(d.as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|p| {
                let q = num(&p["qty"]) * if p["position_side"].as_str() == Some("SHORT") { -1.0 } else { 1.0 };
                Position { symbol: from_code(p["code"].as_str().unwrap_or("")), quantity: q, avg_cost: num(&p["cost_price"]), market_price: num(&p["nominal_price"]), market_value: num(&p["market_val"]), unrealized_pnl: num(&p["unrealized_pl"]) }
            })
            .collect())
    }

    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
        let (id, _) = self.account().await?;
        if self.paper {
            let d = self.call(reqwest::Method::GET, &format!("/api/v1.0/sim-trade/{id}/orders?market=100"), None).await?;
            return Ok(d["orders"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter(|o| matches!(o["status"].as_i64(), Some(1..=3)))
                .map(|o| LiveOrder {
                    order_id: id_str(&o["order_id"]),
                    symbol: from_code(o["symbol"].as_str().unwrap_or("")),
                    side: if o["side"].as_i64() == Some(1) { "BUY".into() } else { "SELL".into() },
                    quantity: num(&o["qty"]),
                    order_type: if o["order_type"].as_i64() == Some(3) { "MKT".into() } else { "LMT".into() },
                    price: format!("{:.2}", num(&o["price"])),
                    status: "working".into(),
                })
                .collect());
        }
        let mut out = vec![];
        for mk in ["US", "AU"] {
            let mut flag = String::new();
            for _ in 0..10 {
                let path = format!("/api/v1.0/accounts/{id}/orders?trd_market={mk}&page_size=100{}", if flag.is_empty() { String::new() } else { format!("&page_flag={}", oauth::url_encode(&flag)) });
                let Ok(d) = self.call(reqwest::Method::GET, &path, None).await else { break };
                for o in d["orders"].as_array().cloned().unwrap_or_default() {
                    let st = o["order_status"].as_str().unwrap_or("");
                    if !matches!(st, "WAITING_SUBMIT" | "SUBMITTING" | "SUBMITTED" | "FILLED_PART") {
                        continue;
                    }
                    out.push(LiveOrder {
                        // Cancel needs the exchange too: keep it with the id.
                        order_id: format!("{}|{}", id_str(&o["order_id"]), o["exchange"].as_str().unwrap_or(mk)),
                        symbol: from_code(o["code"].as_str().unwrap_or("")),
                        side: o["side"].as_str().unwrap_or("").into(),
                        quantity: num(&o["qty"]),
                        order_type: o["order_type"].as_str().unwrap_or("").into(),
                        price: format!("{:.2}", num(&o["price"])),
                        status: st.to_lowercase(),
                    });
                }
                if d["completed"].as_bool() != Some(false) {
                    break;
                }
                flag = d["page_flag"].as_str().unwrap_or("").to_string();
            }
        }
        Ok(out)
    }

    pub fn order_body(t: &Ticket, client_id: &str) -> Value {
        let mut b = json!({
            "code": code(&t.symbol),
            "qty": format!("{}", t.quantity as i64),
            "side": if t.side == Side::Buy { "BUY" } else { "SELL" },
            "order_type": if t.order_type == OrderType::Limit { "LIMIT" } else { "MARKET" },
            "time_in_force": if t.tif.eq_ignore_ascii_case("GTC") && t.order_type == OrderType::Limit { "GTC" } else { "DAY" },
            "client_request_id": client_id,
        });
        if t.order_type == OrderType::Limit {
            b["price"] = json!(format!("{:.4}", t.limit_price.unwrap_or(0.0)));
        }
        if crate::market::Market::of(&t.symbol) == crate::market::Market::Us {
            b["session"] = json!(if t.outside_rth && t.order_type == OrderType::Limit { "RTH+Pre/Post-Mkt" } else { "RTH" });
        }
        b
    }

    pub async fn place(&self, t: &Ticket) -> Result<Outcome> {
        t.validate()?;
        if t.stop_loss.is_some() || t.take_profit.is_some() {
            bail!("moomoo's API cannot attach a stop or target to an order: untick Stop and Target here and set them in the moomoo app after the order fills");
        }
        let (id, _) = self.account().await?;
        if self.paper {
            if crate::market::Market::of(&t.symbol) == crate::market::Market::Asx {
                bail!("moomoo paper accounts have no ASX market");
            }
            let mut b = json!({
                "market": 100,
                "symbol": code(&t.symbol),
                "order_type": if t.order_type == OrderType::Limit { 1 } else { 3 },
                "order_side": if t.side == Side::Buy { 1 } else { 2 },
                "qty": format!("{}", t.quantity as i64),
                "order_trade_time_type": if t.outside_rth { 2 } else { 1 },
            });
            if t.order_type == OrderType::Limit {
                b["price"] = json!(format!("{:.4}", t.limit_price.unwrap_or(0.0)));
            }
            let d = self.call(reqwest::Method::POST, &format!("/api/v1.0/sim-trade/{id}/orders"), Some(b)).await?;
            return Ok(Outcome::Placed { order_id: id_str(&d["order_id"]), status: "submitted".into() });
        }
        let cid = format!("tvscan_{}_{}", chrono::Utc::now().timestamp_millis(), oauth::random_state());
        let d = self.call(reqwest::Method::POST, &format!("/api/v1.0/accounts/{id}/orders"), Some(Self::order_body(t, &cid))).await?;
        Ok(Outcome::Placed { order_id: id_str(&d["order_id"]), status: "submitted".into() })
    }

    pub async fn cancel(&self, oid: &str) -> Result<()> {
        let (id, _) = self.account().await?;
        if self.paper {
            self.call(reqwest::Method::POST, &format!("/api/v1.0/sim-trade/{id}/orders/{oid}/cancel"), Some(json!({"market": 100}))).await?;
            return Ok(());
        }
        let (o, ex) = oid.split_once('|').unwrap_or((oid, "US"));
        self.call(reqwest::Method::DELETE, &format!("/api/v1.0/accounts/{id}/orders/{o}?exchange={ex}"), None).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ibkr::Ticket;

    #[test]
    fn codes_and_body() {
        assert_eq!(code("NASDAQ:AAPL"), "US.AAPL");
        assert_eq!(code("ASX:BHP"), "AU.BHP");
        assert_eq!(from_code("AU.BHP"), "ASX:BHP");
        assert_eq!(from_code("US.AAPL"), "AAPL");
        let t = Ticket { symbol: "NASDAQ:AAPL".into(), side: Side::Buy, quantity: 5.0, order_type: OrderType::Limit, limit_price: Some(150.0), stop_loss: None, take_profit: None, tif: "GTC".into(), outside_rth: false };
        let b = Moomoo::order_body(&t, "tvscan_1");
        assert_eq!(b["code"], "US.AAPL");
        assert_eq!(b["qty"], "5");
        assert_eq!(b["price"], "150.0000");
        assert_eq!(b["time_in_force"], "GTC");
        assert_eq!(b["session"], "RTH");
    }
}
