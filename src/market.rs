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

    /// Market of a ticker: "ASX:BHP", "BHP.AX" (and "BHP:ASX") → ASX; "NASDAQ:AAPL", "AAPL" → US.
    pub fn of(ticker: &str) -> Market {
        let t = canon(ticker);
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

/// One part of a trading day, in local market minutes after midnight.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Session {
    pub name: &'static str,
    /// What happens in it, in plain words.
    pub about: &'static str,
    pub start: u32,
    pub end: u32,
}

/// Where a market is right now: today's sessions, which one is running, and what changes next.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    pub market: Market,
    /// Today's sessions (empty on a weekend or holiday).
    pub sessions: Vec<Session>,
    /// Index into `sessions` of the one running now.
    pub current: Option<usize>,
    /// Why the market is shut today ("Weekend", "Christmas Day"), if it is.
    pub closed_reason: Option<&'static str>,
    /// Shortened day ("early close 13:00").
    pub note: Option<String>,
    /// Next change: ("Regular session opens", unix time).
    pub next: Option<(String, i64)>,
    /// True when today's session times came from the exchange feed (Yahoo Finance), false when
    /// they come from the built-in timetable.
    pub live: bool,
}

/// Today's session times for a market as the exchange feed reports them (unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct LiveHours {
    pub pre: (i64, i64),
    pub regular: (i64, i64),
    pub post: (i64, i64),
    /// When this was fetched.
    pub fetched: i64,
}

impl LiveHours {
    /// Yahoo Finance's index chart carries the exchange's current trading periods.
    pub async fn fetch(http: &reqwest::Client, mk: Market) -> anyhow::Result<LiveHours> {
        use anyhow::Context;
        let sym = match mk {
            Market::Us => "%5EIXIC",
            Market::Asx => "%5EAXJO",
        };
        let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{sym}?range=1d&interval=5m&includePrePost=true");
        let v: serde_json::Value = http.get(&url).send().await.context("market hours request failed")?.json().await.context("bad market hours response")?;
        let p = &v["chart"]["result"][0]["meta"]["currentTradingPeriod"];
        let span = |k: &str| -> Option<(i64, i64)> { Some((p[k]["start"].as_i64()?, p[k]["end"].as_i64()?)) };
        Ok(LiveHours {
            pre: span("pre").context("no pre-market period")?,
            regular: span("regular").context("no regular period")?,
            post: span("post").context("no post-market period")?,
            fetched: Utc::now().timestamp(),
        })
    }
}

fn ymd(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
}

