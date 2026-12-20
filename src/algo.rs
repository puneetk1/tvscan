//! Algo trading: a library of rule-based strategies, a backtester over the last one or two
//! years, and the decisions the auto-trader acts on.
//!
//! Daily strategies run on daily bars (with a year of extra history to warm up the
//! indicators). Intraday strategies run on hourly bars (Yahoo keeps 730 days of them) and are
//! always flat by the close. Results include a cost per side (spread, slippage and brokerage)
//! for the stock's market.

use crate::bars::{self, Bar};
use crate::indicators as ind;
use crate::market::{qsym, Market};
use anyhow::Result;
use chrono::{Datelike, NaiveDate, Timelike};
use futures::stream::{self, StreamExt};
use crate::fills::FillModel;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Tf {
    Daily,
    Hourly,
}

impl Tf {
    pub fn label(&self) -> &'static str {
        match self {
            Tf::Daily => "Daily bars · swing (days to weeks)",
            Tf::Hourly => "Hourly bars · intraday (flat by the close)",
        }
    }
    pub fn short(&self) -> &'static str {
        match self {
            Tf::Daily => "Swing",
            Tf::Hourly => "Intraday",
        }
    }
}

/// A strategy in the library, with a plain description of what it does.
#[derive(serde::Serialize)]
pub struct StratInfo {
    pub key: &'static str,
    pub name: &'static str,
    pub style: &'static str,
    pub tf: Tf,
    /// What the strategy is trying to catch, in plain words.
    pub what: &'static str,
    /// The exact entry and exit rules.
    pub rules: &'static str,
    /// Markets where it tends to work, and where it doesn't.
    pub best_in: &'static str,
}

pub const STRATEGIES: &[StratInfo] = &[
    StratInfo {
        key: "ema_trend",
        name: "EMA trend follower",
        style: "Trend following",
        tf: Tf::Daily,
        what: "Rides established trends: holds a stock while its short-term trend (20-day EMA) stays above its medium-term trend (50-day EMA), and shorts the mirror image.",
        rules: "Long when EMA20 > EMA50 and the close is above EMA20. Exit when the close falls below EMA50 or EMA20 crosses under EMA50. Short is the mirror. Safety stop 3 ATR.",
        best_in: "Strong trending stocks and markets. Gives back profits and takes small losses in sideways, choppy markets.",
    },
    StratInfo {
        key: "donchian",
        name: "20-day breakout (Turtle)",
        style: "Breakout",
        tf: Tf::Daily,
        what: "The classic Turtle-trader rule: buys a new 20-day high, because stocks making new highs tend to keep going, and sells a new 20-day low.",
        rules: "Long on a close above the prior 20-day high; exit on a close below the prior 10-day low. Short on a close below the 20-day low; exit above the 10-day high. Stop 2 ATR.",
        best_in: "Stocks starting big moves (earnings runs, sector rotations). Many small false breakouts in ranges; a few big winners pay for them.",
    },
    StratInfo {
        key: "rsi2",
        name: "RSI(2) pullback (Connors)",
        style: "Mean reversion",
        tf: Tf::Daily,
        what: "Buys sharp 1-3 day dips in stocks that are still in a long-term uptrend, and sells the bounce. High win rate, short holds.",
        rules: "Long when RSI(2) < 10 and the close is above the 200-day average; exit on a close above the 5-day average or after 10 days. Short when RSI(2) > 90 below the 200-day average. Safety stop 3.5 ATR.",
        best_in: "Large, liquid stocks and indexes in bull markets. Gets hurt when a dip turns into a crash, so the safety stop matters.",
    },
    StratInfo {
        key: "bollinger",
        name: "Bollinger band reversion",
        style: "Mean reversion",
        tf: Tf::Daily,
        what: "Buys when price is stretched below its lower Bollinger band (2 standard deviations) in an uptrend, and takes profit when it snaps back to the average.",
        rules: "Long on a close below the lower band (20, 2) with the close above the 200-day average; exit at the middle band or after 15 days. Short is the mirror above the upper band. Stop 2.5 ATR.",
        best_in: "Range-bound and steadily rising stocks. Weak when a stock breaks out and keeps riding the band.",
    },
    StratInfo {
        key: "macd",
        name: "MACD momentum",
        style: "Momentum",
        tf: Tf::Daily,
        what: "Joins a trend when momentum turns: MACD crossing above its signal line while price is above the 50-day EMA (and the mirror for shorts).",
        rules: "Long when MACD(12,26,9) crosses above its signal line and the close is above EMA50; exit when it crosses back below. Short is the mirror below EMA50. Stop 2.5 ATR.",
        best_in: "Stocks with clean swings. Late in fast reversals, and whipsaws in flat markets.",
    },
    StratInfo {
        key: "supertrend",
        name: "Supertrend (ATR trailing stop)",
        style: "Trend following",
        tf: Tf::Daily,
        what: "An ATR-based trailing stop that flips long or short when price closes through it, so it is always on the side of the current trend.",
        rules: "Supertrend(10, 3): long when the close flips above the line, short when it flips below; the line is the trailing stop. Safety stop 3 ATR.",
        best_in: "Trending stocks with big moves. Whipsaws when volatility is low and price chops around the line.",
    },
    StratInfo {
        key: "orb_1h",
        name: "Opening-hour breakout",
        style: "Intraday breakout",
        tf: Tf::Hourly,
        what: "The first hour sets the day's range. A break out of it with an hourly close often runs into the afternoon. One trade a day, flat by the close.",
        rules: "After the first hourly bar, long when an hourly bar closes above the first-hour high (stop at the first-hour low, target 2R); short below the first-hour low. Out at the close if neither is hit.",
        best_in: "Stocks in play (news, earnings, big volume). Fails on quiet days when price stays inside the range.",
    },
    StratInfo {
        key: "gap_go",
        name: "Gap and go",
        style: "Intraday momentum",
        tf: Tf::Hourly,
        what: "When a stock gaps more than 1% and the first hour holds the gap, buyers (or sellers) are in control: trade in the direction of the gap for the rest of the day.",
        rules: "Gap up > 1% and the first hour closes above its open: long at the next bar, stop below the first-hour low, target 2R. Gap down mirror for shorts. Flat by the close.",
        best_in: "News and earnings gaps with heavy volume. Weak when gaps fill (first hour reverses).",
    },
    StratInfo {
        key: "ibs",
        name: "IBS reversion (Internal Bar Strength)",
        style: "Mean reversion",
        tf: Tf::Daily,
        what: "IBS is where the close sits in the day's range (0 = at the low, 1 = at the high). Index stocks and ETFs that close near the day's low in an uptrend tend to bounce the next day or two.",
        rules: "Long when IBS < 0.2 and the close is above the 200-day average; exit when IBS > 0.7, on a close above the prior day's high, or after 5 days. Long only. Safety stop 3 ATR.",
        best_in: "Large NASDAQ stocks and QQQ in bull markets (tvscan's test, Dec 2026: profitable on 30 NASDAQ-100 stocks over 1 and 2 years, recommended over 2; no edge on ASX stocks). Fails in crashes, so the 200-day filter and the stop matter.",
    },
    StratInfo {
        key: "dbl7",
        name: "Double Seven (Connors)",
        style: "Mean reversion",
        tf: Tf::Daily,
        what: "From Connors & Alvarez's ETF research: buy when an uptrending stock closes at its lowest close of the last 7 days, sell when it closes at its highest of the last 7 days.",
        rules: "Long when the close is above the 200-day average and is the lowest close of the last 7 days; exit when the close is the highest of the last 7 days or after 10 days. Long only. Safety stop 3 ATR.",
        best_in: "Index ETFs and mega-cap stocks in long uptrends (tvscan's test, Dec 2026: profitable on 30 NASDAQ-100 stocks over 1 and 2 years; no edge on ASX stocks). Slow to get out when a pullback becomes a bear market.",
    },
    StratInfo {
        key: "tom",
        name: "Turn of the month",
        style: "Seasonal",
        tf: Tf::Daily,
        what: "Stock indexes have earned much of their return in the few days around the turn of the month (pay-day and fund inflows; Lakonishok & Smidt, Ariel, McConnell & Xu). Holds only for those days.",
        rules: "Buy at the open of the month's last trading day, sell at the close of the 3rd trading day of the next month (4 days in all). Long only, only when the close is above the 200-day average. Safety stop 3 ATR.",
        best_in: "Index ETFs and large, liquid US stocks (tvscan's test, Dec 2026: recommended on 30 NASDAQ-100 stocks over both 1 and 2 years; flat on ASX stocks). One trade a month per stock, in the market only ~20% of the time.",
    },
];

pub fn info(key: &str) -> Option<&'static StratInfo> {
    STRATEGIES.iter().find(|s| s.key == key)
}

