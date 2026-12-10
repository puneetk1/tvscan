//! A plain trade plan for any stock: ENTER now, UPCOMING (a setup is forming: what to wait
//! for), WAIT (nothing to do), STAY AWAY (conditions where trades usually fail), or EXIT
//! (breakdown: get out / stay out). Each plan carries entry, stop, target, the price that
//! triggers it and the level where holders should exit.
//!
//! Built on the rule-based signal engine (daily bars), so the same logic drives the
//! dashboard, movers, analysis, chart agent, news and the agent pool.

use crate::bars::{self, Timeframe};
use crate::scanner::Scanner;
use crate::signals::{self, Action, Params, Signal};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stance {
    /// Confirmed breakout: entry is valid now.
    Enter,
    /// A setup is forming; `trigger` says what to wait for.
    Upcoming,
    /// No setup either way.
    Wait,
    /// Conditions where trades usually fail (choppy, extended, earnings, thin volume…).
    StayAway,
    /// Confirmed breakdown: exit longs / stay out.
    Exit,
}

impl Stance {
    pub fn label(&self) -> &'static str {
        match self {
            Stance::Enter => "ENTER",
            Stance::Upcoming => "UPCOMING",
            Stance::Wait => "WAIT",
            Stance::StayAway => "STAY AWAY",
            Stance::Exit => "EXIT",
        }
    }
    /// Sort order: most actionable first.
    pub fn rank(&self) -> u8 {
        match self {
            Stance::Enter => 0,
            Stance::Upcoming => 1,
            Stance::Exit => 2,
            Stance::StayAway => 3,
            Stance::Wait => 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub symbol: String,
    pub stance: Stance,
    /// One-line instruction, e.g. "Buy if it closes above 231.40 on 1.5x volume".
    pub headline: String,
    pub close: f64,
    pub entry: Option<f64>,
    pub stop: Option<f64>,
    pub target: Option<f64>,
    /// Price that turns an UPCOMING/WAIT plan into an entry.
    pub trigger: Option<f64>,
    /// Holders: exit on a close below this.
    pub exit_below: f64,
    /// Distance to the trigger in % (positive = price must rise).
    pub to_trigger_pct: Option<f64>,
    pub score: f64,
    pub why: Vec<String>,
    pub earnings_days: Option<f64>,
    /// Which side the trend allows: "Long", "Short", "Long or short" or "None" (stay away).
    #[serde(default)]
    pub side: String,
    /// The short trade: sell short on a close below `short_entry`, stop and target.
    #[serde(default)]
    pub short_entry: Option<f64>,
    #[serde(default)]
    pub short_stop: Option<f64>,
    #[serde(default)]
    pub short_target: Option<f64>,
    /// The long trade as [entry, stop, target]: the active plan, or a close above the breakout level.
    #[serde(default)]
    pub long_levels: Option<[f64; 3]>,
    /// How long the trade is meant to be held, e.g. "Swing: 2–10 trading days …".
    #[serde(default)]
    pub hold: String,
}

/// Longest hold for a daily-chart (swing) plan before it is re-checked, in trading days.
pub const SWING_MAX_DAYS: u32 = 10;

/// Holding rule for a plan built on `tf` bars.
pub fn hold_rule(tf: crate::bars::Timeframe, exit_below: f64) -> String {
    if tf == crate::bars::Timeframe::Daily {
        format!(
            "Swing (multi-day): hold up to {SWING_MAX_DAYS} trading days. Out at the target, the stop, a daily close below {exit_below:.2}, or after {SWING_MAX_DAYS} days if neither hit. Use a GTC order."
        )
    } else {
        "Intraday: same-day trade on intraday bars. Out at the target or the stop, and flat before the close (never held overnight). Use a DAY order.".to_string()
    }
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Turn a daily signal into a plan.
/// A recent IPO: too little history for the indicator rules, so trade its post-listing range.
fn new_listing(sig: &Signal, earnings_ts: Option<i64>) -> Plan {
    let close = sig.ind.close;
    let (high, low) = (sig.breakout_level, sig.breakdown_level);
    let days = sig.bars;
    let earnings_days = earnings_ts.map(|t| (t - chrono::Utc::now().timestamp()) as f64 / 86_400.0).filter(|d| *d > -1.0);
    let pct = |lvl: f64| if close > 0.0 { r2((lvl - close) / close * 100.0) } else { 0.0 };
    let (stance, headline, trigger) = if close < low {
        (Stance::StayAway, format!("New listing ({days} days) below its post-IPO low {low:.2}: stay out until it closes back above."), Some(low))
    } else if close >= high {
        (
            Stance::Upcoming,
            format!("New listing ({days} days) at a fresh post-IPO high (prior high {high:.2}). Wait a few days for it to hold above {high:.2}; exit below {low:.2}."),
            Some(high),
        )
    } else if close >= high * 0.97 {
        (
            Stance::Upcoming,
            format!("New listing ({days} days) near its post-IPO high {high:.2}: a close above it on volume is the IPO-high breakout. Exit below {low:.2}."),
            Some(high),
        )
    } else {
        (
            Stance::Wait,
            format!("New listing ({days} days) inside its post-IPO range {low:.2}-{high:.2}. Watch for a close above {high:.2}; stay out below {low:.2}."),
            Some(high),
        )
    };
    let mut why = vec![format!("Only {days} trading days since listing: EMAs, RSI, ADX and ATR need more history, so the usual signals are off.")];
    why.extend(sig.reasons.iter().take(2).cloned());
    Plan {
        symbol: sig.symbol.clone(),
        stance,
        headline,
        close,
        entry: None,
        stop: None,
        target: None,
        trigger,
        exit_below: low,
        to_trigger_pct: trigger.map(pct).filter(|d| *d > 0.0),
        score: sig.score,
        why,
        earnings_days,
        side: if stance == Stance::StayAway { "None".into() } else { "Long".into() },
        short_entry: None,
        short_stop: None,
        short_target: None,
        long_levels: None,
        hold: hold_rule(sig.timeframe, low),
    }
}

pub fn from_signal(sig: &Signal, earnings_ts: Option<i64>, p: &Params) -> Plan {
    if sig.bars > 0 && sig.bars < crate::signals::NEW_LISTING_BARS {
        return new_listing(sig, earnings_ts);
    }
    let i = &sig.ind;
    let close = i.close;
    let atr = i.atr;
    let earnings_days = earnings_ts.map(|t| (t - chrono::Utc::now().timestamp()) as f64 / 86_400.0).filter(|d| *d > -1.0);
    let uptrend = close > i.ema50 && (i.ema200.is_nan() || i.ema50 > i.ema200);
    let choppy = i.chop > 61.8 || i.adx < 18.0;
    let squeeze = sig.reasons.iter().any(|r| r.starts_with("Bollinger squeeze"));
    let near = |lvl: f64, pct: f64| lvl > 0.0 && close < lvl && (lvl - close) / close * 100.0 <= pct;
    let long_plan = |entry: f64| -> (f64, f64, f64) {
        let mut stop = (sig.breakout_level - atr).max(i.ema20 - 0.5 * atr);
        if !(stop < entry) {
            stop = entry - atr;
        }
        (r2(entry), r2(stop), r2(entry + p.reward_r * (entry - stop)))
    };
    let key_warning = || {
        let keys = ["Earnings", "Choppy", "Extended", "overbought", "Thin volume", "Downtrend"];
        // Most important reason first: earnings gap risk beats chop, chop beats extension…
        keys.iter()
            .find_map(|k| sig.warnings.iter().find(|w| w.contains(k)))
            .or(sig.warnings.first())
            .cloned()
            .unwrap_or_else(|| "conditions where breakouts usually fail".into())
    };
    // Holders exit below the stop of an active plan, otherwise below support / the breakdown level.
    let support_exit = sig.supports.first().copied().filter(|s| *s > sig.breakdown_level).unwrap_or(sig.breakdown_level);

    let mut why: Vec<String> = sig.reasons.iter().take(3).cloned().collect();
    let (stance, headline, entry, stop, target, trigger) = match sig.action {
        Action::BuyBreakout => (
            Stance::Enter,
            format!(
                "Breakout confirmed: buy near {:.2}, stop {:.2}, target {:.2}. Don't chase above {:.2}.",
                sig.entry.unwrap_or(close),
                sig.stop.unwrap_or(0.0),
                sig.target.unwrap_or(0.0),
                i.ema20 + 3.0 * atr
            ),
            sig.entry,
            sig.stop,
            sig.target,
            None,
        ),
        Action::SellBreakdown => {
            why = sig.warnings.iter().take(3).cloned().collect();
            (
                Stance::Exit,
                format!("Broke below support {:.2} on volume: exit longs, stay out. A close back above {:.2} cancels this.", sig.breakdown_level, sig.stop.unwrap_or(sig.breakdown_level)),
                None,
                None,
                None,
                None,
            )
        }
        Action::Avoid => {
            why = sig.warnings.iter().take(3).cloned().collect();
            (Stance::StayAway, format!("Stay away: {}.", key_warning().trim_end_matches('.')), None, None, None, None)
        }
        Action::Watch => {
            let trig = r2(sig.breakout_level + 0.01);
            let (e, s, t) = long_plan(trig);
            (
                Stance::Upcoming,
                format!("Setup forming: buy only if it closes above {trig:.2} on {:.1}x volume. Then stop {s:.2}, target {t:.2}.", p.vol_mult),
                Some(e),
                Some(s),
                Some(t),
                Some(trig),
            )
        }
        Action::Neutral => {
            let trig = r2(sig.breakout_level + 0.01);
            let forming = uptrend && !choppy && (near(sig.breakout_level, 4.0) || squeeze);
            let catalyst = earnings_days.map(|d| (3.0..=10.0).contains(&d)).unwrap_or(false);
            if close < sig.breakdown_level {
                why = sig.warnings.iter().take(3).cloned().collect();
                (
                    Stance::StayAway,
                    format!(
                        "Already below support {:.2} (on light volume, so not a confirmed breakdown): stay out until it closes back above {:.2}. Holders: this is the exit signal.",
                        sig.breakdown_level, sig.breakdown_level
                    ),
                    None,
                    None,
                    None,
                    Some(r2(sig.breakdown_level)),
                )
            } else if forming {
                let (e, s, t) = long_plan(trig);
                let mut h = format!("Coiling under {:.2}{}: buy on a close above {trig:.2} with volume. Then stop {s:.2}, target {t:.2}.", sig.breakout_level, if squeeze { " in a Bollinger squeeze" } else { "" });
                if catalyst {
                    h.push_str(&format!(" Earnings in {:.0} days.", earnings_days.unwrap_or(0.0)));
                }
                (Stance::Upcoming, h, Some(e), Some(s), Some(t), Some(trig))
            } else if catalyst && !choppy {
                (
                    Stance::Upcoming,
                    format!("Earnings in {:.0} days: a move is likely. Wait for the report, then trade a close above {:.2} or below {:.2}.", earnings_days.unwrap_or(0.0), sig.breakout_level, sig.breakdown_level),
                    None,
                    None,
                    None,
                    Some(trig),
                )
            } else {
                why = sig.warnings.iter().chain(sig.reasons.iter()).take(3).cloned().collect();
                (
                    Stance::Wait,
                    format!("No setup. A close above {:.2} would be a breakout; below {:.2} a breakdown.", sig.breakout_level, sig.breakdown_level),
                    None,
                    None,
                    None,
                    Some(trig),
                )
            }
        }
    };
    let exit_below = r2(stop.unwrap_or(support_exit));
    // The short side: sell short on a close under the breakdown level, stop back above it.
    let downtrend = close < i.ema50 && (i.ema200.is_nan() || i.ema50 < i.ema200);
    let (short_entry, short_stop, short_target) = if sig.breakdown_level > 0.0 && atr > 0.0 {
        let e = if stance == Stance::Exit { close } else { (sig.breakdown_level - 0.01).min(close) };
        let mut st = (sig.breakdown_level + atr).min(i.ema20 + 0.5 * atr);
        if !(st > e) {
            st = e + atr;
        }
        (Some(r2(e)), Some(r2(st)), Some(r2((e - p.reward_r * (st - e)).max(0.01))))
    } else {
        (None, None, None)
    };
    let side = match stance {
        Stance::StayAway => "None",
        Stance::Enter | Stance::Upcoming => "Long",
        Stance::Exit => "Short",
        Stance::Wait if choppy => "None",
        Stance::Wait if uptrend => "Long",
        Stance::Wait if downtrend => "Short",
        Stance::Wait => "Long or short",
    }
    .to_string();
    let long_levels = match (entry, stop, target) {
        (Some(e), Some(s), Some(t)) => Some([e, s, t]),
        _ if sig.breakout_level > 0.0 && atr > 0.0 => {
            let (e, s, t) = long_plan(r2(sig.breakout_level + 0.01).max(close));
            Some([e, s, t])
        }
        _ => None,
    };
    Plan {
        symbol: sig.symbol.clone(),
        stance,
        headline,
        close,
        entry,
        stop,
        target,
        trigger,
        exit_below,
        // Only meaningful for setups that are close to triggering.
        to_trigger_pct: trigger.filter(|_| matches!(stance, Stance::Upcoming | Stance::StayAway)).map(|t| r2((t / close - 1.0) * 100.0)),
        score: sig.score,
        why,
        earnings_days: earnings_days.map(|d| (d * 10.0).round() / 10.0),
        side,
        short_entry,
        short_stop,
        short_target,
        long_levels,
        hold: hold_rule(sig.timeframe, exit_below),
    }
}

/// Plans for many tickers at once (daily bars, 8 at a time). `earnings` maps bare symbols to
/// the next earnings timestamp, when known. Failures are returned as (symbol, error).
pub async fn for_tickers(sc: &Scanner, tickers: &[String], earnings: &HashMap<String, i64>) -> (Vec<Plan>, Vec<(String, String)>) {
    use std::sync::Arc;
    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let mut set = tokio::task::JoinSet::new();
    let mut seen = std::collections::HashSet::new();
    for t in tickers {
        if !seen.insert(crate::market::qsym(t)) {
            continue;
        }
        let (http, t, sem, e) = (sc.http().clone(), t.clone(), sem.clone(), earnings.get(&crate::market::qsym(t)).copied());
        set.spawn(async move {
            let _p = sem.acquire_owned().await;
            let r = bars::fetch(&http, &t, Timeframe::Daily).await.and_then(|b| {
                if b.len() < 5 {
                    anyhow::bail!("not enough price history");
                }
                let p = Params::default();
                let (sig, _) = signals::analyze(&crate::market::qsym(&t), Timeframe::Daily, &b, e, &p);
                Ok(from_signal(&sig, e, &p))
            });
            (t, r)
        });
    }
    let (mut ok, mut bad) = (vec![], vec![]);
    while let Some(Ok((t, r))) = set.join_next().await {
        match r {
            Ok(p) => ok.push(p),
            Err(e) => bad.push((crate::market::qsym(&t), format!("{e:#}"))),
        }
    }
    ok.sort_by(|a, b| a.stance.rank().cmp(&b.stance.rank()).then(b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)));
    (ok, bad)
}

/// Parse a typed list like "AAPL, msft nvda;TSLA" into unique upper-case tickers.
pub fn parse_list(s: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for w in s.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let w = w.trim().trim_start_matches('$').to_ascii_uppercase();
        let ok = !w.is_empty() && w.len() <= 20 && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '!'));
        if ok && !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bars::Bar;

    fn bars(f: impl Fn(usize) -> (f64, f64)) -> Vec<Bar> {
        (0..260)
            .map(|k| {
                let (c, v) = f(k);
                Bar { t: k as i64 * 86_400, o: c * 0.995, h: c * 1.01, l: c * 0.99, c, v }
            })
            .collect()
    }

    #[test]
    fn parses_lists() {
        assert_eq!(parse_list("aapl, $msft  nvda;AAPL NASDAQ:TSLA"), vec!["AAPL", "MSFT", "NVDA", "NASDAQ:TSLA"]);
        assert!(parse_list(" , ;").is_empty());
    }

    #[test]
    fn breakout_is_enter_and_breakdown_is_exit() {
        let p = Params::default();
        // Steady uptrend, then a high-volume push to a new high.
        let b = bars(|k| if k < 259 { (100.0 + k as f64 * 0.3 + (k as f64 * 0.7).sin() * 2.0, 1e6) } else { (100.0 + 259.0 * 0.3 + 6.0, 3e6) });
        let (sig, _) = signals::analyze("UP", Timeframe::Daily, &b, None, &p);
        let plan = from_signal(&sig, None, &p);
        assert!(matches!(plan.stance, Stance::Enter | Stance::StayAway | Stance::Upcoming), "{:?} {}", plan.stance, plan.headline);
        assert!(plan.exit_below < plan.close);

        let b = bars(|k| if k < 259 { (300.0 - k as f64 * 0.5 + (k as f64 * 0.7).sin() * 2.0, 1e6) } else { (300.0 - 259.0 * 0.5 - 8.0, 3e6) });
        let (sig, _) = signals::analyze("DN", Timeframe::Daily, &b, None, &p);
        let plan = from_signal(&sig, None, &p);
        assert!(matches!(plan.stance, Stance::Exit | Stance::StayAway), "{:?} {}", plan.stance, plan.headline);
    }

    #[test]
    fn earnings_soon_is_stay_away() {
        let p = Params::default();
        let b = bars(|k| (100.0 + k as f64 * 0.2 + (k as f64 * 0.7).sin() * 2.0, 1e6));
        let soon = chrono::Utc::now().timestamp() + 86_400;
        let (sig, _) = signals::analyze("E", Timeframe::Daily, &b, Some(soon), &p);
        let plan = from_signal(&sig, Some(soon), &p);
        assert_eq!(plan.stance, Stance::StayAway, "{}", plan.headline);
        assert!(plan.headline.contains("Earnings"));
    }
}
