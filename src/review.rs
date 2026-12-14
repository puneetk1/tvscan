//! Position review: what to do with what you already hold.
//!
//! For each open position it works out the P&L, reads the daily chart, asks every daily strategy
//! what it would do now, weighs the news mood, analyst view and earnings date, and gives one
//! verdict (hold, take profit, tighten the stop, exit) with the reasons, the risks and a suggested
//! stop and target.
//!
//! Advisory only: nothing here places, changes or cancels an order.

use crate::algo::{self, Tf};
use crate::bars::{Bar, Timeframe};
use crate::market::Market;
use crate::sentiment::{Analyst, Mood};
use crate::signals::{Action, Params, Signal};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One open position, from the broker or from tvscan's own algo record.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Holding {
    pub symbol: String,
    /// Signed: positive long, negative short.
    pub qty: f64,
    pub avg_cost: f64,
    /// Latest price from the broker, when it gave one.
    #[serde(default)]
    pub price: Option<f64>,
    /// Stop and target the algo set, when tvscan opened the position.
    #[serde(default)]
    pub stop: Option<f64>,
    #[serde(default)]
    pub target: Option<f64>,
    /// Strategy that opened it (algo positions).
    #[serde(default)]
    pub strategy: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Hold,
    TakeProfit,
    Tighten,
    Exit,
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Hold => "HOLD",
            Verdict::TakeProfit => "TAKE PROFIT",
            Verdict::Tighten => "TIGHTEN STOP",
            Verdict::Exit => "EXIT",
        }
    }
}