/// What a strategy wants at the close of a bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sig {
    Long { stop: f64, target: Option<f64> },
    Short { stop: f64, target: Option<f64> },
    Exit,
    Hold,
}

/// Indicators for one stock on one timeframe, aligned with the bars.
pub struct Series {
    pub tf: Tf,
    pub mk: Market,
    pub bars: Vec<Bar>,
    c: Vec<f64>,
    ema20: Vec<f64>,
    ema50: Vec<f64>,
    sma5: Vec<f64>,
    sma200: Vec<f64>,
    rsi2: Vec<f64>,
    atr: Vec<f64>,
    macd: Vec<f64>,
    macd_sig: Vec<f64>,
    bb_mid: Vec<f64>,
    bb_up: Vec<f64>,
    bb_lo: Vec<f64>,
    st_line: Vec<f64>,
    st_long: Vec<bool>,
    hi20: Vec<f64>,
    lo20: Vec<f64>,
    hi10: Vec<f64>,
    lo10: Vec<f64>,
    // Hourly session data.
    pub day: Vec<NaiveDate>,
    first: Vec<bool>,
    last: Vec<bool>,
    or_hi: Vec<f64>,
    or_lo: Vec<f64>,
    or_open: Vec<f64>,
    or_close: Vec<f64>,
    prev_close: Vec<f64>,
    bar_idx: Vec<usize>,
}

fn prior(b: &[Bar], i: usize, n: usize, high: bool) -> f64 {
    if i < n {
        return f64::NAN;
    }
    let w = &b[i - n..i];
    if high {
        w.iter().map(|x| x.h).fold(f64::MIN, f64::max)
    } else {
        w.iter().map(|x| x.l).fold(f64::MAX, f64::min)
    }
}

fn supertrend(b: &[Bar], n: usize, k: f64) -> (Vec<f64>, Vec<bool>) {
    let atr = ind::atr(b, n);
    let len = b.len();
    let (mut line, mut up) = (vec![f64::NAN; len], vec![true; len]);
    let (mut fu, mut fl) = (f64::NAN, f64::NAN);
    for i in 0..len {
        if atr[i].is_nan() {
            continue;
        }
        let mid = (b[i].h + b[i].l) / 2.0;
        let (bu, bl) = (mid + k * atr[i], mid - k * atr[i]);
        let pc = if i > 0 { b[i - 1].c } else { b[i].c };
        fu = if fu.is_nan() || bu < fu || pc > fu { bu } else { fu };
        fl = if fl.is_nan() || bl > fl || pc < fl { bl } else { fl };
        let was_up = if i > 0 { up[i - 1] } else { true };
        let now_up = if was_up { b[i].c >= fl } else { b[i].c > fu };
        up[i] = now_up;
        line[i] = if now_up { fl } else { fu };
    }
    (line, up)
}

fn local(mk: Market, t: i64) -> (NaiveDate, u32) {
    let d = mk.at(t);
    (d.date_naive(), d.hour() * 60 + d.minute())
}

/// Keep regular-session hourly bars only, and drop a bar that is still forming.
fn session_hourly(b: &[Bar], mk: Market, now: i64) -> Vec<Bar> {
    b.iter()
        .copied()
        .filter(|x| {
            let (_, m) = local(mk, x.t);
            let close = mk.close_at(x.t);
            let end = (m + 60).min(close);
            m >= mk.open_min() && m < close && x.t + (end as i64 - m as i64) * 60 <= now
        })
        .collect()
}

/// Rebuild daily bars the data source left out (Yahoo sometimes has no close for a day, mostly
/// on ETFs) from that day's regular-session hourly bars: first open, highest high, lowest low,
/// last close, summed volume. Only days whose hourly bars reach the final hour of the session
/// are rebuilt, and only up to the latest finished session. Returns the dates filled.
pub fn fill_daily_from_hourly(daily: &mut Vec<Bar>, hourly: &[Bar], mk: Market, now: i64) -> Vec<NaiveDate> {
    let have: std::collections::HashSet<NaiveDate> = daily.iter().map(|b| mk.at(b.t).date_naive()).collect();
    let (today, now_m) = local(mk, now);
    let mut days: BTreeMap<NaiveDate, Vec<Bar>> = BTreeMap::new();
    for b in hourly {
        let (d, m) = local(mk, b.t);
        if m >= mk.open_min() && m < mk.close_on(d) && !have.contains(&d) && (d < today || now_m >= mk.close_on(today)) {
            days.entry(d).or_default().push(*b);
        }
    }
    let first = daily.first().map(|b| mk.at(b.t).date_naive());
    let mut filled = vec![];
    for (d, mut bs) in days {
        if first.map(|f| d < f).unwrap_or(false) {
            continue;
        }
        bs.sort_by_key(|b| b.t);
        let last_m = local(mk, bs[bs.len() - 1].t).1;
        // The session must be covered to its last hour, or the "close" would be a mid-day price.
        if last_m + 60 < mk.close_on(d) {
            continue;
        }
        daily.push(Bar {
            t: bs[0].t,
            o: bs[0].o,
            h: bs.iter().map(|b| b.h).fold(f64::MIN, f64::max),
            l: bs.iter().map(|b| b.l).fold(f64::MAX, f64::min),
            c: bs[bs.len() - 1].c,
            v: bs.iter().map(|b| b.v).sum(),
        });
        filled.push(d);
    }
    if !filled.is_empty() {
        daily.sort_by_key(|b| b.t);
    }
    filled
}

/// Drop today's daily bar while the market is still open (it is not a finished bar yet), and any
/// bar dated after today (futures start the next day's bar at 18:00 ET).
fn complete_daily(b: &[Bar], mk: Market, now: i64) -> Vec<Bar> {
    let n = mk.at(now);
    let today = n.date_naive();
    let open = n.hour() * 60 + n.minute() < mk.close_on(today);
    b.iter()
        .copied()
        .filter(|x| {
            let d = mk.at(x.t).date_naive();
            d < today || (d == today && !open)
        })
        .collect()
}

impl Series {
    pub fn new(tf: Tf, mk: Market, raw: &[Bar], now: i64) -> Series {
        let bars = match tf {
            Tf::Daily => complete_daily(raw, mk, now),
            Tf::Hourly => session_hourly(raw, mk, now),
        };
        let c = ind::closes(&bars);
        let n = bars.len();
        let bb = ind::bollinger(&c, 20, 2.0);
        let m = ind::macd(&c, 12, 26, 9);
        let (st_line, st_long) = supertrend(&bars, 10, 3.0);
        let mut s = Series {
            tf,
            mk,
            ema20: ind::ema(&c, 20),
            ema50: ind::ema(&c, 50),
            sma5: ind::sma(&c, 5),
            sma200: ind::sma(&c, 200),
            rsi2: ind::rsi(&c, 2),
            atr: ind::atr(&bars, 14),
            macd: m.macd,
            macd_sig: m.signal,
            bb_mid: bb.mid,
            bb_up: bb.upper,
            bb_lo: bb.lower,
            st_line,
            st_long,
            hi20: (0..n).map(|i| prior(&bars, i, 20, true)).collect(),
            lo20: (0..n).map(|i| prior(&bars, i, 20, false)).collect(),
            hi10: (0..n).map(|i| prior(&bars, i, 10, true)).collect(),
            lo10: (0..n).map(|i| prior(&bars, i, 10, false)).collect(),
            day: vec![],
            first: vec![false; n],
            last: vec![false; n],
            or_hi: vec![f64::NAN; n],
            or_lo: vec![f64::NAN; n],
            or_open: vec![f64::NAN; n],
            or_close: vec![f64::NAN; n],
            prev_close: vec![f64::NAN; n],
            bar_idx: vec![0; n],
            c,
            bars,
        };
        s.day = s.bars.iter().map(|b| local(mk, b.t).0).collect();
        if tf == Tf::Hourly {
            let now_day = mk.at(now).date_naive();
            let now_min = { let d = mk.at(now); d.hour() * 60 + d.minute() };
            let mut i = 0;
            let mut last_close = f64::NAN;
            while i < n {
                let d = s.day[i];
                let mut j = i;
                while j < n && s.day[j] == d {
                    j += 1;
                }
                let (h, l, o, c) = (s.bars[i].h, s.bars[i].l, s.bars[i].o, s.bars[i].c);
                for k in i..j {
                    s.or_hi[k] = h;
                    s.or_lo[k] = l;
                    s.or_open[k] = o;
                    s.or_close[k] = c;
                    s.prev_close[k] = last_close;
                    s.bar_idx[k] = k - i;
                }
                s.first[i] = true;
                // The day's last bar, unless it is today and the session is still running.
                let running = d == now_day && now_min < mk.close_min();
                if !running {
                    s.last[j - 1] = true;
                }
                last_close = s.bars[j - 1].c;
                i = j;
            }
        }
        s
    }