impl Market {
    /// Exchange holidays (full days closed) for 2026 and 2027.
    pub fn holiday(&self, d: chrono::NaiveDate) -> Option<&'static str> {
        let list: &[((i32, u32, u32), &str)] = match self {
            // NYSE / NASDAQ.
            Market::Us => &[
                ((2026, 1, 1), "New Year's Day"),
                ((2026, 1, 19), "Martin Luther King Jr. Day"),
                ((2026, 2, 16), "Presidents' Day"),
                ((2026, 4, 3), "Good Friday"),
                ((2026, 5, 25), "Memorial Day"),
                ((2026, 6, 19), "Juneteenth"),
                ((2026, 7, 3), "Independence Day (observed)"),
                ((2026, 9, 7), "Labor Day"),
                ((2026, 11, 26), "Thanksgiving"),
                ((2026, 12, 25), "Christmas Day"),
                ((2027, 1, 1), "New Year's Day"),
                ((2027, 1, 18), "Martin Luther King Jr. Day"),
                ((2027, 2, 15), "Presidents' Day"),
                ((2027, 3, 26), "Good Friday"),
                ((2027, 5, 31), "Memorial Day"),
                ((2027, 6, 18), "Juneteenth (observed)"),
                ((2027, 7, 5), "Independence Day (observed)"),
                ((2027, 9, 6), "Labor Day"),
                ((2027, 11, 25), "Thanksgiving"),
                ((2027, 12, 24), "Christmas Day (observed)"),
            ],
            Market::Asx => &[
                ((2026, 1, 1), "New Year's Day"),
                ((2026, 1, 26), "Australia Day"),
                ((2026, 4, 3), "Good Friday"),
                ((2026, 4, 6), "Easter Monday"),
                ((2026, 6, 8), "King's Birthday"),
                ((2026, 12, 25), "Christmas Day"),
                ((2026, 12, 28), "Boxing Day (observed)"),
                ((2027, 1, 1), "New Year's Day"),
                ((2027, 1, 26), "Australia Day"),
                ((2027, 3, 26), "Good Friday"),
                ((2027, 3, 29), "Easter Monday"),
                ((2027, 6, 14), "King's Birthday"),
                ((2027, 12, 27), "Christmas Day (observed)"),
                ((2027, 12, 28), "Boxing Day (observed)"),
            ],
        };
        list.iter().find(|((y, m, dd), _)| ymd(*y, *m, *dd) == d).map(|(_, n)| *n)
    }

    /// Is `d` (local market date) a trading day?
    pub fn trading_day(&self, d: chrono::NaiveDate) -> bool {
        use chrono::Datelike;
        !matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) && self.holiday(d).is_none()
    }

    /// Regular-session close on `d`, in local minutes (early closes before holidays).
    pub fn close_on(&self, d: chrono::NaiveDate) -> u32 {
        let early: &[(i32, u32, u32)] = match self {
            // 13:00 ET: day after Thanksgiving, Christmas Eve.
            Market::Us => &[(2026, 11, 27), (2026, 12, 24), (2027, 11, 26)],
            // 14:10 Sydney: Christmas Eve and New Year's Eve.
            Market::Asx => &[(2026, 12, 24), (2026, 12, 31), (2027, 12, 24), (2027, 12, 31)],
        };
        if early.iter().any(|(y, m, dd)| ymd(*y, *m, *dd) == d) {
            match self {
                Market::Us => 780,
                Market::Asx => 850,
            }
        } else {
            self.close_min()
        }
    }

    /// Regular-session close on the local market date of `t` (unix seconds), in local minutes:
    /// 13:00 ET on US early-close days, not 16:00.
    pub fn close_at(&self, t: i64) -> u32 {
        self.close_on(self.at(t).date_naive())
    }

    /// The day's sessions on a trading day `d`.
    pub fn sessions_on(&self, d: chrono::NaiveDate) -> Vec<Session> {
        if !self.trading_day(d) {
            return vec![];
        }
        let close = self.close_on(d);
        match self {
            Market::Us => vec![
                Session { name: "Pre-market", about: "Extended-hours trading before the open (thinner volume, wider spreads).", start: 240, end: 570 },
                Session { name: "Regular", about: "The main session on NYSE and NASDAQ.", start: 570, end: close },
                Session { name: "After hours", about: "Extended-hours trading after the close (thinner volume, wider spreads).", start: close, end: close + 240 },
            ],
            Market::Asx => vec![
                Session { name: "Pre-open", about: "Orders can be placed and changed, but nothing trades until the opening auction at 10:00.", start: 420, end: 600 },
                Session { name: "Regular", about: "Normal trading. Stocks open in a staggered auction from 10:00 to about 10:10.", start: 600, end: close },
                Session { name: "Post-close", about: "Closing auction (about 10 minutes after the close), then orders can be changed or cancelled until 17:00. No normal trading.", start: close, end: close + 60 },
            ],
        }
    }

    /// Where the market is at `now`, from the built-in timetable.
    pub fn status(&self, now: i64) -> Status {
        self.status_with(now, None)
    }

    /// Where the market is at `now`. When `live` holds today's periods from the exchange feed,
    /// today's sessions use those times (they already include holidays and early closes).
    pub fn status_with(&self, now: i64, live: Option<&LiveHours>) -> Status {
        use chrono::Timelike;
        let t = self.at(now);
        let d = t.date_naive();
        let m = t.hour() * 60 + t.minute();
        let mut sessions = self.sessions_on(d);
        let mut is_live = false;
        if let Some(l) = live {
            let mins = |x: i64| -> (chrono::NaiveDate, u32) {
                let t = self.at(x);
                (t.date_naive(), t.hour() * 60 + t.minute())
            };
            let (rd, rs) = mins(l.regular.0);
            let (_, re) = mins(l.regular.1);
            // Only trust the feed for today: after a session day ends it keeps reporting that day.
            if rd == d && re > rs {
                let (_, ps) = mins(l.pre.0);
                let (_, pe) = mins(l.pre.1);
                let (_, qs) = mins(l.post.0);
                let (_, qe) = mins(l.post.1);
                let base = self.sessions_on(d);
                let about = |i: usize, dflt: &'static str| base.get(i).map(|x| x.about).unwrap_or(dflt);
                let names = match self {
                    Market::Us => ["Pre-market", "Regular", "After hours"],
                    Market::Asx => ["Pre-open", "Regular", "Post-close"],
                };
                // ASX reports no post period; it runs to 17:00.
                let (qs, qe) = if qe > qs { (qs, qe) } else { (re, re.max(1020)) };
                let (ps, pe) = if pe > ps { (ps, pe) } else { (rs.saturating_sub(180), rs) };
                sessions = vec![
                    Session { name: names[0], about: about(0, ""), start: ps, end: pe },
                    Session { name: names[1], about: about(1, ""), start: rs, end: re },
                    Session { name: names[2], about: about(2, ""), start: qs, end: qe },
                ];
                is_live = true;
            }
        }
        let current = sessions.iter().position(|s| m >= s.start && m < s.end);
        use chrono::Datelike;
        let closed_reason = if sessions.is_empty() {
            Some(self.holiday(d).unwrap_or(if matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) { "Weekend" } else { "Closed" }))
        } else {
            None
        };
        let close_today = sessions.iter().find(|s| s.name == "Regular").map(|s| s.end).unwrap_or(self.close_min());
        let note = (!sessions.is_empty() && close_today + 15 < self.close_min()).then(|| {
            let c = close_today;
            format!("early close {}:{:02}", c / 60, c % 60)
        });
        // Next change: later today, else the first session of the next trading day.
        let at = |day: chrono::NaiveDate, min: u32| -> i64 {
            let naive = day.and_hms_opt(min / 60, min % 60, 0).expect("valid time");
            self.tz().from_local_datetime(&naive).earliest().map(|x| x.timestamp()).unwrap_or(now)
        };
        let mut next = None;
        for s in &sessions {
            if m < s.start {
                next = Some((format!("{} opens", s.name), at(d, s.start)));
                break;
            }
            if m < s.end {
                next = Some((format!("{} ends", s.name), at(d, s.end)));
                break;
            }
        }
        if next.is_none() {
            let mut day = d;
            for _ in 0..10 {
                day = day.succ_opt().unwrap_or(day);
                if let Some(s) = self.sessions_on(day).first() {
                    next = Some((format!("{} opens", s.name), at(day, s.start)));
                    break;
                }
            }
        }
        Status { market: *self, sessions, current, closed_reason, note, next, live: is_live }
    }
}

