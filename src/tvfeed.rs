//! Live 5-minute bars pushed by a TradingView alert webhook.
//!
//! Free ASX bars (Yahoo, TradingView's public scanner, IBKR without a subscription) run 20
//! minutes late. A Pine script on the user's own TradingView account, which has live ASX data,
//! sends every closed 5-minute bar of a fixed list of stocks to tvscan-web's `/tv/bars`
//! webhook. The bars are kept here (and in `tvfeed.json`, so a restart and the desktop app see
//! them) for the Day Trader.
//!
//! Payload: `{"t": <bar open, unix ms>, "tf": "5", "b": [["ASX:CBA", o, h, l, c, v], ...]}`.

use crate::bars::Bar;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

/// IP addresses TradingView sends webhooks from (TradingView's alert webhook help page).
pub const TV_IPS: [&str; 4] = ["52.89.214.238", "34.212.75.30", "54.218.53.128", "52.32.178.7"];

/// Bars kept per stock (5 trading days of 5-minute bars).
const KEEP: usize = 400;

#[derive(Default, Serialize, Deserialize)]
struct Store {
    /// Key: tvscan symbol (`CBA.AX`), bars oldest first, each stamped with its start time.
    bars: HashMap<String, Vec<Bar>>,
    /// When the last webhook arrived (unix seconds).
    last_push: i64,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn path() -> Option<std::path::PathBuf> {
    crate::config::Config::data_dir().map(|d| d.join("tvfeed.json"))
}

fn with<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        let s = path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        *g = Some(s);
    }
    f(g.as_mut().unwrap())
}

/// Reloads from `tvfeed.json` (for a process that does not receive the webhook itself).
pub fn reload() {
    let mut g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    *g = None;
}

/// TradingView symbol (`ASX:CBA`, `NASDAQ:AAPL`) to the tvscan symbol the Day Trader uses.
fn tvscan_symbol(tv: &str) -> String {
    match tv.split_once(':') {
        Some(("ASX", t)) => format!("{}.AX", t.to_uppercase()),
        Some((_, t)) => t.to_uppercase(),
        None => tv.to_uppercase(),
    }
}

/// Stores one webhook. Returns how many bars were taken.
pub fn push(body: &Value, now: i64) -> Result<usize> {
    if body["tf"].as_str().unwrap_or("5") != "5" {
        bail!("only 5-minute bars are taken (tf {:?})", body["tf"]);
    }
    let t_ms = body["t"].as_f64().context("no bar time \"t\"")?;
    let t = (t_ms / 1000.0) as i64;
    if t % 300 != 0 || t > now || now - t > 3 * 3600 {
        bail!("bar time {t} is not a recent 5-minute boundary");
    }
    let rows = body["b"].as_array().context("no bars \"b\"")?;
    let mut got = vec![];
    for r in rows {
        let a = r.as_array().context("each bar is [symbol, o, h, l, c, v]")?;
        let sym = a.first().and_then(|v| v.as_str()).context("bar without a symbol")?;
        let n = |i: usize| a.get(i).and_then(|v| v.as_f64()).filter(|x| x.is_finite());
        let (Some(o), Some(h), Some(l), Some(c)) = (n(1), n(2), n(3), n(4)) else { continue };
        let v = n(5).unwrap_or(0.0).max(0.0);
        if !(l > 0.0 && l <= o.min(c) && h >= o.max(c)) {
            continue; // a symbol with no bar yet sends NaN or nonsense
        }
        got.push((tvscan_symbol(sym), Bar { t, o, h, l, c, v }));
    }
    let n = got.len();
    let snapshot = with(|s| {
        for (sym, b) in got {
            let v = s.bars.entry(sym).or_default();
            v.retain(|x| x.t != b.t);
            v.push(b);
            v.sort_by_key(|x| x.t);
            if v.len() > KEEP {
                let cut = v.len() - KEEP;
                v.drain(..cut);
            }
        }
        s.last_push = now;
        serde_json::to_string(&*s).ok()
    });
    if let (Some(p), Some(j)) = (path(), snapshot) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, j).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
    Ok(n)
}

/// TradingView bars for a tvscan symbol (`CBA.AX`), oldest first.
pub fn bars(sym: &str) -> Vec<Bar> {
    with(|s| s.bars.get(&sym.to_uppercase()).cloned().unwrap_or_default())
}

/// Stocks with a TradingView bar that started at or after `since`.
pub fn fresh_symbols(since: i64) -> Vec<String> {
    with(|s| s.bars.iter().filter(|(_, v)| v.last().is_some_and(|b| b.t >= since)).map(|(k, _)| k.clone()).collect())
}

/// When the last webhook arrived (unix seconds, 0 if never).
pub fn last_push() -> i64 {
    with(|s| s.last_push)
}

/// `history` (older, possibly delayed bars) with the TradingView bars laid over it: a
/// TradingView bar replaces a history bar with the same start time.
pub fn merge(history: &[Bar], live: &[Bar]) -> Vec<Bar> {
    let mut m: std::collections::BTreeMap<i64, Bar> = history.iter().map(|b| (b.t, *b)).collect();
    for b in live {
        m.insert(b.t, *b);
    }
    m.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_and_merge() {
        assert_eq!(tvscan_symbol("ASX:cba"), "CBA.AX");
        assert_eq!(tvscan_symbol("NASDAQ:AAPL"), "AAPL");
        let b = |t, c| Bar { t, o: c, h: c, l: c, c, v: 1.0 };
        let m = merge(&[b(0, 1.0), b(300, 2.0)], &[b(300, 3.0), b(600, 4.0)]);
        assert_eq!(m.iter().map(|x| x.c).collect::<Vec<_>>(), vec![1.0, 3.0, 4.0]);
    }
}