    pub fn len(&self) -> usize {
        self.bars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bars.is_empty()
    }

    pub fn atr_at(&self, i: usize) -> f64 {
        self.atr[i]
    }

    /// Is bar `i` the last bar of its session?
    pub fn last_of_day(&self, i: usize) -> bool {
        self.last[i]
    }

    /// Bars needed before a strategy can trade.
    fn warmup(&self) -> usize {
        match self.tf {
            Tf::Daily => 200,
            Tf::Hourly => 30,
        }
    }
}

/// Where the close sits in bar `i`'s range: 0 at the low, 1 at the high.
fn ibs(s: &Series, i: usize) -> f64 {
    let b = s.bars[i];
    if b.h > b.l {
        (b.c - b.l) / (b.h - b.l)
    } else {
        0.5
    }
}

fn next_weekday(d: NaiveDate) -> NaiveDate {
    let mut x = d.succ_opt().unwrap_or(d);
    while matches!(x.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
        x = x.succ_opt().unwrap_or(x);
    }
    x
}

/// Is `d` the second-last weekday of its month (so an order at its close fills on the last)?
fn second_last_weekday(d: NaiveDate) -> bool {
    let n1 = next_weekday(d);
    let n2 = next_weekday(n1);
    n1.month() == d.month() && n2.month() != n1.month()
}

/// Position context for [`decide`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PosCtx {
    /// 1 long, -1 short, 0 flat.
    pub pos: i8,
    pub bars_in: usize,
    pub traded_today: bool,
}

fn ok(x: &[f64]) -> bool {
    x.iter().all(|v| v.is_finite())
}

/// What strategy `key` wants at the close of bar `i`.
pub fn decide(key: &str, s: &Series, i: usize, p: PosCtx) -> Sig {
    if i < 1 || i >= s.len() {
        return Sig::Hold;
    }
    let c = s.c[i];
    let a = s.atr[i];
    if !a.is_finite() || a <= 0.0 {
        return Sig::Hold;
    }
    let long = |k: f64| Sig::Long { stop: c - k * a, target: None };
    let short = |k: f64| Sig::Short { stop: c + k * a, target: None };
    match key {
        "ema_trend" => {
            let (e20, e50) = (s.ema20[i], s.ema50[i]);
            if !ok(&[e20, e50]) {
                return Sig::Hold;
            }
            match p.pos {
                1 if c < e50 || e20 < e50 => Sig::Exit,
                -1 if c > e50 || e20 > e50 => Sig::Exit,
                0 if e20 > e50 && c > e20 && s.c[i - 1] <= s.ema20[i - 1].max(s.ema50[i - 1]) => long(3.0),
                0 if e20 < e50 && c < e20 && s.c[i - 1] >= s.ema20[i - 1].min(s.ema50[i - 1]) => short(3.0),
                _ => Sig::Hold,
            }
        }
        "donchian" => {
            let (h20, l20, h10, l10) = (s.hi20[i], s.lo20[i], s.hi10[i], s.lo10[i]);
            if !ok(&[h20, l20, h10, l10]) {
                return Sig::Hold;
            }
            match p.pos {
                1 if c < l10 => Sig::Exit,
                -1 if c > h10 => Sig::Exit,
                0 if c > h20 => long(2.0),
                0 if c < l20 => short(2.0),
                _ => Sig::Hold,
            }
        }
        "rsi2" => {
            let (r, s5, s200) = (s.rsi2[i], s.sma5[i], s.sma200[i]);
            if !ok(&[r, s5, s200]) {
                return Sig::Hold;
            }
            match p.pos {
                1 if c > s5 || p.bars_in >= 10 => Sig::Exit,
                -1 if c < s5 || p.bars_in >= 10 => Sig::Exit,
                0 if r < 10.0 && c > s200 => long(3.5),
                0 if r > 90.0 && c < s200 => short(3.5),
                _ => Sig::Hold,
            }
        }
        "bollinger" => {
            let (lo, mid, up, s200) = (s.bb_lo[i], s.bb_mid[i], s.bb_up[i], s.sma200[i]);
            if !ok(&[lo, mid, up, s200]) {
                return Sig::Hold;
            }
            match p.pos {
                1 if c >= mid || p.bars_in >= 15 => Sig::Exit,
                -1 if c <= mid || p.bars_in >= 15 => Sig::Exit,
                0 if c < lo && c > s200 => Sig::Long { stop: c - 2.5 * a, target: Some(mid) },
                0 if c > up && c < s200 => Sig::Short { stop: c + 2.5 * a, target: Some(mid) },
                _ => Sig::Hold,
            }
        }
        "macd" => {
            let (m, sg, pm, ps, e50) = (s.macd[i], s.macd_sig[i], s.macd[i - 1], s.macd_sig[i - 1], s.ema50[i]);
            if !ok(&[m, sg, pm, ps, e50]) {
                return Sig::Hold;
            }
            let up = pm <= ps && m > sg;
            let dn = pm >= ps && m < sg;
            match p.pos {
                1 if m < sg => Sig::Exit,
                -1 if m > sg => Sig::Exit,
                0 if up && c > e50 => long(2.5),
                0 if dn && c < e50 => short(2.5),
                _ => Sig::Hold,
            }
        }
        "supertrend" => {
            if !s.st_line[i].is_finite() || !s.st_line[i - 1].is_finite() {
                return Sig::Hold;
            }
            let (now, was) = (s.st_long[i], s.st_long[i - 1]);
            match p.pos {
                1 if !now => Sig::Exit,
                -1 if now => Sig::Exit,
                0 if now && !was => long(3.0),
                0 if !now && was => short(3.0),
                _ => Sig::Hold,
            }
        }
        "orb_1h" => {
            if p.pos != 0 || p.traded_today || s.bar_idx[i] == 0 || s.last[i] {
                return Sig::Hold;
            }
            let (h, l) = (s.or_hi[i], s.or_lo[i]);
            let risk = h - l;
            if !(risk > 0.0) {
                return Sig::Hold;
            }
            if c > h && s.c[i - 1] <= h {
                Sig::Long { stop: l, target: Some(c + 2.0 * (c - l)) }
            } else if c < l && s.c[i - 1] >= l {
                Sig::Short { stop: h, target: Some(c - 2.0 * (h - c)) }
            } else {
                Sig::Hold
            }
        }
        "gap_go" => {
            if p.pos != 0 || p.traded_today || s.bar_idx[i] != 0 || s.last[i] {
                return Sig::Hold;
            }
            let pc = s.prev_close[i];
            if !pc.is_finite() || pc <= 0.0 {
                return Sig::Hold;
            }
            let (o, h, l) = (s.bars[i].o, s.bars[i].h, s.bars[i].l);
            let gap = o / pc - 1.0;
            if gap > 0.01 && c > o && c - l > 0.0 {
                Sig::Long { stop: l, target: Some(c + 2.0 * (c - l)) }
            } else if gap < -0.01 && c < o && h - c > 0.0 {
                Sig::Short { stop: h, target: Some(c - 2.0 * (h - c)) }
            } else {
                Sig::Hold
            }
        }
        "ibs" => {
            let s200 = s.sma200[i];
            if !ok(&[s200]) {
                return Sig::Hold;
            }
            let v = ibs(s, i);
            match p.pos {
                1 if v > 0.7 || c > s.bars[i - 1].h || p.bars_in >= 5 => Sig::Exit,
                0 if v < 0.2 && c > s200 => long(3.0),
                _ => Sig::Hold,
            }
        }
        "dbl7" => {
            let s200 = s.sma200[i];
            if i < 7 || !ok(&[s200]) {
                return Sig::Hold;
            }
            let w = &s.c[i - 6..=i];
            let lo = w.iter().copied().fold(f64::MAX, f64::min);
            let hi = w.iter().copied().fold(f64::MIN, f64::max);
            match p.pos {
                1 if c >= hi || p.bars_in >= 10 => Sig::Exit,
                0 if c <= lo && c > s200 => long(3.0),
                _ => Sig::Hold,
            }
        }
        "tom" => {
            let s200 = s.sma200[i];
            if !ok(&[s200]) {
                return Sig::Hold;
            }
            match p.pos {
                1 if p.bars_in >= 4 => Sig::Exit,
                0 if second_last_weekday(s.day[i]) && c > s200 => long(3.0),
                _ => Sig::Hold,
            }
        }
        _ => Sig::Hold,
    }
}