/// The key a stock goes by in the Quant Lab and its memory: "AAPL" for US stocks,
/// "BHP.AX" for ASX stocks (so the NYSE and ASX listings of BHP never mix).
/// Exchange prefixes tvscan understands in "EXCHANGE:SYMBOL" tickers.
const EXCHANGES: &[&str] = &["ASX", "NASDAQ", "NYSE", "AMEX", "NYSEARCA", "ARCA", "BATS", "CBOE", "OTC"];

/// A ticker in the "EXCHANGE:SYMBOL" order: "VAS:ASX" → "ASX:VAS", "AAPL:NASDAQ" → "NASDAQ:AAPL".
/// Upper-cased and trimmed; anything else is left as typed (so the US stock "ASX" stays "ASX").
pub fn canon(ticker: &str) -> String {
    let t = ticker.trim().trim_start_matches('$').to_ascii_uppercase();
    if let Some((a, b)) = t.split_once(':') {
        let (a, b) = (a.trim(), b.trim());
        if EXCHANGES.contains(&b) && !EXCHANGES.contains(&a) && !a.is_empty() {
            return format!("{b}:{a}");
        }
    }
    t
}

pub fn qsym(ticker: &str) -> String {
    // Futures go by Yahoo's key, "NQ=F", whichever way they were written.
    if let Some(f) = crate::futures::spec(ticker) {
        return f.key();
    }
    let t = canon(ticker);
    let bare = t.rsplit(':').next().unwrap_or(&t).trim().to_string();
    match Market::of(&t) {
        Market::Asx => format!("{}.AX", bare.trim_end_matches(".AX")),
        Market::Us => bare,
    }
}