/// What one strategy thinks of the stock right now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StratVote {
    pub key: String,
    pub name: String,
    /// 1 long, -1 short, 0 flat: where the strategy would be after replaying the recent bars.
    pub state: i8,
    /// Same direction as the position.
    pub agrees: bool,
    /// Opposite direction to the position.
    pub against: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Headline {
    pub title: String,
    pub source: String,
    pub age_min: i64,
    pub url: String,
    /// -1 .. +1 headline tone.
    pub tone: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Review {
    pub symbol: String,
    /// "long" or "short".
    pub side: String,
    pub qty: f64,
    pub avg_cost: f64,
    pub last: f64,
    pub value: f64,
    pub pnl: f64,
    pub pnl_pct: f64,
    /// How far price has moved for (+) or against (−) the position, in daily ATRs.
    pub pnl_atr: Option<f64>,
    pub verdict: Verdict,
    pub verdict_label: String,
    /// One plain sentence: what to do.
    pub advice: String,
    /// 0..100: how strongly the evidence points to the verdict.
    pub confidence: u8,
    /// −100..+100: evidence for (+) or against (−) keeping the position.
    pub score: i32,
    pub reasons: Vec<String>,
    pub risks: Vec<String>,
    pub stop: Option<f64>,
    pub stop_why: String,
    pub target: Option<f64>,
    pub target_why: String,
    pub algo_stop: Option<f64>,
    pub strategy: Option<String>,
    /// Daily chart signal, e.g. "SELL (breakdown)".
    pub chart: String,
    pub trend: String,
    pub rsi: Option<f64>,
    pub atr: Option<f64>,
    pub strategies: Vec<StratVote>,
    pub agree: usize,
    pub against: usize,
    pub mood: Mood,
    pub analyst: String,
    pub analyst_upside: Option<f64>,
    pub headlines: Vec<Headline>,
    pub earnings_days: Option<f64>,
    /// Data that could not be loaded (the review is then partial).
    pub error: Option<String>,
}

/// Everything [`assess`] weighs, already fetched.
pub struct Inputs<'a> {
    pub h: &'a Holding,
    pub last: f64,
    pub sig: Option<&'a Signal>,
    pub votes: Vec<StratVote>,
    pub mood: Mood,
    pub analyst: Option<&'a Analyst>,
    pub headlines: Vec<Headline>,
    pub earnings_days: Option<f64>,
    pub error: Option<String>,
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn strat_name(key: &str) -> String {
    algo::info(key).map(|i| i.name.to_string()).unwrap_or_else(|| key.to_string())
}

/// Weigh the evidence and give the verdict. Pure: no network.
pub fn assess(x: Inputs) -> Review {
    let h = x.h;
    let dir = if h.qty < 0.0 { -1.0 } else { 1.0 };
    let long = dir > 0.0;
    let qty = h.qty.abs();
    let last = x.last;
    let pnl = (last - h.avg_cost) * h.qty;
    let pnl_pct = if h.avg_cost > 0.0 { (last / h.avg_cost - 1.0) * 100.0 * dir } else { 0.0 };
    let atr = x.sig.map(|s| s.ind.atr).filter(|a| a.is_finite() && *a > 0.0);
    let pnl_atr = atr.map(|a| (last - h.avg_cost) * dir / a);

    let mut score = 0.0_f64;
    let mut reasons: Vec<String> = vec![];
    let mut risks: Vec<String> = vec![];
    let mut trend = "n/a".to_string();
    let mut chart = "n/a".to_string();
    let mut stretched = false;
    let with = |good: bool| if good { "for" } else { "against" };

    // ── the daily chart ──
    if let Some(s) = x.sig {
        let i = &s.ind;
        let t = if i.close > i.ema20 && i.ema20 > i.ema50 {
            1.0
        } else if i.close < i.ema20 && i.ema20 < i.ema50 {
            -1.0
        } else if i.close > i.ema50 {
            0.5
        } else {
            -0.5
        };
        trend = match t {
            t if t >= 1.0 => "uptrend (price > 20 EMA > 50 EMA)",
            t if t <= -1.0 => "downtrend (price < 20 EMA < 50 EMA)",
            t if t > 0.0 => "mixed, above the 50 EMA",
            _ => "mixed, below the 50 EMA",
        }
        .to_string();
        score += 20.0 * t * dir;
        reasons.push(format!("Daily trend: {trend}, which is {} a {}.", with(t * dir > 0.0), if long { "long" } else { "short" }));
        chart = s.action.label().to_string();
        match s.action {
            Action::BuyBreakout => {
                score += 15.0 * dir;
                reasons.push(format!("Chart: confirmed breakout above {:.2} ({} the position).", s.breakout_level, with(long)));
            }
            Action::SellBreakdown => {
                score -= 15.0 * dir;
                reasons.push(format!("Chart: confirmed breakdown below {:.2} ({} the position).", s.breakdown_level, with(!long)));
            }
            _ => {}
        }
        let mom = if i.macd > i.macd_signal { 1.0 } else { -1.0 };
        score += 5.0 * mom * dir;
        if i.rsi.is_finite() {
            if long && i.rsi >= 75.0 || !long && i.rsi <= 25.0 {
                stretched = true;
                score -= 5.0;
                reasons.push(format!("RSI {:.0}: the move is stretched, a good place to take some profit.", i.rsi));
            } else if long && i.rsi <= 30.0 || !long && i.rsi >= 70.0 {
                reasons.push(format!("RSI {:.0}: stretched against the position, a bounce is likely before more of the move.", i.rsi));
            }
        }
        for w in s.warnings.iter().take(2) {
            risks.push(w.clone());
        }
    } else {
        risks.push("No daily chart data: the verdict leans on news and P&L only.".into());
    }

    // ── what the strategies say ──
    let agree = x.votes.iter().filter(|v| v.agrees).count();
    let against = x.votes.iter().filter(|v| v.against).count();
    if !x.votes.is_empty() {
        score += (8.0 * (agree as f64 - against as f64)).clamp(-30.0, 30.0);
        let flat = x.votes.len() - agree - against;
        reasons.push(format!("Strategies: {agree} of {} would hold this {}, {against} would be on the other side, {flat} flat.", x.votes.len(), if long { "long" } else { "short" }));
    }
    if let Some(k) = &h.strategy {
        if let Some(v) = x.votes.iter().find(|v| &v.key == k) {
            if v.agrees {
                score += 10.0;
                reasons.push(format!("{} (the strategy that opened it) still wants to be in.", v.name));
            } else {
                score -= 15.0;
                reasons.push(format!("{} (the strategy that opened it) would be {} now: its reason for the trade has run its course.", v.name, if v.against { "on the other side" } else { "out" }));
            }
        }
    }

    // ── news and analysts ──
    if x.mood.headlines > 0 || x.analyst.is_some() {
        score += x.mood.score * 0.2 * dir;
        reasons.push(format!("News & analysts: {} ({:+.0}). {}", x.mood.label, x.mood.score, x.mood.summary));
    }
    let upside = x.analyst.and_then(|a| a.upside_pct());
    if let Some(u) = upside {
        let u_dir = u * dir;
        if u_dir > 15.0 {
            score += 5.0;
        } else if u_dir < -5.0 {
            score -= 5.0;
            risks.push(format!("Analysts' average target is {u:+.0}% from here: {} the position.", with(false)));
        }
    }
    if let Some(d) = x.earnings_days {
        if (0.0..=5.0).contains(&d) {
            risks.push(format!("Earnings in {d:.0} day(s): price can gap past any stop."));
        }
    }

    let score = score.clamp(-100.0, 100.0);

    // ── suggested stop and target ──
    let (mut stop, mut stop_why, mut target, mut target_why) = (None, String::new(), None, String::new());
    if let Some(a) = atr {
        let sup = x.sig.map(|s| {
            if long {
                s.supports.iter().copied().filter(|v| *v < last && *v > last - 3.0 * a).fold(f64::NAN, f64::max)
            } else {
                s.resistances.iter().copied().filter(|v| *v > last && *v < last + 3.0 * a).fold(f64::NAN, f64::min)
            }
        });
        let mut st = last - 2.0 * a * dir;
        stop_why = "2 × ATR from the price".into();
        if let Some(l) = sup.filter(|v| v.is_finite()) {
            let s2 = l - 0.25 * a * dir;
            if (s2 - st) * dir > 0.0 {
                st = s2;
                stop_why = format!("just {} the nearest {} at {l:.2}", if long { "below" } else { "above" }, if long { "support" } else { "resistance" });
            }
        }
        if pnl_atr.unwrap_or(0.0) >= 1.0 && (h.avg_cost - st) * dir > 0.0 {
            st = h.avg_cost;
            stop_why = "break-even: the trade is up more than 1 ATR, so don't let it turn into a loss".into();
        }
        if let Some(cur) = h.stop.filter(|s| (last - s) * dir > 0.0) {
            if (cur - st) * dir > 0.0 {
                st = cur;
                stop_why = "the algo's current stop (already tighter)".into();
            }
        }
        stop = Some(r2(st));
        let lvl = x.sig.map(|s| {
            if long {
                s.resistances.iter().copied().filter(|v| *v > last).fold(f64::NAN, f64::min)
            } else {
                s.supports.iter().copied().filter(|v| *v < last).fold(f64::NAN, f64::max)
            }
        });
        let (t, why) = match (h.target.filter(|t| (t - last) * dir > 0.0), lvl.filter(|v| v.is_finite())) {
            (Some(t), _) => (t, "the algo's target".to_string()),
            (None, Some(l)) => (l, format!("the next {} on the daily chart", if long { "resistance" } else { "support" })),
            (None, None) => (last + 2.0 * a * dir, "2 × ATR from the price".to_string()),
        };
        target = Some(r2(t));
        target_why = why;
    }
    let near_target = match (target, atr) {
        (Some(t), Some(a)) => (t - last).abs() <= 0.5 * a,
        _ => false,
    };

    // ── verdict ──
    let stop_hit = h.stop.map(|s| (last - s) * dir <= 0.0).unwrap_or(false);
    let pa = pnl_atr.unwrap_or(0.0);
    let (verdict, advice, mut conf) = if stop_hit {
        (Verdict::Exit, format!("Price {last:.2} is through the stop at {:.2}: close it, the plan said this trade is wrong.", h.stop.unwrap_or(0.0)), 90.0)
    } else if score <= -35.0 {
        if pnl < 0.0 {
            (Verdict::Exit, "Cut the loss: the chart, the strategies and the news point against this position.".to_string(), 55.0 + score.abs() / 2.0)
        } else {
            (Verdict::TakeProfit, "Book the gain: the setup that made it work has turned.".to_string(), 55.0 + score.abs() / 2.0)
        }
    } else if pa <= -2.0 && score < 0.0 {
        (Verdict::Exit, format!("Cut the loss: it is {:.1} ATR against you and nothing on the chart or in the news supports it.", -pa), 60.0 + score.abs() / 3.0)
    } else if pa >= 3.0 || (pa >= 1.5 && (stretched || near_target)) {
        (Verdict::TakeProfit, "Take some profit (a third to a half) and move the stop to protect the rest.".to_string(), 55.0 + pa.min(5.0) * 5.0)
    } else if score <= -12.0 {
        (Verdict::Tighten, "Keep it, but tighten the stop: the evidence is turning against it.".to_string(), 50.0 + score.abs() / 2.0)
    } else {
        (Verdict::Hold, if score >= 25.0 { "Hold: the trend, the strategies and the news support it." } else { "Hold with the stop in place: nothing says get out yet." }.to_string(), 45.0 + score.max(0.0) / 2.0)
    };
    let mut verdict = verdict;
    let mut advice = advice;
    if verdict == Verdict::Hold && pnl > 0.0 && x.earnings_days.map(|d| (0.0..=3.0).contains(&d)).unwrap_or(false) {
        verdict = Verdict::Tighten;
        advice = "Earnings are days away: tighten the stop or take some profit before the report.".into();
        conf = 55.0;
    }
    if h.stop.is_none() {
        risks.push("No stop recorded for this position: set one at the broker.".into());
    }
    if x.error.is_some() {
        conf -= 15.0;
    }

    Review {
        symbol: h.symbol.clone(),
        side: if long { "long" } else { "short" }.into(),
        qty,
        avg_cost: h.avg_cost,
        last,
        value: last * qty,
        pnl: r2(pnl),
        pnl_pct: r2(pnl_pct),
        pnl_atr: pnl_atr.map(|v| (v * 10.0).round() / 10.0),
        verdict,
        verdict_label: verdict.label().into(),
        advice,
        confidence: conf.clamp(30.0, 95.0).round() as u8,
        score: score.round() as i32,
        reasons,
        risks,
        stop,
        stop_why,
        target,
        target_why,
        algo_stop: h.stop,
        strategy: h.strategy.as_deref().map(strat_name),
        chart,
        trend,
        rsi: x.sig.map(|s| r2(s.ind.rsi)).filter(|v| v.is_finite()),
        atr: atr.map(r2),
        strategies: x.votes,
        agree,
        against,
        mood: x.mood,
        analyst: x.analyst.map(|a| a.label().to_string()).unwrap_or_else(|| "n/a".into()),
        analyst_upside: upside.map(|u| u.round()),
        headlines: x.headlines,
        earnings_days: x.earnings_days.map(|d| d.round()),
        error: x.error,
    }
}

/// Where each daily strategy would be now on these bars.
pub fn votes(sym: &str, bars: &[Bar], dir: i8, now: i64) -> Vec<StratVote> {
    let s = algo::Series::new(Tf::Daily, Market::of(sym), bars, now);
    algo::STRATEGIES
        .iter()
        .filter(|i| i.tf == Tf::Daily)
        .filter_map(|i| {
            let l = algo::live(i.key, &s)?;
            Some(StratVote { key: i.key.into(), name: i.name.into(), state: l.state, agrees: l.state != 0 && l.state == dir, against: l.state != 0 && l.state == -dir })
        })
        .collect()
}

/// Review every holding: fetch the data, then [`assess`]. Never fails as a whole: a holding whose
/// data could not be loaded gets a partial review with `error` set.
pub async fn run(http: &reqwest::Client, holdings: &[Holding]) -> Vec<Review> {
    let now = chrono::Utc::now().timestamp();
    let syms: Vec<String> = holdings.iter().map(|h| h.symbol.clone()).collect();
    let quotes = match crate::scanner::Scanner::new() {
        Ok(sc) => sc.quotes(&syms).await.unwrap_or_default(),
        Err(_) => vec![],
    };
    let q: HashMap<String, &crate::scanner::Row> = quotes.iter().map(|r| (crate::market::qsym(&r.ticker), r)).collect();
    let tickers: Vec<String> = syms.iter().map(|s| q.get(&crate::market::qsym(s)).map(|r| r.ticker.clone()).unwrap_or_else(|| s.clone())).collect();
    let analysts: HashMap<String, Analyst> = crate::sentiment::analysts(http, &tickers).await.unwrap_or_default().into_iter().map(|(t, a)| (crate::market::qsym(&t), a)).collect();

    let jobs = holdings.iter().zip(tickers.iter()).map(|(h, ticker)| {
        let row = q.get(&crate::market::qsym(&h.symbol)).copied();
        let analyst = analysts.get(&crate::market::qsym(&h.symbol));
        async move {
            let mut errs = vec![];
            let bars = match algo::history(http, &h.symbol, Tf::Daily).await {
                Ok(b) if !b.is_empty() => b,
                Ok(_) => {
                    errs.push("no price history".to_string());
                    vec![]
                }
                Err(e) => {
                    errs.push(format!("price history: {e}"));
                    vec![]
                }
            };
            let earnings_ts = row.and_then(|r| r.earnings_ts);
            let sig = (!bars.is_empty()).then(|| crate::signals::analyze(&h.symbol, Timeframe::Daily, &bars, earnings_ts, &Params::default()).0);
            let dir: i8 = if h.qty < 0.0 { -1 } else { 1 };
            let votes = if bars.is_empty() { vec![] } else { votes(&h.symbol, &bars, dir, now) };
            let news = match crate::news::symbol(http, ticker).await {
                Ok(n) => n,
                Err(e) => {
                    errs.push(format!("news: {e}"));
                    vec![]
                }
            };
            let recent: Vec<&crate::news::NewsItem> = news.iter().filter(|n| n.age_min() <= 7 * 24 * 60).take(12).collect();
            let change = row.and_then(|r| r.change_pct);
            let mood = crate::sentiment::mood(&recent, analyst, change);
            let headlines = recent
                .iter()
                .take(5)
                .map(|n| Headline { title: n.title.clone(), source: n.source.clone(), age_min: n.age_min(), url: n.url(), tone: crate::sentiment::tone(&n.title) })
                .collect();
            let last = h
                .price
                .filter(|p| *p > 0.0)
                .or_else(|| row.and_then(|r| r.close))
                .or_else(|| bars.last().map(|b| b.c))
                .unwrap_or(h.avg_cost);
            let earnings_days = earnings_ts.map(|t| (t - now) as f64 / 86400.0).filter(|d| *d >= -0.5);
            assess(Inputs {
                h,
                last,
                sig: sig.as_ref(),
                votes,
                mood,
                analyst,
                headlines,
                earnings_days,
                error: (!errs.is_empty()).then(|| errs.join("; ")),
            })
        }
    });
    futures::future::join_all(jobs).await
}

/// tvscan's own record of the positions its algo opened (used when the broker is not connected).
pub fn from_algo_state() -> Vec<Holding> {
    crate::autotrade::AlgoState::load()
        .positions
        .iter()
        .map(|p| Holding {
            symbol: p.symbol.clone(),
            qty: if p.long { p.qty } else { -p.qty },
            avg_cost: p.entry,
            // The algo's saved price can be hours old: let `run` use a fresh quote.
            price: None,
            stop: (p.stop > 0.0).then_some(p.stop),
            target: p.target,
            strategy: Some(p.strategy.clone()),
        })
        .collect()
}

/// Read the account's positions from IB Gateway now, for the review. A failed or incomplete read
/// is an error, never an empty list, so open positions are not shown as "nothing held".
/// Returns the account used and its positions.
pub async fn tws_positions(t: &crate::tws::Tws, pref_account: &str) -> anyhow::Result<(String, Vec<crate::ibkr::Position>)> {
    // Right after connecting, IB Gateway can answer the account list empty: ask a few times.
    let mut accts = vec![];
    for i in 0..3 {
        accts = t.accounts().await?;
        if !accts.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500 * (i + 1))).await;
    }
    let acct = if !pref_account.is_empty() && accts.iter().any(|a| a == pref_account) { pref_account.to_string() } else { accts.first().cloned().unwrap_or_default() };
    if acct.is_empty() {
        anyhow::bail!("IB Gateway returned no account");
    }
    // One retry: a busy gateway can miss the 5-second window once.
    let pos = match t.positions(&acct).await {
        Ok(p) => p,
        Err(_) => t.positions(&acct).await?,
    };
    Ok((acct, pos))
}

