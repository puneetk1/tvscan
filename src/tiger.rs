//! Tiger Brokers through its Open API (https://docs.itigerup.com).
//!
//! Every request is one JSON POST to the gateway, signed with your own RSA private key
//! (SHA1withRSA, PKCS#1 v1.5) over the sorted `key=value&…` parameters. You create the key in
//! Tiger's developer centre; tvscan keeps it in the system keychain and never shows it again.
//! Orders go out only after you confirm them in the app (or from the auto-trader after Start).
//! place / cancel are never retried, so an order cannot be sent twice.

use crate::ibkr::{LiveOrder, OrderType, Outcome, Position, Side, Ticket};
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const GATEWAY: &str = "https://openapi.tigerfintech.com/gateway";
const KEYCHAIN_SERVICE: &str = "tvscan";
const KC_USER: &str = "tiger-private-key";

/// The private key (PKCS#8 or PKCS#1, PEM or bare base64) from the keychain or TIGER_PRIVATE_KEY.
pub fn private_key() -> Option<String> {
    if let Ok(k) = std::env::var("TIGER_PRIVATE_KEY") {
        if !k.trim().is_empty() {
            return Some(k);
        }
    }
    keyring::Entry::new(KEYCHAIN_SERVICE, KC_USER).ok()?.get_password().ok().filter(|s| !s.trim().is_empty())
}

pub fn save_private_key(key: &str) -> Result<()> {
    let e = keyring::Entry::new(KEYCHAIN_SERVICE, KC_USER)?;
    if key.trim().is_empty() {
        let _ = e.delete_credential();
    } else {
        parse_key(key).context("that does not look like a Tiger private key (paste private_key_pk8 from the developer page)")?;
        e.set_password(key.trim())?;
    }
    Ok(())
}

fn parse_key(k: &str) -> Result<rsa::RsaPrivateKey> {
    use rsa::pkcs1::DecodeRsaPrivateKey;
    use rsa::pkcs8::DecodePrivateKey;
    let k = k.trim();
    if k.contains("BEGIN RSA PRIVATE KEY") {
        return Ok(rsa::RsaPrivateKey::from_pkcs1_pem(k)?);
    }
    if k.contains("BEGIN PRIVATE KEY") {
        return Ok(rsa::RsaPrivateKey::from_pkcs8_pem(k)?);
    }
    let der = base64::engine::general_purpose::STANDARD.decode(k.split_whitespace().collect::<String>()).context("not base64")?;
    rsa::RsaPrivateKey::from_pkcs8_der(&der).or_else(|_| rsa::RsaPrivateKey::from_pkcs1_der(&der)).context("not an RSA private key")
}

/// "key=value&…" over every non-empty parameter except `sign`, keys in byte order.
pub fn sign_content(params: &BTreeMap<String, String>) -> String {
    params.iter().filter(|(k, v)| k.as_str() != "sign" && !v.is_empty()).map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

fn sign(key: &rsa::RsaPrivateKey, content: &str) -> Result<String> {
    use rsa::signature::{SignatureEncoding, Signer};
    let sk = rsa::pkcs1v15::SigningKey::<sha1::Sha1>::new(key.clone());
    let sig = sk.try_sign(content.as_bytes())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sig.to_bytes()))
}