// ───────────────────────────── backtest ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtTrade {
    pub symbol: String,
    pub long: bool,
    pub entry_t: i64,
    pub exit_t: i64,
    pub entry: f64,
    pub exit: f64,
    /// Return on the position after costs, in %.
    pub ret_pct: f64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BtResult {
    pub key: String,
    pub name: String,
    pub years: u32,
    pub symbols: Vec<String>,
    pub start: String,
    pub end: String,
    pub trades: usize,
    pub win_rate: f64,
    pub avg_trade_pct: f64,
    pub profit_factor: f64,
    pub total_ret_pct: f64,
    pub cagr_pct: f64,
    pub max_dd_pct: f64,
    pub sharpe: f64,
    /// Share of the time money was in a position.
    pub exposure_pct: f64,
    /// Buy and hold the same stocks over the same period.
    pub buy_hold_pct: f64,
    /// Return in the first two thirds of the period and in the last third (out of sample).
    pub first_part_pct: f64,
    pub last_part_pct: f64,
    /// Profitable in both parts, profit factor above 1.1 and enough trades.
    pub validated: bool,
    pub recommended: bool,
    pub long_trades: usize,
    pub short_trades: usize,
    /// Portfolio equity in $ (start = capital), sampled for the chart: (unix time, equity).
    pub equity: Vec<(i64, f64)>,
    pub last_trades: Vec<BtTrade>,
    pub per_symbol: Vec<(String, f64, usize)>,
    pub errors: Vec<String>,
}

impl BtResult {
    pub fn verdict(&self) -> String {
        if self.trades == 0 {
            return "No trades in this period.".into();
        }
        let vs = self.total_ret_pct - self.buy_hold_pct;
        let edge = if vs >= 0.0 { format!("beat buy-and-hold by {vs:.1} pts") } else { format!("trailed buy-and-hold by {:.1} pts", -vs) };
        let check = if self.validated {
            "Held up in the last third of the period too (out of sample)."
        } else if self.last_part_pct <= 0.0 {
            "Lost money in the most recent third of the period: not validated."
        } else {
            "Too few trades or too thin an edge to trust yet."
        };
        format!(
            "{:+.1}% over {} yr ({} trades, {:.0}% winners, max drawdown {:.1}%); {edge}. {check}",
            self.total_ret_pct, self.years, self.trades, self.win_rate * 100.0, self.max_dd_pct
        )
    }
}

/// Strategies whose target is a multiple of the risk: (key, multiple). Their target is set
/// from the actual entry price (the fill), not from the signal bar's close.
const R_TARGETS: &[(&str, f64)] = &[("orb_1h", 2.0), ("gap_go", 2.0)];

/// The target of an R-multiple strategy re-measured from the entry actually got; other
/// strategies' targets (price levels such as a Bollinger mid band) are kept.
/// Never a target on the wrong side of the fill (at or below it for a long, at or above for a
/// short): None then, and the live path skips the entry.
pub fn target_from_fill(key: &str, long: bool, fill: f64, stop: f64, target: Option<f64>) -> Option<f64> {
    let r = (fill - stop) * if long { 1.0 } else { -1.0 };
    let t = match R_TARGETS.iter().find(|(k, _)| *k == key) {
        Some((_, m)) if target.is_some() && r > 0.0 => Some(if long { fill + m * r } else { fill - m * r }),
        _ => target,
    };
    t.filter(|t| t.is_finite() && if long { *t > fill } else { *t < fill })
}

/// What kind of entry a strategy makes, for the time-of-day and regime rules.
pub fn kind(key: &str) -> crate::clock::StrategyKind {
    match info(key).map(|i| i.style) {
        Some("Mean reversion") => crate::clock::StrategyKind::MeanReversion,
        _ => crate::clock::StrategyKind::Momentum,
    }
}

/// A 5-minute ATR estimate from a bar series' ATR (random-walk scaling: an hour holds 12
/// five-minute bars, a US day 78), for stop slippage.
fn atr5_of(tf: Tf, atr: f64) -> f64 {
    match tf {
        Tf::Hourly => atr / 12f64.sqrt(),
        Tf::Daily => atr / 78f64.sqrt(),
    }
}

/// One symbol's run: trades and bar-by-bar equity multiplier (1.0 = start), from bar `from`.
/// `cost` is the market's cost per side (a fraction of the price); `fm` adds stop slippage
/// and the per-share commission.
fn sim_symbol(key: &str, s: &Series, from: usize, cost: f64, sym: &str, fm: &FillModel) -> (Vec<BtTrade>, Vec<(i64, f64)>, usize) {
    let mut trades = vec![];
    let mut curve = vec![];
    let mut eq = 1.0f64;
    let mut pos: i8 = 0;
    let (mut entry, mut stop, mut target, mut entry_t, mut bars_in) = (0.0, 0.0, None::<f64>, 0i64, 0usize);
    let mut pending: Option<Sig> = None;
    let mut traded_day: Option<NaiveDate> = None;
    let mut in_pos_bars = 0usize;
    let intraday = s.tf == Tf::Hourly;
    let n = s.len();
    let start = from.max(s.warmup()).min(n);
    let mk = s.mk;
    let close = |trades: &mut Vec<BtTrade>, eq: &mut f64, pos: i8, entry: f64, entry_t: i64, px: f64, t: i64, why: &str| {
        let gross = if pos > 0 { px / entry - 1.0 } else { 1.0 - px / entry };
        let r = gross - 2.0 * cost - fm.commission_frac(mk, entry) - fm.commission_per_share(mk, px) / entry;
        *eq *= 1.0 + r;
        trades.push(BtTrade { symbol: sym.into(), long: pos > 0, entry_t, exit_t: t, entry, exit: px, ret_pct: r * 100.0, reason: why.into() });
    };
    for i in start..n {
        let b = s.bars[i];
        // Fill an entry decided at the previous close, at this bar's open.
        if let Some(sig) = pending.take() {
            let same_day = !intraday || s.day[i] == s.day[i - 1];
            match sig {
                Sig::Long { stop: st, target: tg } if same_day && b.o > st => {
                    pos = 1;
                    entry = b.o;
                    stop = st;
                    target = target_from_fill(key, true, b.o, st, tg);
                    entry_t = b.t;
                    bars_in = 0;
                }
                Sig::Short { stop: st, target: tg } if same_day && b.o < st => {
                    pos = -1;
                    entry = b.o;
                    stop = st;
                    target = target_from_fill(key, false, b.o, st, tg);
                    entry_t = b.t;
                    bars_in = 0;
                }
                _ => {}
            }
        }
        // Stop and target inside the bar (stop first when both are touched). The stop counts on
        // the entry bar too, on its high/low; the target on the entry bar only on a close
        // through it (the bar's extreme may have printed before the fill), from the next bar on
        // its high/low. Stops fill with slippage.
        if pos != 0 {
            in_pos_bars += 1;
            let entry_bar = entry_t == b.t;
            let slip = fm.stop_slip(mk.tick(stop), atr5_of(s.tf, s.atr[i]));
            let hit = if pos > 0 {
                if b.l <= stop {
                    Some((fm.stop_fill(true, stop, b.o, slip), "stop"))
                } else {
                    target.filter(|tg| if entry_bar { b.c >= *tg } else { b.h >= *tg }).map(|tg| (b.o.max(tg), "target"))
                }
            } else if b.h >= stop {
                Some((fm.stop_fill(false, stop, b.o, slip), "stop"))
            } else {
                target.filter(|tg| if entry_bar { b.c <= *tg } else { b.l <= *tg }).map(|tg| (b.o.min(tg), "target"))
            };
            if let Some((px, why)) = hit {
                close(&mut trades, &mut eq, pos, entry, entry_t, px, b.t, why);
                pos = 0;
            }
        }
        // Decide at the close.
        if pos != 0 {
            bars_in += 1;
            let sig = decide(key, s, i, PosCtx { pos, bars_in, traded_today: true });
            if sig == Sig::Exit || (intraday && s.last[i]) || i + 1 == n {
                let why = if sig == Sig::Exit { "exit signal" } else if intraday && s.last[i] { "flat at the close" } else { "end of test" };
                close(&mut trades, &mut eq, pos, entry, entry_t, b.c, b.t, why);
                pos = 0;
            }
        } else if i + 1 < n {
            let traded_today = intraday && traded_day == Some(s.day[i]);
            let sig = decide(key, s, i, PosCtx { pos: 0, bars_in: 0, traded_today });
            if matches!(sig, Sig::Long { .. } | Sig::Short { .. }) {
                pending = Some(sig);
                if intraday {
                    traded_day = Some(s.day[i]);
                }
            }
        }
        // Mark to market.
        let m = if pos > 0 { eq * (b.c / entry) } else if pos < 0 { eq * (2.0 - b.c / entry) } else { eq };
        curve.push((b.t, m));
    }
    (trades, curve, in_pos_bars)
}

/// Start index of the test window: the first bar on or after `years` ago.
fn window_start(s: &Series, years: u32, now: i64) -> usize {
    let from = now - years as i64 * 365 * 86_400;
    s.bars.iter().position(|b| b.t >= from).unwrap_or(s.len())
}