/// Broker positions, with the algo's stop, target and strategy added where tvscan opened them.
pub fn from_broker(pos: &[crate::ibkr::Position]) -> Vec<Holding> {
    let algo = from_algo_state();
    pos.iter()
        .filter(|p| p.quantity != 0.0)
        .map(|p| {
            let a = algo.iter().find(|a| crate::market::qsym(&a.symbol) == crate::market::qsym(&p.symbol) && a.qty.signum() == p.quantity.signum());
            Holding {
                symbol: p.symbol.clone(),
                qty: p.quantity,
                avg_cost: p.avg_cost,
                price: (p.market_price > 0.0).then_some(p.market_price),
                stop: a.and_then(|a| a.stop),
                target: a.and_then(|a| a.target),
                strategy: a.and_then(|a| a.strategy.clone()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signals::Indicators;

    fn sig(close: f64, ema20: f64, ema50: f64, rsi: f64, action: Action) -> Signal {
        Signal {
            symbol: "X".into(),
            timeframe: Timeframe::Daily,
            action,
            score: 50.0,
            entry: None,
            stop: None,
            target: None,
            breakout_level: close * 1.05,
            breakdown_level: close * 0.95,
            resistances: vec![close * 1.04],
            supports: vec![close * 0.97],
            avoid_zones: vec![],
            reasons: vec![],
            warnings: vec![],
            ind: Indicators {
                close,
                change_pct: 0.0,
                ema20,
                ema50,
                ema200: ema50,
                rsi,
                macd: if close > ema20 { 1.0 } else { -1.0 },
                macd_signal: 0.0,
                atr: close * 0.02,
                adx: 25.0,
                chop: 40.0,
                bb_upper: close * 1.05,
                bb_lower: close * 0.95,
                bb_width_pct: 10.0,
                rel_volume: 1.0,
                avg_volume: 1e6,
                psar: 0.0,
                psar_long: true,
                psar_flip_bars: 0,
                patterns: vec![],
            },
            bars: 500,
        }
    }

    fn vote(key: &str, state: i8, dir: i8) -> StratVote {
        StratVote { key: key.into(), name: key.into(), state, agrees: state != 0 && state == dir, against: state != 0 && state == -dir }
    }

    fn inputs<'a>(h: &'a Holding, last: f64, s: Option<&'a Signal>, votes: Vec<StratVote>, mood: f64) -> Inputs<'a> {
        Inputs { h, last, sig: s, votes, mood: Mood { score: mood, label: "x".into(), headline_tone: 0.0, headlines: 3, summary: String::new() }, analyst: None, headlines: vec![], earnings_days: None, error: None }
    }

    #[test]
    fn stop_through_means_exit() {
        let h = Holding { symbol: "X".into(), qty: 10.0, avg_cost: 100.0, stop: Some(95.0), ..Default::default() };
        let r = assess(inputs(&h, 94.0, None, vec![], 0.0));
        assert_eq!(r.verdict, Verdict::Exit);
        assert!(r.pnl < 0.0);
    }

    #[test]
    fn losing_long_against_everything_is_cut() {
        let h = Holding { symbol: "X".into(), qty: 10.0, avg_cost: 100.0, stop: Some(80.0), strategy: Some("rsi2".into()), ..Default::default() };
        let s = sig(96.0, 98.0, 100.0, 40.0, Action::SellBreakdown);
        let r = assess(inputs(&h, 96.0, Some(&s), vec![vote("rsi2", 0, 1), vote("ema_trend", -1, 1), vote("macd", -1, 1)], -50.0));
        assert_eq!(r.verdict, Verdict::Exit, "{r:?}");
        assert!(r.score <= -35);
    }

    #[test]
    fn winning_long_in_uptrend_is_held() {
        let h = Holding { symbol: "X".into(), qty: 10.0, avg_cost: 100.0, stop: Some(95.0), ..Default::default() };
        let s = sig(102.0, 101.0, 99.0, 60.0, Action::Neutral);
        let r = assess(inputs(&h, 102.0, Some(&s), vec![vote("ema_trend", 1, 1), vote("macd", 1, 1)], 30.0));
        assert_eq!(r.verdict, Verdict::Hold, "{r:?}");
        assert!(r.stop.unwrap() < 102.0 && r.target.unwrap() > 102.0);
    }

    #[test]
    fn big_stretched_winner_takes_profit() {
        let h = Holding { symbol: "X".into(), qty: 10.0, avg_cost: 100.0, stop: Some(95.0), ..Default::default() };
        // ATR 2.4 at 120: +8 ATR, RSI 80
        let s = sig(120.0, 115.0, 110.0, 80.0, Action::Neutral);
        let r = assess(inputs(&h, 120.0, Some(&s), vec![vote("ema_trend", 1, 1)], 20.0));
        assert_eq!(r.verdict, Verdict::TakeProfit, "{r:?}");
        // in profit by > 1 ATR: the stop is at least break-even
        assert!(r.stop.unwrap() >= 100.0);
    }

    #[test]
    fn short_is_mirrored() {
        // short from 100, price 96, downtrend: good for the short
        let h = Holding { symbol: "X".into(), qty: -10.0, avg_cost: 100.0, stop: Some(105.0), ..Default::default() };
        let s = sig(96.0, 98.0, 100.0, 40.0, Action::SellBreakdown);
        let r = assess(inputs(&h, 96.0, Some(&s), vec![vote("ema_trend", -1, -1)], -30.0));
        assert_eq!(r.side, "short");
        assert!(r.pnl > 0.0 && r.score > 0, "{r:?}");
        assert!(r.stop.unwrap() > 96.0 && r.target.unwrap() < 96.0);
        assert_ne!(r.verdict, Verdict::Exit);
    }
}
