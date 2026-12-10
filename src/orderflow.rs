//! Order flow: footprint candles, volume profile, VWAP and "where the big traders are", with
//! rule-based entry / exit advice for intraday (minutes) and interday (daily) trading.
//!
//! Free data has no bid/ask tape, so the footprint is **estimated**: each 1-minute (intraday) or
//! 1-hour (interday) bar's volume is spread over the prices it traded, and split into buying
//! and selling by where it closed in its range and which way it moved. That gives per-price
//! buy × sell cells, delta, imbalances and a volume profile that track the real tape well on
//! liquid stocks, but they are not exchange prints.
//!
//! The advice follows fixed order-flow rules (see `RULES`) and always comes with an entry, a
//! stop and targets; it is research, not a recommendation.

use crate::bars::Bar;
use crate::market::Market;
use chrono::{Datelike, Timelike};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Mode {
    /// Minute footprint candles, today's session.
    Intraday,
    /// Daily footprint candles over the last few weeks.
    Interday,
}

#[derive(Debug, Clone, Serialize)]
pub struct Cell {
    pub px: f64,
    pub buy: f64,
    pub sell: f64,
    /// Buyers lifted this price far harder than sellers hit the one below (diagonal 3:1).
    pub buy_imb: bool,
    pub sell_imb: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FootBar {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
    pub buy: f64,
    pub sell: f64,
    pub delta: f64,
    pub cum_delta: f64,
    /// Price with the most volume in this candle.
    pub poc: f64,
    /// Highest price first.
    pub cells: Vec<Cell>,
    pub vwap: f64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Profile {
    pub row: f64,
    /// (price, volume), low to high.
    pub levels: Vec<(f64, f64)>,
    pub poc: f64,
    pub vah: f64,
    pub val: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum ZoneKind {
    Poc,
    ValueHigh,
    ValueLow,
    PriorPoc,
    PriorValueHigh,
    PriorValueLow,
    Vwap,
    BigBuyer,
    BigSeller,
    AbsorbBuy,
    AbsorbSell,
    DemandBlock,
    SupplyBlock,
    StopsAbove,
    StopsBelow,
}

impl ZoneKind {
    pub fn label(&self) -> &'static str {
        match self {
            ZoneKind::Poc => "Point of control (most traded)",
            ZoneKind::ValueHigh => "Value area high",
            ZoneKind::ValueLow => "Value area low",
            ZoneKind::PriorPoc => "Prior session's point of control",
            ZoneKind::PriorValueHigh => "Prior session's value high",
            ZoneKind::PriorValueLow => "Prior session's value low",
            ZoneKind::Vwap => "VWAP (institutions' average price)",
            ZoneKind::BigBuyer => "Big buyer: heavy volume, buying",
            ZoneKind::BigSeller => "Big seller: heavy volume, selling",
            ZoneKind::AbsorbBuy => "Absorption: buyers soaked up selling",
            ZoneKind::AbsorbSell => "Absorption: sellers soaked up buying",
            ZoneKind::DemandBlock => "Demand block: last down candle before a strong rally",
            ZoneKind::SupplyBlock => "Supply block: last up candle before a strong drop",
            ZoneKind::StopsAbove => "Liquidity: stops resting above highs",
            ZoneKind::StopsBelow => "Liquidity: stops resting below lows",
        }
    }
    /// Supports price from below (true) or caps it from above (false), None = either.
    pub fn bias(&self) -> Option<bool> {
        match self {
            ZoneKind::BigBuyer | ZoneKind::AbsorbBuy | ZoneKind::DemandBlock => Some(true),
            ZoneKind::BigSeller | ZoneKind::AbsorbSell | ZoneKind::SupplyBlock => Some(false),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Zone {
    pub kind: ZoneKind,
    pub lo: f64,
    pub hi: f64,
    /// 0–100: how much volume / how many touches back it.
    pub strength: f64,
    pub note: String,
    pub t: i64,
}

impl Zone {
    pub fn mid(&self) -> f64 {
        (self.lo + self.hi) / 2.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Stance {
    Long,
    Short,
    Wait,
}

#[derive(Debug, Clone, Serialize)]
pub struct Advice {
    pub stance: Stance,
    /// Rule that fired, e.g. "Liquidity sweep and reclaim".
    pub setup: String,
    /// "Buy stop above 123.45" style instruction.
    pub entry_how: String,
    pub entry: f64,
    pub stop: f64,
    pub t1: f64,
    pub t2: f64,
    pub rr: f64,
    /// 0–100.
    pub score: f64,
    pub why: Vec<String>,
    pub exit: Vec<String>,
    /// What would turn this into a trade (for Wait).
    pub watch: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Read {
    pub symbol: String,
    pub mode: Mode,
    pub bars: Vec<FootBar>,
    pub profile: Profile,
    pub prior: Option<Profile>,
    pub vwap: f64,
    pub vwap_sd: f64,
    pub last: f64,
    pub zones: Vec<Zone>,
    pub advice: Advice,
    /// Every long / short set-up the rules gave on the candles shown, and how each one played out.
    pub signals: Vec<Signal>,
    pub notes: Vec<String>,
    pub fetched: i64,
}

/// How a past signal played out on the candles after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Outcome {
    /// Still inside its 3-candle trigger window.
    Waiting,
    /// Price never traded through the entry within 3 candles, or hit the stop first: no trade.
    NotTriggered,
    /// Entered and still running at the last candle.
    Open,
    /// Entered and hit the stop-loss before target 1.
    Stopped,
    /// Hit target 1 (half off), then the rest left at break-even.
    Target1,
    /// Hit target 2: the full plan worked.
    Target2,
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Waiting => "waiting for entry",
            Outcome::NotTriggered => "never triggered",
            Outcome::Open => "in the trade",
            Outcome::Stopped => "stopped out",
            Outcome::Target1 => "hit target 1",
            Outcome::Target2 => "hit target 2",
        }
    }
    /// Some(true) = made money, Some(false) = lost, None = no result yet / no trade.
    pub fn won(&self) -> Option<bool> {
        match self {
            Outcome::Target1 | Outcome::Target2 => Some(true),
            Outcome::Stopped => Some(false),
            _ => None,
        }
    }
}

/// A long or short set-up on one footprint candle (index into `Read::bars`).
#[derive(Debug, Clone, Serialize)]
pub struct Signal {
    pub idx: usize,
    pub t: i64,
    pub long: bool,
    pub setup: String,
    pub entry: f64,
    pub stop: f64,
    pub t1: f64,
    pub t2: f64,
    pub rr: f64,
    pub score: f64,
    pub why: String,
    pub outcome: Outcome,
    /// Candle where the entry filled, and where the trade ended.
    pub filled: Option<usize>,
    pub exit: Option<usize>,
}

/// Plain-English meanings of every term on the Order flow page, for someone new to trading.
pub const GLOSSARY: &[(&str, &str)] = &[
    ("Long", "Buying a stock because you expect the price to go UP. You make money if it rises above your entry price."),
    ("Short", "Selling a stock you have borrowed because you expect the price to go DOWN; you buy it back later, cheaper. You make money if it falls below your entry. Your broker must allow short selling."),
    ("Entry (buy stop / sell stop)", "The price at which you get into the trade. A buy stop only fills if the price rises up to it, and a sell stop only if it falls to it, so you only enter once the market confirms the idea."),
    ("Stop-loss (SL)", "The price where you admit the idea is wrong and get out, to keep the loss small. Place it with your entry and never move it further away."),
    ("Target 1 / Target 2 (T1, T2)", "Prices where you take profit. The usual plan: sell half at T1 and move the stop to your entry (break-even), then sell the rest at T2."),
    ("Risk per share", "The distance from entry to stop-loss: what you lose on each share if the stop is hit."),
    ("Reward / risk (R:R)", "How far the target is compared with the stop. 2.0 means you aim to make $2 for every $1 you risk. tvscan only suggests trades of 1.5 or better."),
    ("Position size", "How many shares to buy: the dollars you are willing to lose on this trade divided by the risk per share. This keeps every loss the same size."),
    ("Break-even", "Moving your stop to your entry price, so the rest of the trade can no longer lose money."),
    ("Trailing stop", "Moving the stop up behind the price as it rises (down, for a short), to lock in profit."),
    ("Candle", "One bar of the chart for a time period (e.g. 5 minutes): where price opened, the highest and lowest it went, and where it closed. Green = closed up, red = closed down."),
    ("Footprint candle", "A candle split into prices, showing how many shares were sold (left number) and bought (right number) at each price inside it."),
    ("Delta (Δ)", "Shares bought minus shares sold in a candle. Positive = buyers were more aggressive, negative = sellers were."),
    ("Cumulative delta (cum)", "Delta added up since the session started. Rising = buyers in control over the day, falling = sellers."),
    ("Imbalance", "A price where one side traded at least 3 times more than the other. Green = buyers overwhelmed sellers, red = the opposite."),
    ("Stacked imbalances", "Three or more imbalances in a row: a large trader pushing hard in one direction."),
    ("Volume profile", "The bars on the right of the chart: how many shares traded at each price. Long bars are prices the market agreed on."),
    ("Point of control (POC)", "The single price with the most volume. Price is often pulled back to it, and it acts as support or resistance."),
    ("Value area (VAH / VAL)", "The price range where 70% of the volume traded. VAH is its top, VAL its bottom. Outside it, price is either breaking out or about to snap back in."),
    ("VWAP", "Volume-weighted average price: the average price everyone paid today. Big funds measure themselves against it, so above VWAP buyers are winning, below it sellers are."),
    ("Absorption", "Heavy selling (or buying) hits a price but the price does not move: a big player is quietly taking the other side. Price often reverses from there."),
    ("Liquidity / stops", "Prices just above recent highs or below recent lows where many traders park their stop-losses. Big traders often push price there to fill their orders, then reverse it (a 'sweep')."),
    ("Demand / supply block", "The last candle before a strong move up (demand) or down (supply). Big traders often defend that price when it comes back."),
    ("Score", "0–100: how many order-flow rules and conditions line up behind the set-up. Higher is stronger, but nothing is certain."),
    ("Signal marker ▲ / ▼", "On the chart: ▲ under a candle = a LONG set-up appeared there, ▼ above a candle = a SHORT set-up. Its colour shows what happened next: green = reached a target, red = stopped out, grey = never triggered or still open."),
];

/// Step-by-step instructions for the current advice, for someone placing their first trade.
/// `risk_usd`: the most the user wants to lose on this trade.
pub fn steps(r: &Read, risk_usd: f64) -> Vec<String> {
    let a = &r.advice;
    if a.stance == Stance::Wait {
        return vec![
            "No trade right now. Do nothing: waiting is a position too.".into(),
            "Keep this page open (Auto-refresh on). When the box above turns LONG or SHORT, the steps to take it appear here.".into(),
        ];
    }
    let long = a.stance == Stance::Long;
    let risk = (a.entry - a.stop).abs();
    let shares = if risk > 0.0 { (risk_usd / risk).floor() } else { 0.0 };
    let (buy, sell) = if long { ("BUY", "SELL") } else { ("SELL SHORT", "BUY TO COVER") };
    let mut v = vec![
        format!("Direction: {}. {}", if long { "LONG" } else { "SHORT" }, if long { "You expect the price to rise." } else { "You expect the price to fall (needs a broker that allows short selling)." }),
        format!(
            "Wait for the trigger: only enter if the price {} {}. Right now it is {}. If it has not happened within 3 candles, cancel: the set-up has expired.",
            if long { "rises to" } else { "falls to" },
            fmt(a.entry),
            fmt(r.last)
        ),
        format!(
            "Order: {buy} {} shares with a {} order at {} (risk {} per share × {} shares ≈ ${:.0}, the amount you chose to risk).",
            shares,
            if long { "buy-stop" } else { "sell-stop" },
            fmt(a.entry),
            fmt(risk),
            shares,
            shares * risk
        ),
        format!("At the same time, place the stop-loss: {sell} all {} shares if price {} {}. This caps the loss at about ${:.0}.", shares, if long { "falls to" } else { "rises to" }, fmt(a.stop), shares * risk),
        format!(
            "Take profit: {sell} half ({} shares) at Target 1 {} (≈ +${:.0}), then move the stop to your entry {} so the rest cannot lose.",
            (shares / 2.0).floor(),
            fmt(a.t1),
            (shares / 2.0).floor() * (a.t1 - a.entry).abs(),
            fmt(a.entry)
        ),
        format!(
            "{sell} the rest at Target 2 {} (≈ +${:.0} on those shares). Reward / risk {:.1}: you aim to make {:.1}× what you risk.",
            fmt(a.t2),
            (shares - (shares / 2.0).floor()) * (a.t2 - a.entry).abs(),
            a.rr,
            a.rr
        ),
    ];
    if r.mode == Mode::Intraday {
        v.push("Close everything 10 minutes before the market closes, whatever happens: this is a day trade.".into());
    }
    v.push(format!(
        "Get out early if two candles in a row show strong {} delta, or price closes back {} VWAP {}.",
        if long { "negative (selling)" } else { "positive (buying)" },
        if long { "below" } else { "above" },
        fmt(r.vwap)
    ));
    if shares < 1.0 {
        v.insert(0, format!("Your risk amount (${risk_usd:.0}) is smaller than the risk on one share ({}): raise it or skip this trade.", fmt(risk)));
    }
    v
}

/// The rules the advice follows, in plain words (shown in the app).
pub const RULES: &[(&str, &str)] = &[
    ("Liquidity sweep and reclaim", "Price runs the stops below a prior low (or above a prior high), then closes back inside with buying (selling) delta. Big traders filled against the stops. Enter on a break of the sweep candle; stop beyond the wick; targets VWAP / POC, then the other side of value."),
    ("Absorption at a level", "Heavy volume hits a support (resistance) zone but price will not move further: someone large is absorbing it. When delta turns, enter with the absorber; stop beyond the zone."),
    ("Stacked imbalance breakout", "Three or more prices in a row where buyers (sellers) outgunned the other side 3:1, closing outside value: initiative from big traders. Enter on a hold above (below) the imbalance; stop on the other side of it."),
    ("VWAP reclaim / rejection", "Price crosses back over VWAP with delta agreeing and volume above average. Institutions benchmark to VWAP. Stop on the other side of VWAP's band; target the next value level."),
    ("Value-area re-entry (80% rule)", "Opened outside the prior session's value and two candles close back inside: price tends to travel to the other side of value."),
    ("Delta divergence", "A new high (low) made on weaker buying (selling) delta: the move is running out of fuel. Fade it only at a big-trader zone, stop beyond the extreme."),
];

// ---------------------------------------------------------------- helpers

fn nice_row(range: f64) -> f64 {
    let raw = (range / 14.0).max(0.0001);
    let mag = 10f64.powf(raw.log10().floor());
    for m in [1.0, 2.0, 2.5, 5.0, 10.0] {
        if m * mag >= raw {
            return (m * mag * 10000.0).round() / 10000.0;
        }
    }
    raw
}

fn snap(px: f64, row: f64) -> f64 {
    ((px / row).floor() * row * 10000.0).round() / 10000.0
}

fn median(v: &mut Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Share of a bar's volume that was buying: where it closed in its range, and its direction.
fn buy_share(b: &Bar, prev_c: f64) -> f64 {
    let clv = if b.h > b.l { (b.c - b.l) / (b.h - b.l) } else { 0.5 };
    let dir = if b.c > b.o || (b.c == b.o && b.c > prev_c) {
        1.0
    } else if b.c < b.o || (b.c == b.o && b.c < prev_c) {
        0.0
    } else {
        0.5
    };
    (0.6 * clv + 0.4 * dir).clamp(0.0, 1.0)
}

fn profile_of(src: &[Bar], row: f64) -> Profile {
    use std::collections::BTreeMap;
    let mut m: BTreeMap<i64, f64> = BTreeMap::new();
    for b in src {
        let (lo, hi) = (snap(b.l, row), snap(b.h, row));
        let n = (((hi - lo) / row).round() as i64 + 1).max(1);
        for k in 0..n {
            *m.entry(((lo + k as f64 * row) / row).round() as i64).or_default() += b.v / n as f64;
        }
    }
    let levels: Vec<(f64, f64)> = m.iter().map(|(k, v)| (*k as f64 * row, *v)).collect();
    if levels.is_empty() {
        return Profile::default();
    }
    let (pi, _) = levels.iter().enumerate().max_by(|a, b| a.1 .1.partial_cmp(&b.1 .1).unwrap()).unwrap();
    let total: f64 = levels.iter().map(|x| x.1).sum();
    let (mut lo, mut hi, mut acc) = (pi, pi, levels[pi].1);
    while acc < total * 0.7 && (lo > 0 || hi + 1 < levels.len()) {
        let up = if hi + 1 < levels.len() { levels[hi + 1].1 } else { -1.0 };
        let dn = if lo > 0 { levels[lo - 1].1 } else { -1.0 };
        if up >= dn {
            hi += 1;
            acc += up;
        } else {
            lo -= 1;
            acc += dn;
        }
    }
    Profile { row, poc: levels[pi].0, vah: levels[hi].0 + row, val: levels[lo].0, levels }
}

fn build_bar(src: &[Bar], row: f64, prev_c: f64) -> FootBar {
    use std::collections::BTreeMap;
    let mut cells: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
    let mut pc = prev_c;
    for b in src {
        let share = buy_share(b, pc);
        pc = b.c;
        let (lo, hi) = (snap(b.l, row), snap(b.h, row));
        let n = (((hi - lo) / row).round() as i64 + 1).max(1);
        // Weight toward the close: buying shows up nearer the high, selling nearer the low.
        for k in 0..n {
            let px = lo + k as f64 * row;
            let pos = if n > 1 { k as f64 / (n - 1) as f64 } else { 0.5 };
            let w = b.v / n as f64;
            let bw = w * (share * (0.5 + pos) / 1.0).min(1.0);
            let e = cells.entry((px / row).round() as i64).or_default();
            e.0 += bw;
            e.1 += (w - bw).max(0.0);
        }
    }
    let mut cv: Vec<Cell> = cells.iter().map(|(k, (b, s))| Cell { px: *k as f64 * row, buy: *b, sell: *s, buy_imb: false, sell_imb: false }).collect();
    // Diagonal imbalances (as on a real footprint): ask at p vs bid at p - row.
    let avg = cv.iter().map(|c| c.buy + c.sell).sum::<f64>() / cv.len().max(1) as f64;
    for i in 0..cv.len() {
        if i > 0 {
            let (b, s) = (cv[i].buy, cv[i - 1].sell);
            if b > 3.0 * s.max(1.0) && b > 0.3 * avg {
                cv[i].buy_imb = true;
            }
        }
        if i + 1 < cv.len() {
            let (s, b) = (cv[i].sell, cv[i + 1].buy);
            if s > 3.0 * b.max(1.0) && s > 0.3 * avg {
                cv[i].sell_imb = true;
            }
        }
    }
    let poc = cv.iter().max_by(|a, b| (a.buy + a.sell).partial_cmp(&(b.buy + b.sell)).unwrap()).map(|c| c.px).unwrap_or(0.0);
    cv.reverse();
    let buy: f64 = cv.iter().map(|c| c.buy).sum();
    let sell: f64 = cv.iter().map(|c| c.sell).sum();
    FootBar {
        t: src[0].t,
        o: src[0].o,
        h: src.iter().map(|b| b.h).fold(f64::MIN, f64::max),
        l: src.iter().map(|b| b.l).fold(f64::MAX, f64::min),
        c: src[src.len() - 1].c,
        v: src.iter().map(|b| b.v).sum(),
        buy,
        sell,
        delta: buy - sell,
        cum_delta: 0.0,
        poc,
        cells: cv,
        vwap: 0.0,
    }
}

/// Longest run of consecutive imbalances (buy, sell) in a bar.
pub fn stacked(b: &FootBar) -> (usize, usize, f64, f64) {
    let (mut bb, mut ss, mut cb, mut cs) = (0usize, 0usize, 0usize, 0usize);
    let (mut b_lo, mut s_hi) = (0.0, 0.0);
    for c in b.cells.iter().rev() {
        cb = if c.buy_imb { cb + 1 } else { 0 };
        cs = if c.sell_imb { cs + 1 } else { 0 };
        if cb > bb {
            bb = cb;
            b_lo = c.px - (cb as f64 - 1.0) * 0.0;
        }
        if cs > ss {
            ss = cs;
            s_hi = c.px;
        }
    }
    (bb, ss, b_lo, s_hi)
}

// ---------------------------------------------------------------- analysis

/// `src`: 1-minute bars (Intraday) or 1-hour bars (Interday), oldest first.
/// `group_min`: footprint candle size in minutes (Intraday only).
pub fn analyse(symbol: &str, src: &[Bar], mode: Mode, group_min: i64, now: i64) -> Option<Read> {
    // Yahoo adds zero-volume placeholder bars (e.g. at the close); they carry no flow.
    let src: Vec<Bar> = src.iter().copied().filter(|b| b.v > 0.0).collect();
    let src = &src[..];
    if src.len() < 20 {
        return None;
    }
    let mk = Market::of(symbol);
    let day = |t: i64| mk.at(t).date_naive();
    let today = day(src[src.len() - 1].t);
    // Sessions.
    let mut days: Vec<chrono::NaiveDate> = src.iter().map(|b| day(b.t)).collect();
    days.dedup();
    let prior_day = days.iter().rev().nth(1).copied();
    let (cur, prev): (Vec<Bar>, Vec<Bar>) = match mode {
        Mode::Intraday => (src.iter().filter(|b| day(b.t) == today).copied().collect(), src.iter().filter(|b| Some(day(b.t)) == prior_day).copied().collect()),
        Mode::Interday => {
            // Last 20 sessions as "current" composite; the 20 before as prior.
            let keep: Vec<_> = days.iter().rev().take(20).copied().collect();
            let before: Vec<_> = days.iter().rev().skip(20).take(20).copied().collect();
            (src.iter().filter(|b| keep.contains(&day(b.t))).copied().collect(), src.iter().filter(|b| before.contains(&day(b.t))).copied().collect())
        }
    };
    if cur.len() < 3 {
        return None;
    }
    let hi = cur.iter().map(|b| b.h).fold(f64::MIN, f64::max);
    let lo = cur.iter().map(|b| b.l).fold(f64::MAX, f64::min);
    // Row size: ~14 rows across a typical footprint candle.
    let groups: Vec<Vec<Bar>> = {
        let mut g: Vec<Vec<Bar>> = vec![];
        let key = |b: &Bar| -> i64 {
            match mode {
                Mode::Intraday => {
                    let d = mk.at(b.t);
                    let m = (d.hour() * 60 + d.minute()) as i64;
                    d.num_days_from_ce() as i64 * 10_000 + m / group_min.max(1)
                }
                Mode::Interday => day(b.t).num_days_from_ce() as i64,
            }
        };
        for b in &cur {
            match g.last_mut() {
                Some(v) if key(&v[0]) == key(b) => v.push(*b),
                _ => g.push(vec![*b]),
            }
        }
        g
    };
    let mut ranges: Vec<f64> = groups.iter().map(|g| g.iter().map(|b| b.h).fold(f64::MIN, f64::max) - g.iter().map(|b| b.l).fold(f64::MAX, f64::min)).collect();
    let typical_range = median(&mut ranges).max((hi - lo) / 40.0);
    let row = nice_row(typical_range);
    let mut bars: Vec<FootBar> = vec![];
    let mut prev_c = prev.last().map(|b| b.c).unwrap_or(cur[0].o);
    for g in &groups {
        let fb = build_bar(g, row, prev_c);
        prev_c = fb.c;
        bars.push(fb);
    }
    // VWAP over the session (Intraday) or anchored at the 20-session start (Interday).
    let (mut pv, mut vv, mut pv2) = (0.0, 0.0, 0.0);
    let mut cum = 0.0;
    let mut bi = 0usize;
    let mut sds: Vec<f64> = vec![];
    for (gi, g) in groups.iter().enumerate() {
        for b in g {
            let tp = (b.h + b.l + b.c) / 3.0;
            pv += tp * b.v;
            vv += b.v;
            pv2 += tp * tp * b.v;
        }
        cum += bars[gi].delta;
        bars[gi].cum_delta = cum;
        bars[gi].vwap = if vv > 0.0 { pv / vv } else { bars[gi].c };
        let w = bars[gi].vwap;
        sds.push(if vv > 0.0 { (pv2 / vv - w * w).max(0.0).sqrt() } else { 0.0 });
        bi = gi;
    }
    let vwap = bars[bi].vwap;
    let vwap_sd = if vv > 0.0 { (pv2 / vv - vwap * vwap).max(0.0).sqrt() } else { 0.0 };
    let profile = profile_of(&cur, row);
    let prior = (!prev.is_empty()).then(|| profile_of(&prev, row));
    let last = cur[cur.len() - 1].c;

    // ---------- where the big traders are
    let mut zones: Vec<Zone> = vec![];
    let push = |zones: &mut Vec<Zone>, kind, lo: f64, hi: f64, strength: f64, note: String, t: i64| zones.push(Zone { kind, lo: lo.min(hi), hi: hi.max(lo), strength: strength.clamp(0.0, 100.0), note, t });
    push(&mut zones, ZoneKind::Poc, profile.poc, profile.poc + row, 90.0, "Most volume changed hands here: price is pulled back to it and it acts as support / resistance.".into(), now);
    push(&mut zones, ZoneKind::ValueHigh, profile.vah, profile.vah, 70.0, "Top of the 70% value area: above it buyers are in control (acceptance) or price gets rejected back in.".into(), now);
    push(&mut zones, ZoneKind::ValueLow, profile.val, profile.val, 70.0, "Bottom of the value area: below it sellers are in control or price gets bought back in.".into(), now);
    push(&mut zones, ZoneKind::Vwap, vwap, vwap, 80.0, format!("Volume-weighted average price {}. Bands ±1σ {:.2}–{:.2}.", fmt(vwap), vwap - vwap_sd, vwap + vwap_sd), now);
    if let Some(p) = &prior {
        push(&mut zones, ZoneKind::PriorPoc, p.poc, p.poc + row, 75.0, "Last session's most-traded price: often revisited.".into(), now);
        push(&mut zones, ZoneKind::PriorValueHigh, p.vah, p.vah, 60.0, "Last session's value high.".into(), now);
        push(&mut zones, ZoneKind::PriorValueLow, p.val, p.val, 60.0, "Last session's value low.".into(), now);
    }
    // Heavy-volume source bars: institutional prints and absorption.
    let mut vols: Vec<f64> = cur.iter().map(|b| b.v).collect();
    let med_v = median(&mut vols).max(1.0);
    let mut rngs: Vec<f64> = cur.iter().map(|b| b.h - b.l).collect();
    let med_r = median(&mut rngs).max(row * 0.5);
    let mut pc = prev.last().map(|b| b.c).unwrap_or(cur[0].o);
    for b in &cur {
        let share = buy_share(b, pc);
        pc = b.c;
        let x = b.v / med_v;
        if x < 2.5 {
            continue;
        }
        let small = (b.h - b.l) <= 0.8 * med_r;
        let strength = (x * 12.0).min(100.0);
        let vol = human(b.v);
        if small && share < 0.45 && b.c >= b.l + 0.35 * (b.h - b.l) {
            push(&mut zones, ZoneKind::AbsorbBuy, b.l, b.h, strength, format!("{vol} shares ({x:.1}× normal) sold into it but price held: a large buyer absorbed it."), b.t);
        } else if small && share > 0.55 && b.c <= b.h - 0.35 * (b.h - b.l) {
            push(&mut zones, ZoneKind::AbsorbSell, b.l, b.h, strength, format!("{vol} shares ({x:.1}× normal) bought into it but price stalled: a large seller absorbed it."), b.t);
        } else if share >= 0.6 {
            push(&mut zones, ZoneKind::BigBuyer, b.l, b.h, strength, format!("{vol} shares ({x:.1}× normal), mostly buying."), b.t);
        } else if share <= 0.4 {
            push(&mut zones, ZoneKind::BigSeller, b.l, b.h, strength, format!("{vol} shares ({x:.1}× normal), mostly selling."), b.t);
        }
    }
    // Order blocks: last opposite candle before a displacement (footprint candles).
    let mut fr: Vec<f64> = bars.iter().map(|b| b.h - b.l).collect();
    let med_fr = median(&mut fr).max(row);
    for i in 1..bars.len() {
        let (a, b) = (&bars[i - 1], &bars[i]);
        if (b.c - b.o).abs() >= 2.0 * med_fr {
            if b.c > b.o && a.c < a.o && b.c > a.h {
                push(&mut zones, ZoneKind::DemandBlock, a.l, a.o.max(a.c), 60.0, "Buyers launched a strong move from here; they often defend it on a retest.".into(), a.t);
            } else if b.c < b.o && a.c > a.o && b.c < a.l {
                push(&mut zones, ZoneKind::SupplyBlock, a.o.min(a.c), a.h, 60.0, "Sellers launched a strong drop from here; they often defend it on a retest.".into(), a.t);
            }
        }
    }
    // Liquidity: prior session high/low and equal highs/lows where stops collect.
    if let (Some(ph), Some(pl)) = (prev.iter().map(|b| b.h).reduce(f64::max), prev.iter().map(|b| b.l).reduce(f64::min)) {
        push(&mut zones, ZoneKind::StopsAbove, ph, ph, 65.0, format!("Prior {} high: buy stops and breakout orders sit above it.", if mode == Mode::Intraday { "session" } else { "period" }), now);
        push(&mut zones, ZoneKind::StopsBelow, pl, pl, 65.0, format!("Prior {} low: sell stops sit below it.", if mode == Mode::Intraday { "session" } else { "period" }), now);
    }
    let tol = row * 1.5;
    for w in bars.windows(2).enumerate().filter_map(|(i, _)| if i + 1 < bars.len() { Some(i) } else { None }) {
        for j in (w + 2)..bars.len() {
            if (bars[w].h - bars[j].h).abs() <= tol && bars[w].h >= bars[w + 1].h && j + 1 < bars.len() {
                push(&mut zones, ZoneKind::StopsAbove, bars[w].h.max(bars[j].h), bars[w].h.max(bars[j].h), 50.0, "Equal highs: a pool of buy stops.".into(), bars[j].t);
                break;
            }
            if (bars[w].l - bars[j].l).abs() <= tol && bars[w].l <= bars[w + 1].l && j + 1 < bars.len() {
                push(&mut zones, ZoneKind::StopsBelow, bars[w].l.min(bars[j].l), bars[w].l.min(bars[j].l), 50.0, "Equal lows: a pool of sell stops.".into(), bars[j].t);
                break;
            }
        }
    }
    // Keep the strongest few of each kind, nearest to price first.
    zones.sort_by(|a, b| b.strength.partial_cmp(&a.strength).unwrap());
    let mut seen: std::collections::HashMap<ZoneKind, usize> = Default::default();
    let mut kept: Vec<Zone> = vec![];
    for z in zones {
        let overlaps = kept.iter().any(|k| {
            let same_side = k.kind == z.kind || (k.kind.bias().is_some() && k.kind.bias() == z.kind.bias());
            let ov = (k.hi.min(z.hi) - k.lo.max(z.lo)).max(0.0);
            let w = (z.hi - z.lo).max(row);
            same_side && (ov >= 0.5 * w || (k.mid() - z.mid()).abs() < row)
        });
        let n = seen.entry(z.kind).or_default();
        if !overlaps && *n < 3 {
            *n += 1;
            kept.push(z);
        }
    }
    let mut zones = kept;
    zones.sort_by(|a, b| (a.mid() - last).abs().partial_cmp(&(b.mid() - last).abs()).unwrap());

    let mut notes = vec![format!("Estimated footprint from {} bars (row size {}).", if mode == Mode::Intraday { "1-minute" } else { "1-hour" }, fmt(row))];
    if Market::of(symbol) == Market::Asx {
        notes.push("ASX data from Yahoo is delayed about 20 minutes.".into());
    }
    let advice = advise(mode, mk, &bars, &profile, prior.as_ref(), vwap, vwap_sd, &zones, &prev, now, row);
    let signals = history(mode, mk, &groups, &bars, &sds, prior.as_ref(), &zones, &prev, row, now);
    Some(Read { symbol: symbol.to_string(), mode, bars, profile, prior, vwap, vwap_sd, last, zones, advice, signals, notes, fetched: now })
}

/// Fetch bars and read the order flow. Intraday: 1-minute bars (last 5 sessions, so the prior
/// session is there too), grouped into `group_min`-minute footprint candles. Interday: 1-hour
/// bars over 4 months, one footprint candle per day.
pub async fn fetch(http: &reqwest::Client, symbol: &str, mode: Mode, group_min: i64) -> anyhow::Result<Read> {
    let (iv, rg) = match mode {
        Mode::Intraday => ("1m", "5d"),
        Mode::Interday => ("60m", "4mo"),
    };
    let src = crate::bars::fetch_range(http, symbol, iv, rg).await?;
    let now = chrono::Utc::now().timestamp();
    analyse(symbol, &src, mode, group_min, now).ok_or_else(|| anyhow::anyhow!("not enough {} data for {symbol} yet", if mode == Mode::Intraday { "intraday" } else { "daily" }))
}

/// Plain-text summary (CLI, AI context).
pub fn summary(r: &Read) -> String {
    let a = &r.advice;
    let mut s = format!(
        "{} order flow ({}) · last {} · VWAP {} (±1σ {}) · value {}–{} · POC {}\n",
        r.symbol,
        if r.mode == Mode::Intraday { "intraday" } else { "interday" },
        fmt(r.last),
        fmt(r.vwap),
        fmt(r.vwap_sd),
        fmt(r.profile.val),
        fmt(r.profile.vah),
        fmt(r.profile.poc)
    );
    if let Some(b) = r.bars.last() {
        s += &format!("Last candle: delta {} · cumulative delta {} · volume {}\n", human(b.delta), human(b.cum_delta), human(b.v));
    }
    match a.stance {
        Stance::Wait => {
            s += "ADVICE: WAIT. ";
            s += &a.why.join(" ");
            s += "\nWatch for:\n";
            for w in &a.watch {
                s += &format!("  - {w}\n");
            }
        }
        _ => {
            s += &format!(
                "ADVICE: {} ({}) · score {:.0}\n  Entry: {}\n  Stop {} · Target 1 {} · Target 2 {} · reward/risk {:.1}\n",
                if a.stance == Stance::Long { "LONG" } else { "SHORT" },
                a.setup,
                a.score,
                a.entry_how,
                fmt(a.stop),
                fmt(a.t1),
                fmt(a.t2),
                a.rr
            );
            for w in &a.why {
                s += &format!("  why: {w}\n");
            }
            for e in &a.exit {
                s += &format!("  exit: {e}\n");
            }
        }
    }
    if !r.signals.is_empty() {
        let won = r.signals.iter().filter(|x| x.outcome.won() == Some(true)).count();
        let lost = r.signals.iter().filter(|x| x.outcome.won() == Some(false)).count();
        s += &format!("Signals on these candles: {} ({won} reached a target, {lost} stopped out):\n", r.signals.len());
        for x in &r.signals {
            s += &format!(
                "  {} {} ({}) entry {} stop {} T1 {} T2 {} -> {}\n",
                Market::of(&r.symbol).at(x.t).format(if r.mode == Mode::Intraday { "%H:%M" } else { "%d %b" }),
                if x.long { "LONG" } else { "SHORT" },
                x.setup,
                fmt(x.entry),
                fmt(x.stop),
                fmt(x.t1),
                fmt(x.t2),
                x.outcome.label()
            );
        }
    }
    s += "Big-trader zones (nearest first):\n";
    for z in r.zones.iter().take(8) {
        s += &format!("  {} {}: {}\n", fmt_rng(z), z.kind.label(), z.note);
    }
    for n in &r.notes {
        s += &format!("Note: {n}\n");
    }
    s
}

fn fmt(p: f64) -> String {
    crate::quant::fmt_px(p)
}

fn human(v: f64) -> String {
    if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.0}K", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

struct Cand {
    long: bool,
    setup: &'static str,
    trigger: f64,
    stop: f64,
    score: f64,
    why: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn advise(mode: Mode, mk: Market, bars: &[FootBar], p: &Profile, prior: Option<&Profile>, vwap: f64, sd: f64, zones: &[Zone], prev: &[Bar], now: i64, row: f64) -> Advice {
    let n = bars.len();
    let b = &bars[n - 1];
    let last = b.c;
    let buf = row.max(last * 0.0005);
    let mut c: Vec<Cand> = vec![];
    let recent_delta: f64 = bars.iter().rev().take(3).map(|x| x.delta).sum();
    let avg_v = bars.iter().map(|x| x.v).sum::<f64>() / n as f64;
    let vol_ok = b.v >= 0.8 * avg_v;
    let ses_lo = bars[..n - 1].iter().map(|x| x.l).fold(f64::MAX, f64::min);
    let ses_hi = bars[..n - 1].iter().map(|x| x.h).fold(f64::MIN, f64::max);
    let prev_lo = prev.iter().map(|x| x.l).reduce(f64::min);
    let prev_hi = prev.iter().map(|x| x.h).reduce(f64::max);

    // 1. Liquidity sweep and reclaim (check the last two candles).
    for k in [n - 1, n.saturating_sub(2)] {
        if k == 0 || k >= n {
            continue;
        }
        let x = &bars[k];
        let lows: Vec<f64> = [Some(ses_lo), prev_lo].into_iter().flatten().collect();
        for lv in lows.iter().filter(|l| x.l < **l && x.c > **l) {
            if x.delta > 0.0 && last > *lv {
                c.push(Cand { long: true, setup: "Liquidity sweep and reclaim", trigger: x.h + buf, stop: x.l - buf, score: 72.0, why: vec![format!("Swept the stops under {} (low {}), then closed back above with buying delta {}.", fmt(*lv), fmt(x.l), human(x.delta))] });
            }
        }
        let highs: Vec<f64> = [Some(ses_hi), prev_hi].into_iter().flatten().collect();
        for hv in highs.iter().filter(|h| x.h > **h && x.c < **h) {
            if x.delta < 0.0 && last < *hv {
                c.push(Cand { long: false, setup: "Liquidity sweep and reclaim", trigger: x.l - buf, stop: x.h + buf, score: 72.0, why: vec![format!("Ran the stops above {} (high {}), then closed back below with selling delta {}.", fmt(*hv), fmt(x.h), human(-x.delta))] });
            }
        }
    }
    // 2. Absorption at a zone + delta turning.
    for z in zones.iter().filter(|z| matches!(z.kind, ZoneKind::AbsorbBuy | ZoneKind::AbsorbSell) && now - z.t < if mode == Mode::Intraday { 5400 } else { 86400 * 10 }) {
        let long = z.kind == ZoneKind::AbsorbBuy;
        let near = if long { last >= z.lo && last <= z.hi + 3.0 * row } else { last <= z.hi && last >= z.lo - 3.0 * row };
        if near && ((long && b.delta > 0.0) || (!long && b.delta < 0.0)) {
            c.push(Cand { long, setup: "Absorption at a level", trigger: if long { b.h + buf } else { b.l - buf }, stop: if long { z.lo - buf } else { z.hi + buf }, score: 60.0 + z.strength * 0.15, why: vec![z.note.clone(), format!("Delta on the last candle turned {} ({}).", if long { "positive" } else { "negative" }, human(b.delta.abs()))] });
        }
    }
    // 3. Stacked imbalances outside value.
    let (sb, ss, _, _) = stacked(b);
    if sb >= 3 && b.c > p.vah && b.delta > 0.0 {
        let zone_lo = b.cells.iter().filter(|x| x.buy_imb).map(|x| x.px).fold(f64::MAX, f64::min);
        c.push(Cand { long: true, setup: "Stacked imbalance breakout", trigger: b.h + buf, stop: zone_lo - buf, score: 66.0 + sb as f64 * 3.0, why: vec![format!("{sb} prices in a row where buyers outgunned sellers 3:1, closing above value ({}).", fmt(p.vah))] });
    }
    if ss >= 3 && b.c < p.val && b.delta < 0.0 {
        let zone_hi = b.cells.iter().filter(|x| x.sell_imb).map(|x| x.px).fold(f64::MIN, f64::max) + row;
        c.push(Cand { long: false, setup: "Stacked imbalance breakout", trigger: b.l - buf, stop: zone_hi + buf, score: 66.0 + ss as f64 * 3.0, why: vec![format!("{ss} prices in a row where sellers outgunned buyers 3:1, closing below value ({}).", fmt(p.val))] });
    }
    // 4. VWAP reclaim / rejection.
    if n >= 2 {
        let a = &bars[n - 2];
        if a.c < a.vwap && b.c > b.vwap && b.delta > 0.0 && vol_ok {
            c.push(Cand { long: true, setup: "VWAP reclaim / rejection", trigger: b.h + buf, stop: (b.vwap - 0.5 * sd).min(b.l) - buf, score: 58.0, why: vec![format!("Closed back above VWAP {} with buying delta and normal-or-better volume.", fmt(b.vwap))] });
        }
        if a.c > a.vwap && b.c < b.vwap && b.delta < 0.0 && vol_ok {
            c.push(Cand { long: false, setup: "VWAP reclaim / rejection", trigger: b.l - buf, stop: (b.vwap + 0.5 * sd).max(b.h) + buf, score: 58.0, why: vec![format!("Closed back below VWAP {} with selling delta.", fmt(b.vwap))] });
        }
    }
    // 5. Value-area re-entry (80% rule) against the prior session's value.
    if let (Some(pp), true) = (prior, n >= 3) {
        let open = bars[0].o;
        let two_in = bars[n - 2..].iter().all(|x| x.c > pp.val && x.c < pp.vah);
        if two_in && open < pp.val && bars[n - 3].c <= pp.val + row {
            c.push(Cand { long: true, setup: "Value-area re-entry (80% rule)", trigger: b.h + buf, stop: bars[n - 2..].iter().map(|x| x.l).fold(f64::MAX, f64::min) - buf, score: 62.0, why: vec![format!("Opened below last value ({}) and two candles closed back inside: target the value high {}.", fmt(pp.val), fmt(pp.vah))] });
        }
        if two_in && open > pp.vah && bars[n - 3].c >= pp.vah - row {
            c.push(Cand { long: false, setup: "Value-area re-entry (80% rule)", trigger: b.l - buf, stop: bars[n - 2..].iter().map(|x| x.h).fold(f64::MIN, f64::max) + buf, score: 62.0, why: vec![format!("Opened above last value ({}) and two candles closed back inside: target the value low {}.", fmt(pp.vah), fmt(pp.val))] });
        }
    }
    // 6. Delta divergence at the extreme.
    if n >= 4 {
        let prior_hi_i = (0..n - 1).max_by(|i, j| bars[*i].h.partial_cmp(&bars[*j].h).unwrap()).unwrap();
        let prior_lo_i = (0..n - 1).min_by(|i, j| bars[*i].l.partial_cmp(&bars[*j].l).unwrap()).unwrap();
        let at_supply = zones.iter().any(|z| z.kind.bias() == Some(false) || z.kind == ZoneKind::StopsAbove || z.kind == ZoneKind::ValueHigh).then_some(()).is_some();
        if b.h > bars[prior_hi_i].h && b.cum_delta < bars[prior_hi_i].cum_delta && b.delta < bars[prior_hi_i].delta && at_supply {
            c.push(Cand { long: false, setup: "Delta divergence", trigger: b.l - buf, stop: b.h + buf, score: 52.0, why: vec![format!("New high {} on weaker cumulative delta than the high at {}: buyers are fading.", fmt(b.h), fmt(bars[prior_hi_i].h))] });
        }
        if b.l < bars[prior_lo_i].l && b.cum_delta > bars[prior_lo_i].cum_delta && b.delta > bars[prior_lo_i].delta {
            c.push(Cand { long: true, setup: "Delta divergence", trigger: b.h + buf, stop: b.l - buf, score: 52.0, why: vec![format!("New low {} on less selling than the low at {}: sellers are fading.", fmt(b.l), fmt(bars[prior_lo_i].l))] });
        }
    }

    // Context and filters.
    let d = mk.at(now);
    let m = d.hour() * 60 + d.minute();
    let mut filters: Vec<String> = vec![];
    let live = mk.at(now).date_naive() == mk.at(b.t).date_naive() && m >= mk.open_min() && m < mk.close_min();
    if mode == Mode::Intraday && !live {
        filters.push("Market is closed: these levels are from the last session. Plan around them for the next open; a trigger counts only once it trades.".into());
    }
    if mode == Mode::Intraday && live {
        if m < mk.open_min() + 5 {
            filters.push("First 5 minutes of the session: let the opening orders settle.".into());
        }
        if m + 15 >= mk.close_min() {
            filters.push("Last 15 minutes: no new intraday entries.".into());
        }
    }
    let trend_up = last > vwap;
    for x in c.iter_mut() {
        // With the VWAP side and the recent delta: more weight.
        if x.long == trend_up {
            x.score += 6.0;
            x.why.push(format!("Price is {} VWAP {}: the side institutions are on.", if trend_up { "above" } else { "below" }, fmt(vwap)));
        }
        if (recent_delta > 0.0) == x.long {
            x.score += 4.0;
        }
        // A big-trader zone behind the stop helps.
        if zones.iter().any(|z| z.kind.bias() == Some(x.long) && (if x.long { z.hi <= x.trigger && z.lo >= x.stop - 2.0 * row } else { z.lo >= x.trigger && z.hi <= x.stop + 2.0 * row })) {
            x.score += 6.0;
            x.why.push("A big-trader zone sits between entry and stop, backing the trade.".into());
        }
    }
    // Targets from the levels ahead; keep only trades with reward ≥ 1.5× risk.
    let mut levels: Vec<f64> = vec![p.poc, p.vah, p.val, vwap, vwap + sd, vwap - sd];
    if let Some(pp) = prior {
        levels.extend([pp.poc, pp.vah, pp.val]);
    }
    levels.extend(zones.iter().filter(|z| matches!(z.kind, ZoneKind::StopsAbove | ZoneKind::StopsBelow | ZoneKind::SupplyBlock | ZoneKind::DemandBlock)).map(|z| z.mid()));
    let mut best: Option<Advice> = None;
    for x in c {
        let risk = (x.trigger - x.stop).abs();
        if risk <= 0.0 {
            continue;
        }
        let mut ahead: Vec<f64> = levels.iter().copied().filter(|l| if x.long { *l > x.trigger + 0.5 * risk } else { *l < x.trigger - 0.5 * risk }).collect();
        ahead.sort_by(|a, b| (a - x.trigger).abs().partial_cmp(&(b - x.trigger).abs()).unwrap());
        let t1 = ahead.first().copied().unwrap_or(if x.long { x.trigger + 1.5 * risk } else { x.trigger - 1.5 * risk });
        let t2 = ahead.iter().copied().find(|l| (l - t1).abs() > risk * 0.5).unwrap_or(if x.long { x.trigger + 2.5 * risk } else { x.trigger - 2.5 * risk });
        let rr = (t2 - x.trigger).abs() / risk;
        if rr < 1.5 {
            continue;
        }
        let score = x.score.min(95.0);
        if best.as_ref().map(|b| score > b.score).unwrap_or(true) {
            best = Some(Advice {
                stance: if x.long { Stance::Long } else { Stance::Short },
                setup: x.setup.into(),
                entry_how: if x.long { format!("Buy stop above {} (only if price trades through it)", fmt(x.trigger)) } else { format!("Sell stop below {} (only if price trades through it)", fmt(x.trigger)) },
                entry: x.trigger,
                stop: x.stop,
                t1,
                t2,
                rr,
                score,
                why: x.why,
                exit: exit_rules(mode, x.long, x.trigger, x.stop, t1, t2, vwap),
                watch: vec![],
            });
        }
    }
    match best {
        Some(mut a) if filters.is_empty() => {
            if !vol_ok {
                a.why.push("Volume on the trigger candle is light: wait for it to pick up, or use half size.".into());
                a.score -= 8.0;
            }
            a
        }
        other => {
            let mut watch = vec![];
            let above: Vec<&Zone> = zones.iter().filter(|z| z.lo > last && z.kind.bias() != Some(true) && z.kind != ZoneKind::StopsBelow).take(2).collect();
            let below: Vec<&Zone> = zones.iter().filter(|z| z.hi < last && z.kind.bias() != Some(false) && z.kind != ZoneKind::StopsAbove).take(2).collect();
            if let Some(z) = below.first() {
                watch.push(format!("Long if price dips into {} ({}–{}) and holds with buying delta, or sweeps it and closes back above.", z.kind.label(), fmt(z.lo), fmt(z.hi)));
            }
            if let Some(z) = above.first() {
                watch.push(format!("Short if price tests {} ({}–{}) and fails with selling delta, or long on a close above it with stacked buy imbalances.", z.kind.label(), fmt(z.lo), fmt(z.hi)));
            }
            watch.push(format!("VWAP {}: a close back across it with delta agreeing is a trigger.", fmt(vwap)));
            let mut why = filters;
            if let Some(a) = &other {
                why.push(format!("Set-up on the last candle: {} ({} through {}, stop {}). Wait for it to confirm when trading is allowed.", a.setup, if a.stance == Stance::Long { "long" } else { "short" }, fmt(a.entry), fmt(a.stop)));
            }
            if why.is_empty() {
                why.push("No order-flow rule is lined up right now (or the reward is under 1.5× the risk). Stand aside and wait for price to reach a big-trader zone.".into());
            }
            Advice { stance: Stance::Wait, setup: "No trade yet".into(), entry_how: String::new(), entry: 0.0, stop: 0.0, t1: 0.0, t2: 0.0, rr: 0.0, score: 0.0, why, exit: vec![], watch }
        }
    }
}

/// Replays the rules candle by candle (each one only sees what was known at that time) and
/// records every long / short set-up and how it played out. One trade at a time.
#[allow(clippy::too_many_arguments)]
fn history(mode: Mode, mk: Market, groups: &[Vec<Bar>], bars: &[FootBar], sds: &[f64], prior: Option<&Profile>, zones: &[Zone], prev: &[Bar], row: f64, now: i64) -> Vec<Signal> {
    let step = if mode == Mode::Intraday { 60 } else { 3600 };
    let mut out: Vec<Signal> = vec![];
    let mut src: Vec<Bar> = vec![];
    for k in 0..bars.len().min(groups.len()) {
        src.extend_from_slice(&groups[k]);
        if k < 3 {
            continue;
        }
        if let Some(s) = out.last() {
            let busy_until = match s.outcome {
                Outcome::Open | Outcome::Waiting => usize::MAX,
                Outcome::NotTriggered => s.idx + 3,
                _ => s.exit.unwrap_or(s.idx),
            };
            if k <= busy_until {
                continue;
            }
        }
        let tk = groups[k].last().map(|b| b.t + step).unwrap_or(now);
        let p = profile_of(&src, row);
        let zk: Vec<Zone> = zones
            .iter()
            .filter(|z| {
                let session = matches!(z.kind, ZoneKind::Poc | ZoneKind::ValueHigh | ZoneKind::ValueLow | ZoneKind::Vwap);
                let from_before = z.t == now && matches!(z.kind, ZoneKind::PriorPoc | ZoneKind::PriorValueHigh | ZoneKind::PriorValueLow | ZoneKind::StopsAbove | ZoneKind::StopsBelow);
                from_before || (!session && z.t < tk && z.t != now)
            })
            .cloned()
            .collect();
        let a = advise(mode, mk, &bars[..=k], &p, prior, bars[k].vwap, sds.get(k).copied().unwrap_or(0.0), &zk, prev, tk, row);
        if a.stance == Stance::Wait {
            continue;
        }
        let long = a.stance == Stance::Long;
        let (outcome, filled, exit) = play_out(bars, k, long, a.entry, a.stop, a.t1, a.t2);
        out.push(Signal {
            idx: k,
            t: bars[k].t,
            long,
            setup: a.setup.clone(),
            entry: a.entry,
            stop: a.stop,
            t1: a.t1,
            t2: a.t2,
            rr: a.rr,
            score: a.score,
            why: a.why.first().cloned().unwrap_or_default(),
            outcome,
            filled,
            exit,
        });
    }
    out
}

/// What happened after a set-up on candle `k`: entry must trade within 3 candles; after target 1
/// the stop moves to break-even. A candle that touches both the stop and a target counts as a stop.
fn play_out(bars: &[FootBar], k: usize, long: bool, entry: f64, stop: f64, t1: f64, t2: f64) -> (Outcome, Option<usize>, Option<usize>) {
    let mut filled: Option<usize> = None;
    let mut got_t1 = false;
    for (j, b) in bars.iter().enumerate().skip(k + 1) {
        if filled.is_none() {
            if j > k + 3 {
                return (Outcome::NotTriggered, None, None);
            }
            // Price ran through the stop before the entry ever filled: the set-up is cancelled.
            if (long && b.l <= stop) || (!long && b.h >= stop) {
                return (Outcome::NotTriggered, None, None);
            }
            if (long && b.h >= entry) || (!long && b.l <= entry) {
                filled = Some(j);
            } else {
                continue;
            }
        }
        let sl = if got_t1 { entry } else { stop };
        if (long && b.l <= sl) || (!long && b.h >= sl) {
            return (if got_t1 { Outcome::Target1 } else { Outcome::Stopped }, filled, Some(j));
        }
        if (long && b.h >= t2) || (!long && b.l <= t2) {
            return (Outcome::Target2, filled, Some(j));
        }
        if (long && b.h >= t1) || (!long && b.l <= t1) {
            got_t1 = true;
        }
    }
    match filled {
        None if bars.len() - 1 > k + 3 => (Outcome::NotTriggered, None, None),
        None => (Outcome::Waiting, None, None),
        Some(f) => (Outcome::Open, Some(f), None),
    }
}

fn exit_rules(mode: Mode, long: bool, entry: f64, stop: f64, t1: f64, t2: f64, vwap: f64) -> Vec<String> {
    let side = if long { "below" } else { "above" };
    let mut v = vec![
        format!("Stop: {} (exit at once if a candle closes {side} it; never widen it).", fmt(stop)),
        format!("Target 1: {}. Take half off there and move the stop to break-even ({}).", fmt(t1), fmt(entry)),
        format!("Target 2: {}. Close the rest, or trail the stop behind each new footprint candle's {}.", fmt(t2), if long { "low" } else { "high" }),
        format!("Get out early if delta flips hard against you for two candles, or price closes back {side} VWAP {}.", fmt(vwap)),
    ];
    if mode == Mode::Intraday {
        v.push("Intraday: be flat 10 minutes before the close.".into());
    } else {
        v.push("Interday: re-check each day; exit if a daily candle closes back inside the zone you broke out of.".into());
    }
    v
}

/// Advice for a position the user already holds.
pub fn manage(r: &Read, long: bool, entry: f64) -> Vec<String> {
    let last = r.last;
    let b = r.bars.last().unwrap();
    let pnl = if long { last - entry } else { entry - last };
    let against: f64 = r.bars.iter().rev().take(2).map(|x| x.delta).sum::<f64>() * if long { -1.0 } else { 1.0 };
    let mut v = vec![format!("Now {} · {} {} per share.", fmt(last), if pnl >= 0.0 { "up" } else { "down" }, fmt(pnl.abs()))];
    // Nearest protective zone behind the position and next zone ahead.
    let behind = r.zones.iter().filter(|z| if long { z.hi < last } else { z.lo > last }).min_by(|a, b| (a.mid() - last).abs().partial_cmp(&(b.mid() - last).abs()).unwrap());
    let ahead = r.zones.iter().filter(|z| if long { z.lo > last } else { z.hi < last }).min_by(|a, b| (a.mid() - last).abs().partial_cmp(&(b.mid() - last).abs()).unwrap());
    if let Some(z) = behind {
        let s = if long { z.lo - r.profile.row } else { z.hi + r.profile.row };
        v.push(format!("Keep the stop just {} {} ({}): {}.", if long { "under" } else { "over" }, z.kind.label().to_lowercase(), fmt(s), fmt_rng(z)));
    }
    if let Some(z) = ahead {
        v.push(format!("Next big-trader level ahead: {} at {}. Take profit into it if the footprint shows {} there.", z.kind.label().to_lowercase(), fmt_rng(z), if long { "selling absorption or sell imbalances" } else { "buying absorption or buy imbalances" }));
    }
    if against > 0.0 && against > 0.3 * b.v {
        v.push("Warning: the last two candles' delta is strongly against you. Tighten the stop or take some off.".into());
    } else {
        v.push("Delta is not against you: hold while price stays on the right side of VWAP.".into());
    }
    if (long && last < r.vwap) || (!long && last > r.vwap) {
        v.push(format!("Price is on the wrong side of VWAP ({}): the trade is weak; exit on the next failed retest.", fmt(r.vwap)));
    }
    v
}

fn fmt_rng(z: &Zone) -> String {
    if (z.hi - z.lo).abs() < 1e-9 {
        fmt(z.lo)
    } else {
        format!("{}–{}", fmt(z.lo), fmt(z.hi))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars_from(prices: &[(f64, f64)], start: i64, step: i64) -> Vec<Bar> {
        prices.iter().enumerate().map(|(i, (c, v))| {
            let o = if i == 0 { *c } else { prices[i - 1].0 };
            Bar { t: start + i as i64 * step, o, h: c.max(o) + 0.05, l: c.min(o) - 0.05, c: *c, v: *v }
        }).collect()
    }

    #[test]
    fn profile_and_footprint() {
        // Two sessions of 1-minute bars (US: 14:30 UTC open).
        let d1 = 1796745000; // a weekday 14:30 UTC
        let mut src = vec![];
        let p1: Vec<(f64, f64)> = (0..120).map(|i| (100.0 + ((i as f64) * 0.1).sin(), 1000.0)).collect();
        src.extend(bars_from(&p1, d1, 60));
        let p2: Vec<(f64, f64)> = (0..90).map(|i| (100.5 + i as f64 * 0.02, if i == 60 { 9000.0 } else { 1000.0 })).collect();
        src.extend(bars_from(&p2, d1 + 86400, 60));
        let r = analyse("NASDAQ:TEST", &src, Mode::Intraday, 5, d1 + 86400 + 90 * 60).unwrap();
        assert_eq!(r.bars.len(), 18);
        assert!(r.profile.val <= r.profile.poc && r.profile.poc <= r.profile.vah);
        assert!(r.prior.is_some());
        let fb = &r.bars[0];
        assert!((fb.buy + fb.sell - fb.v).abs() / fb.v < 0.01);
        assert!(r.zones.iter().any(|z| z.kind == ZoneKind::BigBuyer || z.kind == ZoneKind::AbsorbSell));
        // Advice is either a trade with R:R ≥ 1.5 or a wait with things to watch.
        match r.advice.stance {
            Stance::Wait => assert!(!r.advice.watch.is_empty()),
            _ => assert!(r.advice.rr >= 1.5),
        }
        for x in &r.signals {
            assert!(x.idx < r.bars.len() && x.rr >= 1.5);
            assert!(if x.long { x.stop < x.entry && x.t1 > x.entry } else { x.stop > x.entry && x.t1 < x.entry });
        }
        assert!(!steps(&r, 100.0).is_empty());
    }

    #[test]
    fn play_out_rules() {
        let fb = |h: f64, l: f64| FootBar { t: 0, o: l, h, l, c: h, v: 1.0, buy: 0.0, sell: 0.0, delta: 0.0, cum_delta: 0.0, poc: l, cells: vec![], vwap: l };
        // Long: entry 101, stop 99, T1 103, T2 105.
        let bars = vec![fb(100.5, 100.0), fb(101.5, 100.5), fb(103.5, 101.0), fb(105.5, 103.0)];
        assert_eq!(play_out(&bars, 0, true, 101.0, 99.0, 103.0, 105.0), (Outcome::Target2, Some(1), Some(3)));
        let bars = vec![fb(100.5, 100.0), fb(101.5, 100.5), fb(100.0, 98.5)];
        assert_eq!(play_out(&bars, 0, true, 101.0, 99.0, 103.0, 105.0).0, Outcome::Stopped);
        // T1 then back to entry: break-even exit counts as target 1.
        let bars = vec![fb(100.5, 100.0), fb(103.5, 100.5), fb(102.0, 100.5)];
        assert_eq!(play_out(&bars, 0, true, 101.0, 99.0, 103.0, 105.0).0, Outcome::Target1);
        // Short that never trades through the entry.
        let bars = vec![fb(100.5, 100.0), fb(101.0, 100.2), fb(101.0, 100.2), fb(101.0, 100.2), fb(101.0, 100.2)];
        assert_eq!(play_out(&bars, 0, false, 99.5, 101.5, 98.0, 97.0).0, Outcome::NotTriggered);
        // Short whose stop is run before the entry fills: cancelled, not a loss.
        let bars = vec![fb(100.5, 100.0), fb(102.0, 100.2), fb(100.0, 99.0)];
        assert_eq!(play_out(&bars, 0, false, 99.5, 101.5, 98.0, 97.0).0, Outcome::NotTriggered);
    }

    #[test]
    fn rows() {
        assert_eq!(nice_row(1.4), 0.1);
        assert_eq!(nice_row(0.14), 0.01);
        assert_eq!(nice_row(30.0), 2.5);
    }
}