/// Price history for a strategy's timeframe: 3 years of daily bars (1 year of warm-up), or 730
/// days of hourly bars.
pub async fn history(http: &reqwest::Client, sym: &str, tf: Tf) -> Result<Vec<Bar>> {
    match tf {
        Tf::Daily => bars::fetch_range(http, sym, "1d", "3y").await,
        Tf::Hourly => bars::fetch_range(http, sym, "60m", "730d").await,
    }
}

/// Bars per (symbol, timeframe), fetched once and shared by every strategy in a backtest.
pub type BarSet = HashMap<(String, Tf), Result<Vec<Bar>, String>>;

pub async fn load_bars(http: &reqwest::Client, symbols: &[String], tfs: &[Tf]) -> BarSet {
    let jobs: Vec<(String, Tf)> = symbols.iter().flat_map(|s| tfs.iter().map(move |t| (qsym(s), *t))).collect();
    stream::iter(jobs)
        .map(|(s, tf)| async move {
            let r = history(http, &s, tf).await.map_err(|e| format!("{e:#}"));
            ((s, tf), r)
        })
        .buffer_unordered(6)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

/// Backtest one strategy on several stocks over the last `years`, splitting `capital` evenly.
pub fn backtest(key: &str, data: &BarSet, symbols: &[String], years: u32, capital: f64, now: i64) -> BtResult {
    let Some(si) = info(key) else { return BtResult { key: key.into(), errors: vec!["unknown strategy".into()], ..Default::default() } };
    let mut res = BtResult { key: key.into(), name: si.name.into(), years, ..Default::default() };
    let syms: Vec<String> = symbols.iter().map(|s| qsym(s)).collect();
    let mut curves: Vec<Vec<(i64, f64)>> = vec![];
    let mut all: Vec<BtTrade> = vec![];
    let mut bh = vec![];
    let (mut bars_total, mut bars_in) = (0usize, 0usize);
    for sym in &syms {
        let raw = match data.get(&(sym.clone(), si.tf)) {
            Some(Ok(b)) => b,
            Some(Err(e)) => {
                res.errors.push(format!("{sym}: {e}"));
                continue;
            }
            None => continue,
        };
        let s = Series::new(si.tf, Market::of(sym), raw, now);
        let from = window_start(&s, years, now);
        if s.len() < s.warmup() + 20 || from + 20 >= s.len() {
            res.errors.push(format!("{sym}: not enough history"));
            continue;
        }
        let (trades, curve, inb) = sim_symbol(key, &s, from, Market::of(sym).cost(), sym, &FillModel::default());
        bars_total += curve.len();
        bars_in += inb;
        let first = s.bars[from.max(s.warmup()).min(s.len() - 1)].c;
        let last = s.bars[s.len() - 1].c;
        bh.push(last / first - 1.0);
        let sym_ret = curve.last().map(|x| x.1 - 1.0).unwrap_or(0.0) * 100.0;
        res.per_symbol.push((sym.clone(), sym_ret, trades.len()));
        all.extend(trades);
        res.symbols.push(sym.clone());
        curves.push(curve);
    }
    if curves.is_empty() {
        return res;
    }
    // Combine: every stock gets an equal slice of the capital; equity is the sum of the slices.
    let slice = capital / curves.len() as f64;
    let mut times: Vec<i64> = curves.iter().flat_map(|c| c.iter().map(|x| x.0)).collect();
    times.sort_unstable();
    times.dedup();
    let mut idx = vec![0usize; curves.len()];
    let mut lastv = vec![1.0f64; curves.len()];
    let mut eq: Vec<(i64, f64)> = Vec::with_capacity(times.len());
    for t in &times {
        for (k, c) in curves.iter().enumerate() {
            while idx[k] < c.len() && c[idx[k]].0 <= *t {
                lastv[k] = c[idx[k]].1;
                idx[k] += 1;
            }
        }
        eq.push((*t, lastv.iter().map(|v| v * slice).sum()));
    }
    let end_eq = eq.last().map(|x| x.1).unwrap_or(capital);
    res.total_ret_pct = (end_eq / capital - 1.0) * 100.0;
    let span_days = ((eq.last().unwrap().0 - eq[0].0) as f64 / 86_400.0).max(1.0);
    res.cagr_pct = ((end_eq / capital).max(1e-9).powf(365.0 / span_days) - 1.0) * 100.0;
    let (mut peak, mut dd) = (capital, 0.0f64);
    for (_, v) in &eq {
        peak = peak.max(*v);
        dd = dd.max((peak - v) / peak);
    }
    res.max_dd_pct = dd * 100.0;
    // Daily returns for the Sharpe ratio.
    let mut daily: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    for (t, v) in &eq {
        if let Some(d) = chrono::DateTime::from_timestamp(*t, 0) {
            daily.insert(d.date_naive(), *v);
        }
    }
    let dv: Vec<f64> = daily.values().copied().collect();
    let rets: Vec<f64> = dv.windows(2).map(|w| w[1] / w[0] - 1.0).collect();
    if rets.len() > 5 {
        let m = rets.iter().sum::<f64>() / rets.len() as f64;
        let sd = (rets.iter().map(|r| (r - m).powi(2)).sum::<f64>() / (rets.len() - 1) as f64).sqrt();
        res.sharpe = if sd > 0.0 { m / sd * 252f64.sqrt() } else { 0.0 };
    }
    // First two thirds vs last third.
    let cut_t = eq[0].0 + ((eq.last().unwrap().0 - eq[0].0) as f64 * 2.0 / 3.0) as i64;
    let cut_v = eq.iter().take_while(|x| x.0 <= cut_t).last().map(|x| x.1).unwrap_or(capital);
    res.first_part_pct = (cut_v / capital - 1.0) * 100.0;
    res.last_part_pct = (end_eq / cut_v - 1.0) * 100.0;
    all.sort_by_key(|t| t.exit_t);
    res.trades = all.len();
    res.long_trades = all.iter().filter(|t| t.long).count();
    res.short_trades = res.trades - res.long_trades;
    let wins = all.iter().filter(|t| t.ret_pct > 0.0).count();
    res.win_rate = if res.trades > 0 { wins as f64 / res.trades as f64 } else { 0.0 };
    res.avg_trade_pct = if res.trades > 0 { all.iter().map(|t| t.ret_pct).sum::<f64>() / res.trades as f64 } else { 0.0 };
    let gw: f64 = all.iter().filter(|t| t.ret_pct > 0.0).map(|t| t.ret_pct).sum();
    let gl: f64 = -all.iter().filter(|t| t.ret_pct < 0.0).map(|t| t.ret_pct).sum::<f64>();
    res.profit_factor = if gl > 0.0 { gw / gl } else if gw > 0.0 { 99.0 } else { 0.0 };
    res.exposure_pct = if bars_total > 0 { bars_in as f64 / bars_total as f64 * 100.0 } else { 0.0 };
    res.buy_hold_pct = if bh.is_empty() { 0.0 } else { bh.iter().sum::<f64>() / bh.len() as f64 * 100.0 };
    let min_trades = (6 * years as usize).max(8);
    res.validated = res.trades >= min_trades && res.first_part_pct > 0.0 && res.last_part_pct > 0.0 && res.profit_factor >= 1.1;
    let fmt = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    res.start = fmt(eq[0].0);
    res.end = fmt(eq.last().unwrap().0);
    res.last_trades = all.iter().rev().take(25).cloned().collect();
    // Keep the chart light.
    let step = (eq.len() / 500).max(1);
    res.equity = eq.iter().step_by(step).copied().collect();
    if let Some(l) = eq.last() {
        if res.equity.last() != Some(l) {
            res.equity.push(*l);
        }
    }
    res
}

/// Backtest every strategy in `keys`, mark the recommended ones (validated, best risk-adjusted
/// return, at most three) and return them best first.
pub async fn backtest_all(http: &reqwest::Client, keys: &[String], symbols: &[String], years: u32, capital: f64) -> Vec<BtResult> {
    let mut tfs: Vec<Tf> = keys.iter().filter_map(|k| info(k).map(|s| s.tf)).collect();
    tfs.sort_by_key(|t| *t as u8);
    tfs.dedup();
    let data = load_bars(http, symbols, &tfs).await;
    let now = chrono::Utc::now().timestamp();
    let mut out: Vec<BtResult> = keys.iter().map(|k| backtest(k, &data, symbols, years, capital, now)).collect();
    rank(&mut out);
    for r in &out {
        crate::store::record(
            "backtest",
            "",
            "",
            &serde_json::json!({
                "strategy": r.key, "symbols": r.symbols, "years": r.years, "capital": capital, "start": r.start, "end": r.end,
                "return_pct": r.total_ret_pct, "buy_hold_pct": r.buy_hold_pct, "trades": r.trades, "win_rate": r.win_rate,
                "profit_factor": r.profit_factor, "max_dd_pct": r.max_dd_pct, "sharpe": r.sharpe,
                "first_part_pct": r.first_part_pct, "last_part_pct": r.last_part_pct, "validated": r.validated, "recommended": r.recommended,
                "per_symbol": r.per_symbol,
            }),
        );
    }
    out
}

/// Sort best first and mark up to three validated strategies as recommended.
pub fn rank(out: &mut [BtResult]) {
    let score = |r: &BtResult| r.sharpe + if r.validated { 10.0 } else { 0.0 } + if r.trades == 0 { -100.0 } else { 0.0 };
    out.sort_by(|a, b| score(b).partial_cmp(&score(a)).unwrap_or(std::cmp::Ordering::Equal));
    let mut n = 0;
    for r in out.iter_mut() {
        r.recommended = r.validated && r.sharpe > 0.3 && n < 3;
        if r.recommended {
            n += 1;
        }
    }
}

// ───────────────────────────── live decisions ─────────────────────────────

/// A strategy's decision on the latest finished bar of a stock.
#[derive(Debug, Clone)]
pub struct LiveSig {
    pub key: String,
    pub symbol: String,
    pub sig: Sig,
    /// Unix time of the bar the decision was made on (act once per bar).
    pub bar_t: i64,
    pub close: f64,
    pub atr: f64,
    /// Does the strategy want to be long (1), short (-1) or flat (0) right now?
    pub state: i8,
}

/// Replays the strategy over the recent bars to know whether it would be in a position now,
/// then reports what it wants on the latest finished bar.
pub fn live(key: &str, s: &Series) -> Option<LiveSig> {
    let n = s.len();
    if n < s.warmup() + 2 {
        return None;
    }
    let from = n.saturating_sub(if s.tf == Tf::Hourly { 7 * 40 } else { 250 });
    let (trades, curve, _) = sim_symbol(key, s, from, 0.0, "", &FillModel::frictionless());
    let _ = curve;
    // Position state at the end of the replay: the last trade ended on the last bar only when
    // the replay closed it for "end of test".
    let state = trades
        .last()
        .filter(|t| t.reason == "end of test" && t.exit_t == s.bars[n - 1].t)
        .map(|t| if t.long { 1 } else { -1 })
        .unwrap_or(0);
    let i = n - 1;
    let sig = decide(key, s, i, PosCtx { pos: 0, bars_in: 0, traded_today: false });
    Some(LiveSig { key: key.into(), symbol: String::new(), sig, bar_t: s.bars[i].t, close: s.bars[i].c, atr: s.atr[i], state })
}

/// Is `t` (unix) inside the regular session of `mk`, at least `after_open` minutes after the
/// open and `before_close` minutes before the close, on a weekday?
/// Where a market is in its trading day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Phase {
    Closed,
    /// US 4:00–9:30 ET.
    Pre,
    Regular,
    /// US 16:00–20:00 ET.
    Post,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Closed => "closed",
            Phase::Pre => "pre-market",
            Phase::Regular => "regular session",
            Phase::Post => "after hours",
        }
    }
    pub fn extended(self) -> bool {
        matches!(self, Phase::Pre | Phase::Post)
    }
}

