//! US equity-index futures (E-mini and Micro E-mini): NQ, MNQ, ES, MES, YM, MYM, RTY, M2K.
//!
//! tvscan keys a future as Yahoo writes it, "NQ=F" (like "BHP.AX" for ASX stocks), and accepts
//! the other usual spellings: "NQ1!" and "CME_MINI:NQ1!" (TradingView), "/NQ", and the bare root
//! for roots no US stock uses (NQ, MNQ, MES, MYM, M2K). "ES" alone stays the stock Eversource:
//! write "ES=F" or "ES1!" for the future.
//!
//! An order symbol can pin a contract month with "@YYYYMM" ("MNQ=F@202612"): a position is always
//! closed in the month it was opened in, even after IBKR rolls its front month.
//!
//! Futures trade in the US market's clock (New York time). The algo trades them in the same
//! sessions as US stocks: the regular session 9:30–16:00 ET, plus 4:00–9:30 and 16:00–20:00 ET
//! when extended hours are on.

/// One futures product.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spec {
    /// Root symbol at the exchange ("MNQ").
    pub root: &'static str,
    pub name: &'static str,
    /// IBKR exchange ("CME", "CBOT").
    pub exchange: &'static str,
    /// TradingView exchange prefix ("CME_MINI").
    pub tv_exchange: &'static str,
    /// Dollars per point.
    pub mult: f64,
    /// Minimum price step, in points.
    pub tick: f64,
    /// Commission and exchange fees per contract per side, in USD (IBKR tiered, rounded up).
    pub fee: f64,
    /// The bare root is the future (no US stock trades under it).
    bare_ok: bool,
}

impl Spec {
    /// Yahoo / tvscan key, "MNQ=F".
    pub fn key(&self) -> String {
        format!("{}=F", self.root)
    }
    /// TradingView continuous front-month ticker, "CME_MINI:MNQ1!".
    pub fn tv(&self) -> String {
        format!("{}:{}1!", self.tv_exchange, self.root)
    }
    /// Cost per contract per side in USD: fees plus one tick of slippage.
    pub fn cost_per_side(&self) -> f64 {
        self.fee + self.tick * self.mult
    }
    /// Round a price to the tick, up or down.
    pub fn round(&self, px: f64, up: bool) -> f64 {
        let q = px / self.tick;
        // Shave float noise so 25800.25 / 0.25 does not land a tick high.
        let q = if up { (q - 1e-9).ceil() } else { (q + 1e-9).floor() };
        (q * self.tick * 10_000.0).round() / 10_000.0
    }
}

pub const SPECS: &[Spec] = &[
    Spec { root: "NQ", name: "E-mini Nasdaq-100", exchange: "CME", tv_exchange: "CME_MINI", mult: 20.0, tick: 0.25, fee: 2.25, bare_ok: true },
    Spec { root: "MNQ", name: "Micro E-mini Nasdaq-100", exchange: "CME", tv_exchange: "CME_MINI", mult: 2.0, tick: 0.25, fee: 0.62, bare_ok: true },
    Spec { root: "ES", name: "E-mini S&P 500", exchange: "CME", tv_exchange: "CME_MINI", mult: 50.0, tick: 0.25, fee: 2.25, bare_ok: false },
    Spec { root: "MES", name: "Micro E-mini S&P 500", exchange: "CME", tv_exchange: "CME_MINI", mult: 5.0, tick: 0.25, fee: 0.62, bare_ok: true },
    Spec { root: "YM", name: "E-mini Dow", exchange: "CBOT", tv_exchange: "CBOT_MINI", mult: 5.0, tick: 1.0, fee: 2.25, bare_ok: false },
    Spec { root: "MYM", name: "Micro E-mini Dow", exchange: "CBOT", tv_exchange: "CBOT_MINI", mult: 0.5, tick: 1.0, fee: 0.62, bare_ok: true },
    Spec { root: "RTY", name: "E-mini Russell 2000", exchange: "CME", tv_exchange: "CME_MINI", mult: 50.0, tick: 0.1, fee: 2.25, bare_ok: false },
    Spec { root: "M2K", name: "Micro E-mini Russell 2000", exchange: "CME", tv_exchange: "CME_MINI", mult: 5.0, tick: 0.1, fee: 0.62, bare_ok: true },
];

/// Stock exchanges: "NASDAQ:NQ" is a stock ticker, never a future.
const STOCK_EXCHANGES: &[&str] = &["ASX", "NASDAQ", "NYSE", "AMEX", "NYSEARCA", "ARCA", "BATS", "CBOE", "OTC"];

