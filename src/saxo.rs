//! Saxo through its OpenAPI (https://www.developer.saxo/openapi).
//!
//! You create a free app on developer.saxo (SIM first; a LIVE app once SIM works), paste its
//! App Key here, and sign in once in your browser on Saxo's own page (tvscan never sees your
//! password). Tokens are kept in the system keychain and refreshed while tvscan runs.
//!
//! Note: Saxo's Australian business became Totality in Aug 2025 and reportedly switched API
//! access off for Australian accounts; SIM (practice) works for everyone.

use crate::ibkr::{LiveOrder, OrderType, Outcome, Position, Side, Ticket};
use crate::oauth::{self, Tokens};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn hosts(live: bool) -> (&'static str, &'static str) {
    if live {
        ("https://gateway.saxobank.com/openapi", "https://live.logonvalidation.net")
    } else {
        ("https://gateway.saxobank.com/sim/openapi", "https://sim.logonvalidation.net")
    }
}

fn who(live: bool) -> &'static str {
    if live { "saxo-live" } else { "saxo-sim" }
}

pub fn signed_in(live: bool) -> bool {
    Tokens::load(who(live)).map(|t| !t.access.is_empty()).unwrap_or(false)
}

pub fn sign_out(live: bool) {
    Tokens::forget(who(live));
}

/// Open Saxo's sign-in page and keep the tokens.
pub async fn sign_in(http: &reqwest::Client, app_key: &str, redirect: &str, live: bool) -> Result<()> {
    if app_key.trim().is_empty() {
        bail!("paste your Saxo App Key first");
    }
    let (_, auth) = hosts(live);
    let (verifier, challenge) = oauth::pkce();
    let state = oauth::random_state();
    let url = format!(
        "{auth}/authorize?response_type=code&client_id={}&redirect_uri={}&state={state}&code_challenge={challenge}&code_challenge_method=S256",
        oauth::url_encode(app_key.trim()),
        oauth::url_encode(redirect)
    );
    let code = oauth::wait_for_code(&url, redirect, &state).await?;
    let v: Value = http
        .post(format!("{auth}/token"))
        .form(&[("grant_type", "authorization_code"), ("client_id", app_key.trim()), ("code", &code), ("redirect_uri", redirect), ("code_verifier", &verifier)])
        .send()
        .await?
        .json()
        .await
        .context("bad token reply from Saxo")?;
    let mut t = Tokens::from_json(&v, "").with_context(|| format!("Saxo sign-in failed: {v}"))?;
    t.verifier = verifier;
    t.client = format!("{}|{}", app_key.trim(), redirect);
    t.save(who(live))
}

/// Saxo "AAPL:xnas" → tvscan symbol.
fn from_saxo(sym: &str) -> String {
    match sym.split_once(':') {
        Some((b, "xasx")) => format!("ASX:{b}"),
        Some((b, _)) => b.to_string(),
        None => sym.to_string(),
    }
}

/// Saxo exchange suffixes for a tvscan symbol's market.
fn mics(sym: &str) -> &'static [&'static str] {
    match crate::market::Market::of(sym) {
        crate::market::Market::Asx => &["xasx"],
        crate::market::Market::Us => &["xnas", "xnys", "arcx", "bats", "xase"],
    }
}

#[derive(Clone)]
pub struct Saxo {
    http: reqwest::Client,
    pub live: bool,
    /// true: a person confirmed the order (Trade tab); false: the auto-trader made it.
    pub manual: bool,
    tokens: Arc<Mutex<Tokens>>,
    account_key: Arc<Mutex<Option<(String, String)>>>,
    uics: Arc<Mutex<HashMap<String, (i64, String, String)>>>,
}

impl Saxo {
    pub fn new(http: reqwest::Client, live: bool, manual: bool) -> Result<Self, String> {
        let t = Tokens::load(who(live)).filter(|t| !t.access.is_empty()).ok_or("Sign in to Saxo first (button above).")?;
        Ok(Saxo { http, live, manual, tokens: Arc::new(Mutex::new(t)), account_key: Arc::new(Mutex::new(None)), uics: Arc::new(Mutex::new(HashMap::new())) })
    }