/// The market's phase at `t` (unix seconds). Only US stocks have pre-market and after-hours.
pub fn phase(mk: Market, t: i64) -> Phase {
    let d = mk.at(t);
    if !mk.trading_day(d.date_naive()) {
        return Phase::Closed;
    }
    let close = mk.close_on(d.date_naive());
    let m = d.hour() * 60 + d.minute();
    if m >= mk.open_min() && m < close {
        Phase::Regular
    } else if mk == Market::Us && (240..mk.open_min()).contains(&m) {
        Phase::Pre
    } else if mk == Market::Us && m >= close && m < close + 240 {
        Phase::Post
    } else {
        Phase::Closed
    }
}

/// When the algo can next trade this market: (what opens, unix time). `ext` = extended hours on.
pub fn next_session(mk: Market, t: i64, ext: bool) -> Option<(Phase, i64)> {
    let ok = |ph: Phase| ph == Phase::Regular || (ext && ph.extended());
    let mut x = t - t.rem_euclid(60) + 60;
    let cur = phase(mk, t);
    let mut prev = cur;
    for _ in 0..(5 * 24 * 60) {
        let ph = phase(mk, x);
        if ph != prev && ok(ph) && !(ok(cur) && ph == cur) {
            return Some((ph, x));
        }
        prev = ph;
        x += 60;
    }
    None
}

/// What a strategy sees on bar `i` right now, in plain words, and how far it is from a signal.
pub fn explain(key: &str, s: &Series, i: usize) -> String {
    if i < 1 || i >= s.len() {
        return "not enough price history yet".into();
    }
    let px = |v: f64| crate::quant::fmt_px(v);
    let pct = |a: f64, b: f64| if b != 0.0 { (a / b - 1.0) * 100.0 } else { 0.0 };
    let c = s.c[i];
    match key {
        "ema_trend" => {
            let (e20, e50) = (s.ema20[i], s.ema50[i]);
            if !ok(&[e20, e50]) {
                return "warming up".into();
            }
            let trend = if e20 > e50 { "uptrend (EMA20 above EMA50)" } else { "downtrend (EMA20 below EMA50)" };
            format!("close {} · EMA20 {} · EMA50 {} · {trend}. Fires when the close crosses back over EMA20 in the trend's direction.", px(c), px(e20), px(e50))
        }
        "donchian" => {
            let (h, l) = (s.hi20[i], s.lo20[i]);
            if !ok(&[h, l]) {
                return "warming up".into();
            }
            format!("close {} · 20-day high {} ({:+.1}% away) · 20-day low {} ({:+.1}% away). Long on a close above the high, short below the low.", px(c), px(h), pct(h, c), px(l), pct(l, c))
        }
        "rsi2" => {
            let (r, m) = (s.rsi2[i], s.sma200[i]);
            if !ok(&[r, m]) {
                return "warming up (needs 200 days)".into();
            }
            let side = if c > m { "above" } else { "below" };
            let need = if c > m { "long when RSI(2) drops under 10" } else { "short when RSI(2) rises over 90" };
            format!("RSI(2) {r:.0} · close {} is {side} the 200-day average {}: {need}.", px(c), px(m))
        }
        "bollinger" => {
            let (lo, mid, up, m) = (s.bb_lo[i], s.bb_mid[i], s.bb_up[i], s.sma200[i]);
            if !ok(&[lo, mid, up, m]) {
                return "warming up (needs 200 days)".into();
            }
            let need = if c > m { format!("long on a close under the lower band ({:+.1}% away)", pct(lo, c)) } else { format!("short on a close over the upper band ({:+.1}% away)", pct(up, c)) };
            format!("close {} · bands {} / {} / {} · {need}.", px(c), px(lo), px(mid), px(up))
        }
        "macd" => {
            let (m, sg, e50) = (s.macd[i], s.macd_sig[i], s.ema50[i]);
            if !ok(&[m, sg, e50]) {
                return "warming up".into();
            }
            format!("MACD {m:.2} vs signal {sg:.2} ({}) · close {} EMA50. Fires on a cross in the direction of the EMA50 side.", if m > sg { "above" } else { "below" }, if c > e50 { "above" } else { "below" })
        }
        "supertrend" => {
            let l = s.st_line[i];
            if !l.is_finite() {
                return "warming up".into();
            }
            let up = s.st_long[i];
            format!(
                "trend {} · Supertrend line {} ({:+.1}% from close {}). A {} fires when the close crosses the line.",
                if up { "UP" } else { "DOWN" },
                px(l),
                pct(l, c),
                px(c),
                if up { "SHORT" } else { "LONG" }
            )
        }
        "orb_1h" => {
            let (h, l) = (s.or_hi[i], s.or_lo[i]);
            if !ok(&[h, l]) {
                return "waiting for today's first hour".into();
            }
            format!("first-hour range {} – {} · last hourly close {}. Long on a close above, short below.", px(l), px(h), px(c))
        }
        "gap_go" => {
            let pc = s.prev_close[i];
            if !pc.is_finite() || pc <= 0.0 {
                return "waiting for today's first hour".into();
            }
            format!("today's gap {:+.1}% (needs more than ±1% and the first hour holding it).", pct(s.bars[i].o, pc))
        }
        "ibs" => {
            let m = s.sma200[i];
            if !ok(&[m]) {
                return "warming up (needs 200 days)".into();
            }
            if c > m {
                format!("IBS {:.2} (close in the day's range, 0 = low) · close {} above the 200-day average {}: long when IBS closes under 0.20.", ibs(s, i), px(c), px(m))
            } else {
                format!("IBS {:.2} · close {} is below the 200-day average {}: no trades until it is back above.", ibs(s, i), px(c), px(m))
            }
        }
        "dbl7" => {
            let m = s.sma200[i];
            if i < 7 || !ok(&[m]) {
                return "warming up (needs 200 days)".into();
            }
            let lo = s.c[i - 6..=i].iter().copied().fold(f64::MAX, f64::min);
            if c > m {
                format!("close {} · lowest close of 7 days {} ({:+.1}% away) · above the 200-day average: long on a close at a new 7-day low.", px(c), px(lo), pct(lo, c))
            } else {
                format!("close {} is below the 200-day average {}: no trades until it is back above.", px(c), px(m))
            }
        }
        "tom" => {
            let d = s.day[i];
            let mut x = d;
            let mut n = 0;
            while !second_last_weekday(x) && n < 40 {
                x = next_weekday(x);
                n += 1;
            }
            format!("next entry: the close of {} (in the market for the month's last day and the first 3 of the next){}.", x.format("%a %d %b"), if c > s.sma200[i] { "" } else { ", if the close is above the 200-day average by then" })
        }
        _ => String::new(),
    }
}

