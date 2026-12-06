//! Markets tvscan can scan and research: US (NYSE / NASDAQ) and the ASX.
//!
//! A ticker's market comes from its prefix: "ASX:BHP" (TradingView) or "BHP.AX" (Yahoo,
//! also the Quant Lab's key) is the ASX; anything else is the US.

use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Market {
    #[default]
    Us,
    Asx,
}

impl Market {
    pub const ALL: [Market; 2] = [Market::Us, Market::Asx];

    /// Market of a ticker: "ASX:BHP", "BHP.AX" → ASX; "NASDAQ:AAPL", "AAPL" → US.
    pub fn of(ticker: &str) -> Market {
        let t = ticker.trim().to_ascii_uppercase();
        if t.starts_with("ASX:") || t.ends_with(".AX") {
            Market::Asx
        } else {
            Market::Us
        }
    }

    pub fn from_key(k: &str) -> Option<Market> {
        match k.trim().to_ascii_lowercase().as_str() {
            "us" | "usa" | "america" | "nyse" | "nasdaq" => Some(Market::Us),
            "asx" | "au" | "aus" | "australia" => Some(Market::Asx),
            _ => None,
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            Market::Us => "us",
            Market::Asx => "asx",
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Market::Us => "US",
            Market::Asx => "ASX",
        }
    }

    /// TradingView scanner market.
    pub fn tv_market(&self) -> &'static str {
        match self {
            Market::Us => "america",
            Market::Asx => "australia",
        }
    }

    pub fn tz(&self) -> Tz {
        match self {
            Market::Us => chrono_tz::America::New_York,
            Market::Asx => chrono_tz::Australia::Sydney,
        }
    }

    /// Short time-zone label used in plans.
    pub fn tz_label(&self) -> &'static str {
        match self {
            Market::Us => "ET",
            Market::Asx => "Sydney",
        }
    }

    pub fn now(&self) -> DateTime<Tz> {
        Utc::now().with_timezone(&self.tz())
    }

    pub fn at(&self, t: i64) -> DateTime<Tz> {
        self.tz().timestamp_opt(t, 0).single().unwrap_or_else(|| self.tz().timestamp_opt(0, 0).unwrap())
    }

    /// Regular session open, minutes after midnight local time (US 9:30, ASX 10:00).
    /// ASX stocks open in a staggered auction between 10:00 and about 10:09.
    pub fn open_min(&self) -> u32 {
        match self {
            Market::Us => 570,
            Market::Asx => 600,
        }
    }

    /// Regular session close (16:00 for both; the ASX then runs a closing auction to ~16:10).
    pub fn close_min(&self) -> u32 {
        960
    }

    /// 5-minute bars in a regular session (US 78, ASX 72).
    pub fn slots(&self) -> usize {
        ((self.close_min() - self.open_min()) / 5) as usize
    }

    /// The bar that ends at 15:55: day trades are flat by then.
    pub fn flat_slot(&self) -> usize {
        self.slots() - 2
    }

    /// The bar that starts at 15:30 (last half hour).
    pub fn last_half_slot(&self) -> usize {
        self.slots() - 6
    }

    /// The bar that starts at 15:00 (last mean-reversion entry).
    pub fn late_slot(&self) -> usize {
        self.slots() - 12
    }

    /// Local time at the start (or end) of a slot, "H:MM".
    pub fn hm(&self, slot: usize, end: bool) -> String {
        let m = self.open_min() as usize + slot * 5 + if end { 5 } else { 0 };
        format!("{}:{:02}", m / 60, m % 60)
    }

    /// Cost per side (spread + slippage + brokerage) as a fraction of price.
    /// ASX spreads and minimum brokerage are wider, so it is charged more.
    pub fn cost(&self) -> f64 {
        match self {
            Market::Us => 0.0002,
            Market::Asx => 0.0005,
        }
    }

    /// Minimum price step at this price (ASX: 0.1¢ under 10¢, 0.5¢ under $2, else 1¢).
    pub fn tick(&self, price: f64) -> f64 {
        match self {
            Market::Us => 0.01,
            Market::Asx if price < 0.10 => 0.001,
            Market::Asx if price < 2.0 => 0.005,
            Market::Asx => 0.01,
        }
    }

    pub fn currency(&self) -> &'static str {
        match self {
            Market::Us => "$",
            Market::Asx => "A$",
        }
    }

    /// Default scan universe.
    pub fn default_universe(&self) -> Vec<String> {
        match self {
            Market::Us => vec!["sp500".into(), "ndx100".into()],
            Market::Asx => vec!["asx200".into()],
        }
    }
}

/// The key a stock goes by in the Quant Lab and its memory: "AAPL" for US stocks,
/// "BHP.AX" for ASX stocks (so the NYSE and ASX listings of BHP never mix).
pub fn qsym(ticker: &str) -> String {
    let t = ticker.trim().trim_start_matches('$').to_ascii_uppercase();
    let bare = t.rsplit(':').next().unwrap_or(&t).trim().to_string();
    match Market::of(&t) {
        Market::Asx => format!("{}.AX", bare.trim_end_matches(".AX")),
        Market::Us => bare,
    }
}

/// TradingView ticker for a key or ticker: "BHP.AX" → "ASX:BHP"; others unchanged.
pub fn tv_ticker(sym: &str) -> String {
    let t = sym.trim().to_ascii_uppercase();
    match t.strip_suffix(".AX") {
        Some(b) => format!("ASX:{}", b.rsplit(':').next().unwrap_or(b)),
        None => t,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markets_and_keys() {
        assert_eq!(Market::of("ASX:BHP"), Market::Asx);
        assert_eq!(Market::of("bhp.ax"), Market::Asx);
        assert_eq!(Market::of("NYSE:BHP"), Market::Us);
        assert_eq!(Market::of("AAPL"), Market::Us);
        assert_eq!(qsym("ASX:BHP"), "BHP.AX");
        assert_eq!(qsym("BHP.AX"), "BHP.AX");
        assert_eq!(qsym("NYSE:BHP"), "BHP");
        assert_eq!(qsym("$nvda"), "NVDA");
        assert_eq!(tv_ticker("BHP.AX"), "ASX:BHP");
        assert_eq!(tv_ticker("NASDAQ:AAPL"), "NASDAQ:AAPL");
    }

    #[test]
    fn session_clock() {
        let (us, asx) = (Market::Us, Market::Asx);
        assert_eq!((us.slots(), asx.slots()), (78, 72));
        assert_eq!(us.hm(us.flat_slot(), true), "15:55");
        assert_eq!(asx.hm(asx.flat_slot(), true), "15:55");
        assert_eq!(us.hm(us.last_half_slot(), false), "15:30");
        assert_eq!(asx.hm(asx.last_half_slot(), false), "15:30");
        assert_eq!(asx.hm(asx.late_slot(), false), "15:00");
        assert_eq!(us.hm(5, true), "10:00");
        assert_eq!(asx.hm(5, true), "10:30");
        assert_eq!(asx.tick(1.2), 0.005);
        assert_eq!(asx.tick(0.05), 0.001);
    }
}