    async fn token(&self) -> Result<String> {
        let t = self.tokens.lock().unwrap().clone();
        if t.fresh() {
            return Ok(t.access);
        }
        if t.refresh.is_empty() {
            bail!("Saxo sign-in expired: sign in again");
        }
        let (app, redirect) = t.client.split_once('|').unwrap_or((&t.client, ""));
        let (_, auth) = hosts(self.live);
        let v: Value = self
            .http
            .post(format!("{auth}/token"))
            .form(&[("grant_type", "refresh_token"), ("refresh_token", t.refresh.as_str()), ("code_verifier", t.verifier.as_str()), ("client_id", app), ("redirect_uri", redirect)])
            .send()
            .await?
            .json()
            .await?;
        let mut n = Tokens::from_json(&v, "").context("Saxo sign-in expired (Saxo keeps you signed in for a short time only): sign in again")?;
        n.verifier = t.verifier.clone();
        n.client = t.client.clone();
        let _ = n.save(who(self.live));
        *self.tokens.lock().unwrap() = n.clone();
        Ok(n.access)
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let tok = self.token().await?;
        let (base, _) = hosts(self.live);
        let mut rq = self.http.request(method, format!("{base}{path}")).bearer_auth(tok).header("Accept-Language", "en").timeout(std::time::Duration::from_secs(15));
        if let Some(b) = body {
            rq = rq.header("X-Request-ID", format!("tvscan-{}", oauth::random_state())).json(&b);
        }
        let r = rq.send().await.context("Saxo request failed")?;
        let status = r.status();
        let text = r.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = v["Message"].as_str().or(v["ErrorInfo"]["Message"].as_str()).unwrap_or(&text);
            match status.as_u16() {
                401 => bail!("Saxo sign-in expired: sign in again"),
                403 => bail!("Saxo refused (403): is trading allowed for your app on developer.saxo? {msg}"),
                409 => bail!("Saxo rejected a duplicate order sent within 15 seconds"),
                429 => bail!("Saxo rate limit reached: wait a minute"),
                _ => bail!("Saxo HTTP {status}: {msg}"),
            }
        }
        if let Some(e) = v.get("ErrorInfo") {
            bail!("Saxo: {}", e["Message"].as_str().unwrap_or("order rejected"));
        }
        Ok(v)
    }

    /// (AccountKey, description).
    pub async fn account(&self) -> Result<(String, String)> {
        if let Some(a) = self.account_key.lock().unwrap().clone() {
            return Ok(a);
        }
        let me = self.call(reqwest::Method::GET, "/port/v1/clients/me", None).await?;
        let d = self.call(reqwest::Method::GET, "/port/v1/accounts/me", None).await?;
        let accts = d["Data"].as_array().cloned().unwrap_or_default();
        let def = me["DefaultAccountKey"].as_str().unwrap_or("");
        let a = accts.iter().find(|a| a["AccountKey"] == def).or(accts.first()).context("no Saxo account found")?;
        let r = (a["AccountKey"].as_str().unwrap_or("").to_string(), format!("{} {} ({})", if self.live { "LIVE" } else { "SIM" }, a["AccountId"].as_str().unwrap_or(""), a["Currency"].as_str().unwrap_or("")));
        *self.account_key.lock().unwrap() = Some(r.clone());
        Ok(r)
    }

    pub async fn summary(&self) -> Result<String> {
        let (_, d) = self.account().await?;
        Ok(format!("Saxo {d}"))
    }

    /// (Uic, AssetType, Saxo symbol) for a tvscan symbol.
    pub async fn instrument(&self, sym: &str) -> Result<(i64, String, String)> {
        let key = crate::market::qsym(sym);
        if let Some(x) = self.uics.lock().unwrap().get(&key).cloned() {
            return Ok(x);
        }
        let (acct, _) = self.account().await?;
        let bare = crate::scanner::bare(sym).trim_end_matches(".AX").replace('-', ".");
        let path = format!("/ref/v1/instruments?Keywords={}&AssetTypes=Stock,Etf,Etn,Etc,Fund&AccountKey={}&$top=50", oauth::url_encode(&bare), oauth::url_encode(&acct));
        let d = self.call(reqwest::Method::GET, &path, None).await?;
        let rows = d["Data"].as_array().cloned().unwrap_or_default();
        let want = mics(sym);
        let hit = rows
            .iter()
            .filter(|r| r["SummaryType"].as_str().unwrap_or("Instrument") == "Instrument")
            .find(|r| r["Symbol"].as_str().and_then(|s| s.split_once(':')).map(|(b, m)| b.eq_ignore_ascii_case(&bare) && want.contains(&m)).unwrap_or(false))
            .with_context(|| format!("Saxo has no tradable instrument for {sym} on your account"))?;
        let x = (hit["Identifier"].as_i64().unwrap_or(0), hit["AssetType"].as_str().unwrap_or("Stock").to_string(), hit["Symbol"].as_str().unwrap_or("").to_string());
        self.uics.lock().unwrap().insert(key, x.clone());
        Ok(x)
    }

    pub async fn positions(&self) -> Result<Vec<Position>> {
        let d = self.call(reqwest::Method::GET, "/port/v1/netpositions/me?FieldGroups=NetPositionBase,NetPositionView,DisplayAndFormat&$top=500", None).await?;
        Ok(d["Data"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|p| {
                let b = &p["NetPositionBase"];
                let v = &p["NetPositionView"];
                let f = |x: &Value| x.as_f64().unwrap_or(0.0);
                Position { symbol: from_saxo(p["DisplayAndFormat"]["Symbol"].as_str().unwrap_or("")), quantity: f(&b["Amount"]), avg_cost: f(&v["AverageOpenPrice"]), market_price: f(&v["CurrentPrice"]), market_value: f(&v["Exposure"]), unrealized_pnl: f(&v["ProfitLossOnTrade"]) }
            })
            .collect())
    }

    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
        let d = self.call(reqwest::Method::GET, "/port/v1/orders/me?FieldGroups=DisplayAndFormat&$top=500", None).await?;
        Ok(d["Data"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|o| LiveOrder {
                order_id: o["OrderId"].as_str().unwrap_or("").into(),
                symbol: from_saxo(o["DisplayAndFormat"]["Symbol"].as_str().unwrap_or("")),
                side: o["BuySell"].as_str().unwrap_or("").to_uppercase(),
                quantity: o["Amount"].as_f64().unwrap_or(0.0),
                order_type: o["OpenOrderType"].as_str().unwrap_or("").into(),
                price: o["Price"].as_f64().map(|p| format!("{p:.2}")).unwrap_or_default(),
                status: o["Status"].as_str().unwrap_or("").to_lowercase(),
            })
            .collect())
    }

    pub fn order_body(t: &Ticket, acct: &str, uic: i64, asset: &str, manual: bool) -> Value {
        let bs = if t.side == Side::Buy { "Buy" } else { "Sell" };
        let other = if t.side == Side::Buy { "Sell" } else { "Buy" };
        let dur = if t.tif.eq_ignore_ascii_case("GTC") && t.order_type == OrderType::Limit { "GoodTillCancel" } else { "DayOrder" };
        let mut b = json!({
            "AccountKey": acct,
            "Uic": uic,
            "AssetType": asset,
            "BuySell": bs,
            "Amount": t.quantity,
            "OrderType": if t.order_type == OrderType::Limit { "Limit" } else { "Market" },
            "OrderDuration": {"DurationType": dur},
            "ManualOrder": manual,
            "ExternalReference": "tvscan",
        });
        if t.order_type == OrderType::Limit {
            b["OrderPrice"] = json!(t.limit_price.unwrap_or(0.0));
        }
        let mut legs = vec![];
        let leg = |kind: &str, px: f64| json!({"AccountKey": acct, "Uic": uic, "AssetType": asset, "BuySell": other, "Amount": t.quantity, "OrderType": kind, "OrderPrice": px, "OrderDuration": {"DurationType": "GoodTillCancel"}, "ManualOrder": manual});
        if let Some(tp) = t.take_profit {
            legs.push(leg("Limit", tp));
        }
        if let Some(sl) = t.stop_loss {
            legs.push(leg("StopIfTraded", sl));
        }
        if !legs.is_empty() {
            b["Orders"] = json!(legs);
        }
        b
    }

    pub async fn place(&self, t: &Ticket) -> Result<Outcome> {
        t.validate()?;
        let (acct, _) = self.account().await?;
        let (uic, asset, _) = self.instrument(&t.symbol).await?;
        let v = self.call(reqwest::Method::POST, "/trade/v2/orders", Some(Self::order_body(t, &acct, uic, &asset, self.manual))).await?;
        let id = v["OrderId"].as_str().context("Saxo did not return an order id")?;
        Ok(Outcome::Placed { order_id: id.into(), status: "submitted".into() })
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let (acct, _) = self.account().await?;
        self.call(reqwest::Method::DELETE, &format!("/trade/v2/orders/{id}?AccountKey={}", oauth::url_encode(&acct)), None).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_with_legs() {
        let t = Ticket { symbol: "NASDAQ:AAPL".into(), side: Side::Buy, quantity: 10.0, order_type: OrderType::Limit, limit_price: Some(100.0), stop_loss: Some(95.0), take_profit: Some(110.0), tif: "DAY".into(), outside_rth: false };
        let b = Saxo::order_body(&t, "AK", 211, "Stock", true);
        assert_eq!(b["Uic"], 211);
        assert_eq!(b["OrderPrice"], 100.0);
        assert_eq!(b["Orders"][0]["OrderType"], "Limit");
        assert_eq!(b["Orders"][1]["OrderType"], "StopIfTraded");
        assert_eq!(b["Orders"][1]["BuySell"], "Sell");
        assert_eq!(from_saxo("BHP:xasx"), "ASX:BHP");
        assert_eq!(from_saxo("AAPL:xnas"), "AAPL");
    }
}