/// One side a strategy is set up to trade next: roughly where it gets in, its stop and target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Leg {
    pub long: bool,
    pub entry: f64,
    pub stop: f64,
    pub target: Option<f64>,
    /// The entry is the current close (the trigger is an indicator, not a price level).
    pub approx: bool,
}

/// The trade(s) strategy `key` is set up for after bar `i`, and how it gets out.
pub fn plan(key: &str, s: &Series, i: usize) -> (Vec<Leg>, String) {
    if i < 1 || i >= s.len() {
        return (vec![], String::new());
    }
    let px = |v: f64| crate::quant::fmt_px(v);
    let c = s.c[i];
    let a = s.atr[i];
    if !a.is_finite() || a <= 0.0 {
        return (vec![], String::new());
    }
    let leg = |long: bool, entry: f64, k: f64, target: Option<f64>, approx: bool| Leg {
        long,
        entry,
        stop: if long { entry - k * a } else { entry + k * a },
        target,
        approx,
    };
    match key {
        "ema_trend" => {
            let (e20, e50) = (s.ema20[i], s.ema50[i]);
            if !ok(&[e20, e50]) {
                return (vec![], String::new());
            }
            let long = e20 > e50;
            // Re-entry when the close crosses back over EMA20 in the trend's direction.
            let entry = if long { e20.max(c) } else { e20.min(c) };
            (vec![leg(long, entry, 3.0, None, false)], format!("exits on a close through EMA50 ({})", px(e50)))
        }
        "donchian" => {
            let (h20, l20, h10, l10) = (s.hi20[i], s.lo20[i], s.hi10[i], s.lo10[i]);
            if !ok(&[h20, l20, h10, l10]) {
                return (vec![], String::new());
            }
            (
                vec![leg(true, h20, 2.0, None, false), leg(false, l20, 2.0, None, false)],
                format!("exits a long under the 10-day low ({}), a short over the 10-day high ({})", px(l10), px(h10)),
            )
        }
        "rsi2" => {
            let (s5, s200) = (s.sma5[i], s.sma200[i]);
            if !ok(&[s5, s200]) {
                return (vec![], String::new());
            }
            (vec![leg(c > s200, c, 3.5, None, true)], format!("exits on a close back across the 5-day average ({}) or after 10 days", px(s5)))
        }
        "bollinger" => {
            let (lo, mid, up, s200) = (s.bb_lo[i], s.bb_mid[i], s.bb_up[i], s.sma200[i]);
            if !ok(&[lo, mid, up, s200]) {
                return (vec![], String::new());
            }
            let l = if c > s200 { leg(true, lo.min(c), 2.5, Some(mid), false) } else { leg(false, up.max(c), 2.5, Some(mid), false) };
            (vec![l], format!("target the middle band ({}), or out after 15 days", px(mid)))
        }
        "macd" => {
            let e50 = s.ema50[i];
            if !ok(&[e50]) {
                return (vec![], String::new());
            }
            (vec![leg(c > e50, c, 2.5, None, true)], "exits when MACD crosses back over its signal line".into())
        }
        "supertrend" => {
            let line = s.st_line[i];
            if !line.is_finite() {
                return (vec![], String::new());
            }
            // An UP trend flips to a short when the close drops under the line, and vice versa.
            let long = !s.st_long[i];
            (vec![leg(long, line, 3.0, None, false)], "exits when the Supertrend flips back (a trailing line)".into())
        }
        "orb_1h" => {
            let (h, l) = (s.or_hi[i], s.or_lo[i]);
            if !ok(&[h, l]) || h <= l {
                return (vec![], "waits for today's first hour".into());
            }
            (
                vec![
                    Leg { long: true, entry: h, stop: l, target: Some(h + 2.0 * (h - l)), approx: false },
                    Leg { long: false, entry: l, stop: h, target: Some(l - 2.0 * (h - l)), approx: false },
                ],
                "target 2× the risk, flat before the close".into(),
            )
        }
        "gap_go" => {
            let pc = s.prev_close[i];
            if !pc.is_finite() || pc <= 0.0 {
                return (vec![], "waits for today's first hour".into());
            }
            let (o, h, l) = (s.bars[i].o, s.bars[i].h, s.bars[i].l);
            let long = o >= pc;
            let stop = if long { l } else { h };
            let r = (c - stop).abs();
            (vec![Leg { long, entry: c, stop, target: Some(if long { c + 2.0 * r } else { c - 2.0 * r }), approx: true }], "target 2× the risk, flat before the close".into())
        }
        "ibs" => (vec![leg(true, c, 3.0, None, true)], format!("exits when IBS > 0.7, on a close above {} (today's high), or after 5 days", px(s.bars[i].h))),
        "dbl7" => (vec![leg(true, c, 3.0, None, true)], "exits on a close at the highest close of 7 days, or after 10 days".into()),
        "tom" => (vec![leg(true, c, 3.0, None, true)], "exits at the close of the 3rd trading day of the next month".into()),
        _ => (vec![], String::new()),
    }
}