/// Stable MAC-style device id for this computer (Tiger wants one with every request).
fn device_id() -> String {
    use sha1::Digest;
    let host = std::env::var("HOSTNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "tvscan".into());
    let h = sha1::Sha1::digest(format!("tvscan-{host}").as_bytes());
    h.iter().take(6).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// "NASDAQ:AAPL" → ("AAPL", "USD", "US"); "ASX:BHP" / "BHP.AX" → ("BHP.AU", "AUD", "AU").
pub fn contract(sym: &str) -> (String, &'static str, &'static str) {
    let bare = crate::scanner::bare(sym).trim_end_matches(".AX").to_string();
    match crate::market::Market::of(sym) {
        crate::market::Market::Asx => (format!("{bare}.AU"), "AUD", "AU"),
        crate::market::Market::Us => (bare.replace('-', "."), "USD", "US"),
    }
}

#[derive(Clone)]
pub struct Tiger {
    http: reqwest::Client,
    tiger_id: String,
    pub account: String,
    key: rsa::RsaPrivateKey,
}

impl Tiger {
    pub fn new(http: reqwest::Client, c: &crate::config::BrokerCfg) -> Result<Self, String> {
        if c.tiger_id.trim().is_empty() || c.tiger_account.trim().is_empty() {
            return Err("Enter your Tiger ID and account number (from Tiger's developer page) first.".into());
        }
        let k = private_key().ok_or("Save your Tiger private key first.")?;
        let key = parse_key(&k).map_err(|e| format!("Tiger private key: {e:#}"))?;
        Ok(Tiger { http, tiger_id: c.tiger_id.trim().into(), account: c.tiger_account.trim().into(), key })
    }

    /// Paper accounts are 17+ digits.
    pub fn paper(&self) -> bool {
        self.account.len() >= 17 && self.account.chars().all(|c| c.is_ascii_digit())
    }

    /// The signed request body for `method` with `biz`.
    pub fn envelope(&self, method: &str, biz: &Value) -> Result<BTreeMap<String, String>> {
        let mut biz = biz.clone();
        biz["lang"] = json!("en_US");
        let mut p = BTreeMap::new();
        p.insert("tiger_id".into(), self.tiger_id.clone());
        p.insert("method".into(), method.into());
        p.insert("charset".into(), "UTF-8".into());
        p.insert("sign_type".into(), "RSA".into());
        p.insert("timestamp".into(), chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
        p.insert("version".into(), if method == "contract" { "3.0" } else { "2.0" }.into());
        p.insert("biz_content".into(), serde_json::to_string(&biz)?);
        p.insert("device_id".into(), device_id());
        let s = sign(&self.key, &sign_content(&p))?;
        p.insert("sign".into(), s);
        Ok(p)
    }

    async fn call(&self, method: &str, biz: Value) -> Result<Value> {
        let body = self.envelope(method, &biz)?;
        let r = self
            .http
            .post(GATEWAY)
            .header("Content-Type", "application/json;charset=UTF-8")
            .timeout(std::time::Duration::from_secs(15))
            .json(&body)
            .send()
            .await
            .context("Tiger request failed")?;
        let status = r.status();
        let v: Value = r.json().await.with_context(|| format!("bad Tiger response (HTTP {status})"))?;
        if v["code"].as_i64() != Some(0) {
            bail!("Tiger {}: {} (code {})", method, v["message"].as_str().unwrap_or("error"), v["code"]);
        }
        let mut data = v["data"].clone();
        if let Some(s) = data.as_str() {
            data = serde_json::from_str(s).unwrap_or(Value::Null);
        }
        if let Some(c) = data.get("code").and_then(|c| c.as_str().map(|x| x.to_string()).or_else(|| c.as_i64().map(|x| x.to_string()))) {
            if c != "0" {
                bail!("Tiger {method}: {}", data["message"].as_str().unwrap_or("rejected"));
            }
        }
        Ok(data)
    }

    /// One line on the account: net liquidation and buying power.
    pub async fn summary(&self) -> Result<String> {
        let d = self.call("prime_assets", json!({"account": self.account, "consolidated": true})).await?;
        let seg = d["segments"].as_array().and_then(|a| a.iter().find(|s| s["category"] == "S").or(a.first())).cloned().unwrap_or(Value::Null);
        let f = |k: &str| seg[k].as_f64().unwrap_or(0.0);
        Ok(format!(
            "{} account {} · net value {} {:.2} · buying power {:.2}",
            if self.paper() { "paper" } else { "LIVE" },
            self.account,
            seg["currency"].as_str().unwrap_or(""),
            f("netLiquidation"),
            f("buyingPower")
        ))
    }

    pub async fn positions(&self) -> Result<Vec<Position>> {
        let d = self.call("positions", json!({"account": self.account, "sec_type": "STK", "currency": "ALL", "market": "ALL"})).await?;
        let items = d["items"].as_array().cloned().unwrap_or_default();
        Ok(items
            .iter()
            .map(|p| {
                let n = |k: &str| p[k].as_f64().or_else(|| p[k].as_str().and_then(|s| s.parse().ok())).unwrap_or(0.0);
                let sym = p["symbol"].as_str().unwrap_or("").to_string();
                let sym = match sym.strip_suffix(".AU") {
                    Some(b) => format!("ASX:{b}"),
                    None => sym,
                };
                Position { symbol: sym, quantity: n("position"), avg_cost: n("averageCost"), market_price: n("latestPrice"), market_value: n("marketValue"), unrealized_pnl: n("unrealizedPnl") }
            })
            .collect())
    }

    pub async fn orders(&self) -> Result<Vec<LiveOrder>> {
        let d = self.call("active_orders", json!({"account": self.account})).await?;
        let items = d["items"].as_array().cloned().unwrap_or_default();
        Ok(items
            .iter()
            .map(|o| {
                let lp = o["limitPrice"].as_f64().or_else(|| o["auxPrice"].as_f64());
                LiveOrder {
                    order_id: o["id"].as_i64().map(|x| x.to_string()).or_else(|| o["id"].as_str().map(String::from)).unwrap_or_default(),
                    symbol: o["symbol"].as_str().unwrap_or("").into(),
                    side: o["action"].as_str().unwrap_or("").into(),
                    quantity: o["totalQuantity"].as_f64().unwrap_or(0.0),
                    order_type: o["orderType"].as_str().unwrap_or("").into(),
                    price: lp.map(|p| format!("{p:.2}")).unwrap_or_default(),
                    status: o["status"].as_str().unwrap_or("").into(),
                }
            })
            .collect())
    }

    pub fn order_biz(&self, t: &Ticket) -> Value {
        let (symbol, currency, market) = contract(&t.symbol);
        let mut b = json!({
            "account": self.account,
            "symbol": symbol,
            "sec_type": "STK",
            "currency": currency,
            "market": market,
            "action": if t.side == Side::Buy { "BUY" } else { "SELL" },
            "total_quantity": t.quantity as i64,
            "time_in_force": if t.tif.eq_ignore_ascii_case("GTC") && !self.paper() { "GTC" } else { "DAY" },
            "outside_rth": t.outside_rth && t.order_type == OrderType::Limit,
        });
        match t.order_type {
            OrderType::Limit => {
                b["order_type"] = json!("LMT");
                b["limit_price"] = json!(t.limit_price.unwrap_or(0.0));
                // Attached stop-loss / take-profit (only on a limit parent).
                let tif = if self.paper() { "DAY" } else { "GTC" };
                match (t.stop_loss, t.take_profit) {
                    (Some(sl), Some(tp)) => {
                        b["attach_type"] = json!("BRACKETS");
                        b["stop_loss_price"] = json!(sl);
                        b["stop_loss_tif"] = json!(tif);
                        b["profit_taker_price"] = json!(tp);
                        b["profit_taker_tif"] = json!(tif);
                    }
                    (Some(sl), None) => {
                        b["attach_type"] = json!("LOSS");
                        b["stop_loss_price"] = json!(sl);
                        b["stop_loss_tif"] = json!(tif);
                    }
                    (None, Some(tp)) => {
                        b["attach_type"] = json!("PROFIT");
                        b["profit_taker_price"] = json!(tp);
                        b["profit_taker_tif"] = json!(tif);
                    }
                    _ => {}
                }
            }
            OrderType::Market => {
                b["order_type"] = json!("MKT");
                b["outside_rth"] = json!(false);
                b["time_in_force"] = json!("DAY");
            }
        }
        b
    }

    pub async fn place(&self, t: &Ticket) -> Result<Outcome> {
        t.validate()?;
        if t.order_type == OrderType::Market && (t.stop_loss.is_some() || t.take_profit.is_some()) {
            bail!("Tiger attaches a stop or target only to a limit order: switch the order type to Limit");
        }
        let d = self.call("place_order", self.order_biz(t)).await?;
        let id = d["id"].as_i64().map(|x| x.to_string()).or_else(|| d["id"].as_str().map(String::from)).unwrap_or_default();
        Ok(Outcome::Placed { order_id: id, status: "submitted".into() })
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let id: i64 = id.parse().context("bad order id")?;
        self.call("cancel_order", json!({"account": self.account, "id": id})).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_and_contracts() {
        let mut p = BTreeMap::new();
        p.insert("tiger_id".to_string(), "2015".to_string());
        p.insert("method".to_string(), "positions".to_string());
        p.insert("biz_content".to_string(), "{\"account\":\"123\"}".to_string());
        p.insert("charset".to_string(), "UTF-8".to_string());
        p.insert("empty".to_string(), String::new());
        assert_eq!(sign_content(&p), "biz_content={\"account\":\"123\"}&charset=UTF-8&method=positions&tiger_id=2015");
        assert_eq!(contract("ASX:BHP"), ("BHP.AU".to_string(), "AUD", "AU"));
        assert_eq!(contract("NASDAQ:AAPL"), ("AAPL".to_string(), "USD", "US"));
        assert_eq!(contract("NYSE:BRK-B").0, "BRK.B");
    }

    #[test]
    fn signs_and_verifies() {
        use rsa::signature::Verifier;
        let mut rng = rand::thread_rng();
        let key = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let s = sign(&key, "a=1&b=2").unwrap();
        let raw = base64::engine::general_purpose::STANDARD.decode(s).unwrap();
        let vk = rsa::pkcs1v15::VerifyingKey::<sha1::Sha1>::new(key.to_public_key());
        let sig = rsa::pkcs1v15::Signature::try_from(raw.as_slice()).unwrap();
        assert!(vk.verify(b"a=1&b=2", &sig).is_ok());
    }
}