/// The future a symbol names, and the contract month ("202612") when it pins one.
pub fn parse(sym: &str) -> Option<(&'static Spec, Option<String>)> {
    let t = sym.trim().trim_start_matches('$').to_ascii_uppercase();
    let (t, month) = match t.split_once('@') {
        Some((a, m)) => {
            let m = m.trim();
            if m.len() != 6 || !m.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            (a.trim().to_string(), Some(m.to_string()))
        }
        None => (t, None),
    };
    let (prefix, base) = match t.rsplit_once(':') {
        Some((p, b)) => (Some(p.trim()), b.trim()),
        None => (None, t.trim()),
    };
    if prefix.is_some_and(|p| STOCK_EXCHANGES.contains(&p)) {
        return None;
    }
    let base = base.trim_start_matches('/');
    let (root, explicit) = if let Some(r) = base.strip_suffix("=F") {
        (r, true)
    } else if let Some(r) = base.strip_suffix("1!") {
        (r, true)
    } else {
        (base, prefix.is_some())
    };
    let spec = SPECS.iter().find(|s| s.root == root)?;
    (explicit || spec.bare_ok || month.is_some()).then_some((spec, month))
}

pub fn spec(sym: &str) -> Option<&'static Spec> {
    parse(sym).map(|(s, _)| s)
}

pub fn is_future(sym: &str) -> bool {
    parse(sym).is_some()
}

/// Dollars per point: the futures multiplier, 1 for stocks.
pub fn mult(sym: &str) -> f64 {
    spec(sym).map(|s| s.mult).unwrap_or(1.0)
}

/// Order symbol for one contract month: "MNQ=F@202612" (no month: IBKR's front month).
pub fn order_symbol(sym: &str, month: &str) -> String {
    match spec(sym) {
        Some(s) if !month.is_empty() => format!("{}@{month}", s.key()),
        Some(s) => s.key(),
        None => sym.to_string(),
    }
}

/// Build 60-minute bars that start on the half hour (9:30, 10:30, …) from 30-minute bars, so a
/// future's hourly bars line up with the stock session the way US stock hourly bars do. Yahoo's
/// own 60-minute futures bars start on the hour (9:00, 10:00).
pub fn half_hour_bars(b30: &[crate::bars::Bar]) -> Vec<crate::bars::Bar> {
    let mut out: Vec<crate::bars::Bar> = vec![];
    let mut cur: Option<(i64, crate::bars::Bar)> = None;
    for b in b30 {
        let start = (b.t - 1800).div_euclid(3600) * 3600 + 1800;
        match cur.as_mut() {
            Some((s, acc)) if *s == start => {
                acc.h = acc.h.max(b.h);
                acc.l = acc.l.min(b.l);
                acc.c = b.c;
                acc.v += b.v;
            }
            _ => {
                if let Some((_, acc)) = cur.take() {
                    out.push(acc);
                }
                cur = Some((start, crate::bars::Bar { t: start, ..*b }));
            }
        }
    }
    if let Some((_, acc)) = cur {
        out.push(acc);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings() {
        for s in ["NQ", "nq", "NQ=F", "NQ1!", "CME_MINI:NQ1!", "/NQ", "$NQ"] {
            assert_eq!(spec(s).map(|x| x.root), Some("NQ"), "{s}");
        }
        assert_eq!(spec("MNQ").map(|x| x.mult), Some(2.0));
        assert_eq!(spec("CBOT_MINI:YM1!").map(|x| x.exchange), Some("CBOT"));
        // Stocks keep their tickers.
        assert!(!is_future("ES"));
        assert!(!is_future("NYSE:ES"));
        assert!(!is_future("NASDAQ:NQ"));
        assert!(!is_future("QQQ"));
        assert!(!is_future("AAPL"));
        assert!(is_future("ES=F"));
        assert!(is_future("ES1!"));
        assert_eq!(parse("MNQ=F@202612").map(|(s, m)| (s.root, m)), Some(("MNQ", Some("202612".into()))));
        assert!(parse("MNQ=F@2026").is_none());
        assert_eq!(order_symbol("MNQ", "202603"), "MNQ=F@202603");
        assert_eq!(order_symbol("MNQ", ""), "MNQ=F");
        assert_eq!(spec("MNQ").unwrap().tv(), "CME_MINI:MNQ1!");
    }

    #[test]
    fn ticks_and_costs() {
        let nq = spec("NQ").unwrap();
        assert_eq!(nq.round(25800.30, true), 25800.5);
        assert_eq!(nq.round(25800.30, false), 25800.25);
        assert_eq!(nq.round(25800.25, true), 25800.25);
        assert_eq!(spec("M2K").unwrap().round(2400.07, false), 2400.0);
        assert!((spec("MNQ").unwrap().cost_per_side() - 1.12).abs() < 1e-9);
    }

    #[test]
    fn half_hour_aggregation() {
        use crate::bars::Bar;
        // 9:00, 9:30, 10:00, 10:30 ET bars on 2026-12-10 (EST, UTC-5).
        let t0 = 1_796_911_200; // 2026-12-10 09:00 ET
        let b = |k: i64, c: f64| Bar { t: t0 + k * 1800, o: c, h: c + 1.0, l: c - 1.0, c, v: 10.0 };
        let out = half_hour_bars(&[b(0, 1.0), b(1, 2.0), b(2, 3.0), b(3, 4.0)]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].t, t0 + 1800);
        assert_eq!((out[1].o, out[1].c, out[1].h, out[1].l, out[1].v), (2.0, 3.0, 4.0, 1.0, 20.0));
        let et = crate::market::Market::Us.at(out[1].t);
        assert_eq!(et.format("%H:%M").to_string(), "09:30");
    }
}