/// TradingView ticker for a key or ticker: "BHP.AX" → "ASX:BHP"; others unchanged.
pub fn tv_ticker(sym: &str) -> String {
    // Futures: TradingView's continuous front month, "CME_MINI:NQ1!".
    if let Some(f) = crate::futures::spec(sym) {
        return f.tv();
    }
    let t = canon(sym);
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
        // Exchange written after the symbol.
        assert_eq!(canon("VAS:ASX"), "ASX:VAS");
        assert_eq!(canon(" gear:asx "), "ASX:GEAR");
        assert_eq!(canon("AAPL:NASDAQ"), "NASDAQ:AAPL");
        assert_eq!(canon("ASX:NAB"), "ASX:NAB");
        assert_eq!(Market::of("NDQ:ASX"), Market::Asx);
        assert_eq!(qsym("VAS:ASX"), "VAS.AX");
        assert_eq!(qsym("AAPL:NASDAQ"), "AAPL");
        // The US stock ASX (ASE Technology) is still a US stock.
        assert_eq!(qsym("ASX"), "ASX");
        assert_eq!(qsym("NYSE:ASX"), "ASX");
        assert_eq!(Market::of("NYSE:ASX"), Market::Us);
        assert_eq!(crate::scanner::bare("VAS:ASX"), "VAS");
        assert_eq!(crate::bars::yahoo_symbol("GEAR:ASX"), "GEAR.AX");
        // Futures.
        assert_eq!(qsym("MNQ"), "MNQ=F");
        assert_eq!(qsym("CME_MINI:NQ1!"), "NQ=F");
        assert_eq!(tv_ticker("NQ=F"), "CME_MINI:NQ1!");
        assert_eq!(Market::of("MNQ=F"), Market::Us);
        assert_eq!(crate::bars::yahoo_symbol("MNQ"), "MNQ=F");
        assert_eq!(crate::bars::yahoo_symbol("CME_MINI:MNQ1!"), "MNQ=F");
        assert_eq!(qsym("ES"), "ES");
    }

    #[test]
    fn market_status() {
        let ny = |y, mo, d, h, mi| Market::Us.tz().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp();
        let syd = |y, mo, d, h, mi| Market::Asx.tz().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp();
        let s = Market::Us.status(ny(2026, 12, 8, 5, 0));
        assert_eq!(s.current.map(|i| s.sessions[i].name), Some("Pre-market"));
        assert_eq!(s.next.as_ref().map(|n| n.0.as_str()), Some("Pre-market ends"));
        let s = Market::Us.status(ny(2026, 12, 25, 11, 0));
        assert_eq!(s.closed_reason, Some("Christmas Day"));
        assert_eq!(s.next.as_ref().map(|n| n.1), Some(ny(2026, 12, 28, 4, 0)));
        let s = Market::Us.status(ny(2026, 12, 24, 14, 0));
        assert_eq!(s.current.map(|i| s.sessions[i].name), Some("After hours"));
        assert!(s.note.is_some());
        let s = Market::Asx.status(syd(2026, 12, 9, 8, 0));
        assert_eq!(s.current.map(|i| s.sessions[i].name), Some("Pre-open"));
        let s = Market::Asx.status(syd(2026, 12, 12, 12, 0));
        assert_eq!(s.closed_reason, Some("Weekend"));
        // Live periods for today win over the timetable (e.g. an unscheduled early close).
        let live = LiveHours {
            pre: (ny(2026, 12, 8, 4, 0), ny(2026, 12, 8, 9, 30)),
            regular: (ny(2026, 12, 8, 9, 30), ny(2026, 12, 8, 13, 0)),
            post: (ny(2026, 12, 8, 13, 0), ny(2026, 12, 8, 17, 0)),
            fetched: 0,
        };
        let s = Market::Us.status_with(ny(2026, 12, 8, 14, 0), Some(&live));
        assert!(s.live);
        assert_eq!(s.current.map(|i| s.sessions[i].name), Some("After hours"));
        // Yesterday's periods are ignored.
        let s = Market::Us.status_with(ny(2026, 12, 9, 14, 0), Some(&live));
        assert!(!s.live);
        assert_eq!(s.current.map(|i| s.sessions[i].name), Some("Regular"));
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