pub fn in_session(mk: Market, t: i64, after_open: u32, before_close: u32) -> bool {
    let d = mk.at(t);
    if !mk.trading_day(d.date_naive()) {
        return false;
    }
    let m = d.hour() * 60 + d.minute();
    m >= mk.open_min() + after_open && m + before_close < mk.close_on(d.date_naive())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_hourly_bar_before_an_early_close_counts_once_the_session_ends() {
        use chrono::TimeZone;
        let ny = |h: u32, mi: u32| chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, 24, h, mi, 0).unwrap().timestamp();
        let bar = |t: i64| Bar { t, o: 1.0, h: 1.0, l: 1.0, c: 1.0, v: 1.0 };
        let raw: Vec<Bar> = [(9, 30), (10, 30), (11, 30), (12, 30)].iter().map(|(h, m)| bar(ny(*h, *m))).collect();
        // 13:05 on Christmas Eve: the 12:30 bar ended at the 13:00 close and is finished.
        assert_eq!(session_hourly(&raw, Market::Us, ny(13, 5)).len(), 4);
        // 12:45: it is still forming.
        assert_eq!(session_hourly(&raw, Market::Us, ny(12, 45)).len(), 3);
    }

    fn bars_from(closes: &[f64], start: i64, step: i64) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(k, c)| Bar { t: start + k as i64 * step, o: *c, h: c * 1.01, l: c * 0.99, c: *c, v: 1e6 })
            .collect()
    }

    #[test]
    fn sim_entry_bar_target_needs_a_close_through_it() {
        use chrono::TimeZone;
        // Five quiet hourly sessions, then an ORB long: the first hour is 100-101, the second
        // closes 101.5 above it (stop 100), filled at the third bar's open 101.6 (2R from the
        // fill = 104.8).
        let ny = |d: u32, h: u32| chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, d, h, 30, 0).unwrap().timestamp();
        let run = |entry_close: f64| {
            let mut raw = vec![];
            for d in [7, 8, 9, 10, 11] {
                for h in 9..16 {
                    raw.push(Bar { t: ny(d, h), o: 100.0, h: 100.5, l: 99.5, c: 100.0, v: 1e6 });
                }
            }
            raw.push(Bar { t: ny(14, 9), o: 100.5, h: 101.0, l: 100.0, c: 100.6, v: 1e6 });
            raw.push(Bar { t: ny(14, 10), o: 100.6, h: 101.6, l: 100.5, c: 101.5, v: 1e6 });
            raw.push(Bar { t: ny(14, 11), o: 101.6, h: 105.5, l: 101.2, c: entry_close, v: 1e6 });
            for h in 12..16 {
                raw.push(Bar { t: ny(14, h), o: 102.0, h: 102.3, l: 101.8, c: 102.0, v: 1e6 });
            }
            let s = Series::new(Tf::Hourly, Market::Us, &raw, ny(20, 12));
            let (trades, _, _) = sim_symbol("orb_1h", &s, 0, 0.0, "X", &FillModel::frictionless());
            trades
        };
        let t = run(102.0);
        assert_eq!(t.len(), 1, "{t:?}");
        assert_eq!(t[0].entry, 101.6);
        assert_ne!(t[0].reason, "target", "a wick through the target on the entry bar does not fill it");
        let t = run(105.0);
        assert_eq!(t[0].reason, "target", "closing through it does");
        assert!((t[0].exit - 104.8).abs() < 1e-9, "at the fill-based target: {}", t[0].exit);
    }

    #[test]
    fn r_targets_follow_the_fill_and_kinds() {
        // ORB signal at the close 101 with stop 100 (2R = 103); filled at 101.5 → 2R = 104.5.
        assert_eq!(target_from_fill("orb_1h", true, 101.5, 100.0, Some(103.0)), Some(104.5));
        assert_eq!(target_from_fill("gap_go", false, 98.0, 100.0, Some(95.0)), Some(94.0));
        // Level targets (Bollinger mid) are kept.
        assert_eq!(target_from_fill("bollinger", true, 101.5, 95.0, Some(105.0)), Some(105.0));
        assert_eq!(target_from_fill("orb_1h", true, 101.5, 100.0, None), None);
        // Never on the wrong side of the fill.
        assert_eq!(target_from_fill("bollinger", true, 106.0, 95.0, Some(105.0)), None, "a level already passed");
        assert_eq!(target_from_fill("bollinger", false, 104.0, 110.0, Some(105.0)), None);
        assert_eq!(target_from_fill("orb_1h", true, 99.0, 100.0, Some(103.0)), Some(103.0), "a fill past the stop keeps the signal's target");
        assert_eq!(target_from_fill("orb_1h", true, 104.0, 100.0, Some(103.0)), Some(112.0));
        use crate::clock::StrategyKind as K;
        assert_eq!(kind("rsi2"), K::MeanReversion);
        assert_eq!(kind("bollinger"), K::MeanReversion);
        assert_eq!(kind("orb_1h"), K::Momentum);
        assert_eq!(kind("tom"), K::Momentum);
    }

    #[test]
    fn library_is_described() {
        for s in STRATEGIES {
            assert!(!s.what.is_empty() && !s.rules.is_empty() && !s.best_in.is_empty(), "{}", s.key);
        }
        assert!(info("rsi2").is_some());
    }

    #[test]
    fn turn_of_month_and_ibs() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        // Dec 2026: last weekday Thu 31, second-last Wed 30.
        assert!(second_last_weekday(d(2026, 12, 30)));
        assert!(!second_last_weekday(d(2026, 12, 31)));
        assert!(!second_last_weekday(d(2026, 12, 29)));
        // Jan 2027 ends on a Sunday: last weekday Fri 29, second-last Thu 28.
        assert!(second_last_weekday(d(2027, 1, 28)));
        assert!(!second_last_weekday(d(2027, 1, 29)));
        for k in ["ibs", "dbl7", "tom"] {
            assert!(info(k).is_some(), "{k}");
        }
        // IBS: close at the low = 0, at the high = 1.
        let b = vec![Bar { t: 0, o: 10.0, h: 11.0, l: 9.0, c: 9.0, v: 1.0 }, Bar { t: 86_400, o: 10.0, h: 11.0, l: 9.0, c: 11.0, v: 1.0 }];
        let s = Series::new(Tf::Daily, Market::Us, &b, 10 * 86_400);
        assert_eq!(ibs(&s, 0), 0.0);
        assert_eq!(ibs(&s, 1), 1.0);
    }

    #[test]
    fn plans_put_stops_on_the_right_side() {
        let c: Vec<f64> = (0..400).map(|k| 100.0 + k as f64 * 0.1 + (k as f64 * 0.7).sin() * 2.0).collect();
        let b = bars_from(&c, 1_700_000_000, 86_400);
        let s = Series::new(Tf::Daily, Market::Us, &b, 1_700_000_000 + 401 * 86_400);
        let i = s.len() - 1;
        for key in ["ema_trend", "donchian", "rsi2", "bollinger", "macd", "supertrend"] {
            let (legs, exit) = plan(key, &s, i);
            assert!(!legs.is_empty() && !exit.is_empty(), "{key}");
            for l in legs {
                assert!(l.entry > 0.0, "{key}");
                if l.long {
                    assert!(l.stop < l.entry && l.target.map_or(true, |t| t >= l.entry), "{key} {l:?}");
                } else {
                    assert!(l.stop > l.entry && l.target.map_or(true, |t| t <= l.entry), "{key} {l:?}");
                }
            }
        }
        // A rising stock above its 200-day average: RSI(2) and Bollinger only buy.
        assert!(plan("rsi2", &s, i).0.iter().all(|l| l.long));
        assert!(plan("bollinger", &s, i).0.iter().all(|l| l.long));
    }

    #[test]
    fn trend_follower_makes_money_in_a_trend() {
        // 700 trading days: flat, then a steady rise.
        let mut c = vec![];
        for k in 0..700 {
            let base = if k < 300 { 100.0 + (k as f64 * 0.3).sin() } else { 100.0 + (k - 300) as f64 * 0.25 };
            c.push(base);
        }
        let now = 1_700_000_000 + 700 * 86_400;
        let b = bars_from(&c, 1_700_000_000, 86_400);
        let mut data: BarSet = HashMap::new();
        data.insert(("AAPL".into(), Tf::Daily), Ok(b));
        let r = backtest("ema_trend", &data, &["AAPL".into()], 2, 10_000.0, now);
        assert!(r.trades >= 1, "{r:?}");
        assert!(r.total_ret_pct > 20.0, "{}", r.total_ret_pct);
        assert!(r.equity.len() > 10);
    }

    #[test]
    fn daily_gap_filled_from_hourly() {
        use chrono::TimeZone;
        let mk = Market::Asx;
        let at = |d: u32, h: u32| mk.tz().with_ymd_and_hms(2026, 12, d, h, 0, 0).unwrap().timestamp();
        let bar = |t: i64, c: f64| Bar { t, o: c - 0.5, h: c + 1.0, l: c - 1.0, c, v: 100.0 };
        // Daily: Mon 7, Tue 8, Wed 9, (Thu 10 missing), Fri 11 in progress.
        let mut daily = vec![bar(at(7, 10), 113.3), bar(at(8, 10), 113.16), bar(at(9, 10), 112.64)];
        // Hourly for Thu 10: 10:00 … 15:00; Fri 11: 10:00 only.
        let mut hourly: Vec<Bar> = (10..=15).map(|h| bar(at(10, h), 112.0 + h as f64 * 0.1)).collect();
        hourly.push(bar(at(11, 10), 111.0));
        let now = at(11, 10) + 30 * 60;
        let filled = fill_daily_from_hourly(&mut daily, &hourly, mk, now);
        assert_eq!(filled.len(), 1, "only Thursday, not today's unfinished session");
        assert_eq!(daily.len(), 4);
        let th = daily[3];
        assert!((th.c - 113.5).abs() < 1e-9, "close is the last hourly close");
        assert!((th.o - (113.0 - 0.5)).abs() < 1e-9);
        assert!((th.h - 114.5).abs() < 1e-9 && (th.l - 112.0).abs() < 1e-9);
        assert_eq!(th.v, 600.0);
        // A day cut short (no last hour) is not rebuilt; existing days are untouched.
        let mut daily2 = vec![bar(at(9, 10), 112.64)];
        let short: Vec<Bar> = (10..=13).map(|h| bar(at(10, h), 112.0)).collect();
        assert!(fill_daily_from_hourly(&mut daily2, &short, mk, now).is_empty());
        assert_eq!(daily2.len(), 1);
    }

    #[test]
    fn hourly_sessions_and_orb() {
        // Two US sessions of 7 hourly bars starting 9:30 ET (14:30 UTC in winter).
        let day1 = 1_733_495_400; // 2024-12-06 14:30 UTC
        let mut b = vec![];
        for d in 0..2 {
            for h in 0..7 {
                let t = day1 + d * 3 * 86_400 + h * 3600; // Fri, then Mon
                let c = 100.0 + h as f64 * if d == 0 { 0.1 } else { 1.0 };
                b.push(Bar { t, o: c - 0.2, h: c + 0.3, l: c - 0.5, c, v: 1e5 });
            }
        }
        let s = Series::new(Tf::Hourly, Market::Us, &b, day1 + 10 * 86_400);
        assert_eq!(s.len(), 14);
        assert!(s.first[0] && s.last[6] && s.first[7] && s.last[13]);
        assert_eq!(s.or_hi[8], b[7].h);
    }
}
