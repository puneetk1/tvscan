//! Trade alerts: one clear call per stock (LONG or SHORT, entry, stop, target, how to get out),
//! with the evidence behind it and how often the setup has worked. Alerts come from the Quant
//! Lab, daily chart breakouts, the agent pool, the auto-trader and the trade ideas you ask for,
//! and show up in the notification area.

use crate::algo::{self, BtResult, Series, Sig, Tf};
use crate::feeds::Source;
use crate::market::{qsym, Market};
use crate::quant::{self, fmt_px, Advice, Verdict};
use crate::research::{self, Research};
use crate::scanner::Scanner;
use crate::sentiment;
use crate::signals::Action;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    /// "Chart", "Strategy test", "Intraday", "News", "Earnings", "Analysts", "Volume".
    pub kind: String,
    pub text: String,
    /// +1 supports a long, -1 supports a short, 0 neutral / caution.
    pub tone: i8,
}

fn ev(kind: &str, text: impl Into<String>, tone: i8) -> Evidence {
    Evidence { kind: kind.into(), text: text.into(), tone }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Alert {
    /// Dedup key: source, symbol, side and day.
    pub id: String,
    pub created: i64,
    pub time: String,
    /// "Quant Lab", "Chart breakout", "Agent pool", "Algo", "Trade idea".
    pub source: String,
    pub symbol: String,
    pub long: bool,
    /// "BUY now", "BUY above 182.40", "SHORT below 44.10" …
    pub action: String,
    pub entry: f64,
    pub stop: f64,
    pub target: f64,
    /// How to get out besides the stop and target ("flat by 15:55 ET").
    pub exit: String,
    pub confidence: u8,
    /// How often this setup has worked, e.g. "won 61% of 38 past trades (avg +0.31R)".
    pub track_record: String,
    pub evidence: Vec<Evidence>,
    #[serde(default)]
    pub seen: bool,
}

impl Alert {
    pub fn side(&self) -> &'static str {
        if self.long { "LONG" } else { "SHORT" }
    }
    pub fn rr(&self) -> f64 {
        let risk = (self.entry - self.stop).abs();
        if risk > 0.0 { (self.target - self.entry).abs() / risk } else { 0.0 }
    }
    pub fn market(&self) -> Market {
        Market::of(&self.symbol)
    }
    /// Notification title: "LONG NVDA · Quant Lab".
    pub fn title(&self) -> String {
        format!("{} {} · {}", self.side(), self.symbol, self.source)
    }
    /// Notification text: the levels first, then the record.
    pub fn body(&self) -> String {
        let mut s = format!(
            "{}: entry {} · stop {} · target {} ({:.1}R) · {}% confidence",
            self.action,
            fmt_px(self.entry),
            fmt_px(self.stop),
            fmt_px(self.target),
            self.rr(),
            self.confidence
        );
        if !self.track_record.is_empty() {
            s.push_str(&format!(" · {}", self.track_record));
        }
        s
    }
    fn new(source: &str, symbol: &str, long: bool, action: String, entry: f64, stop: f64, target: f64) -> Alert {
        let sym = qsym(symbol);
        let day = Market::of(&sym).now().format("%Y-%m-%d").to_string();
        Alert {
            id: format!("{source}|{sym}|{}|{day}", if long { "L" } else { "S" }),
            created: chrono::Utc::now().timestamp(),
            time: chrono::Local::now().format("%a %H:%M").to_string(),
            source: source.into(),
            symbol: sym,
            long,
            action,
            entry,
            stop,
            target,
            exit: String::new(),
            confidence: 50,
            track_record: String::new(),
            evidence: vec![],
            seen: false,
        }
    }
    /// Levels on the right side of the entry?
    fn sane(&self) -> bool {
        self.entry > 0.0
            && if self.long { self.stop < self.entry && self.target > self.entry } else { self.stop > self.entry && self.target < self.entry }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlertBook {
    pub alerts: Vec<Alert>,
}

impl AlertBook {
    fn path() -> Option<PathBuf> {
        crate::config::Config::data_dir().map(|d| d.join("alerts.json"))
    }
    pub fn load() -> Self {
        Self::path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    pub fn save(&self) -> Result<()> {
        if let Some(p) = Self::path() {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        }
        Ok(())
    }
    /// Add an alert; returns true when it is new (not already raised today by the same source).
    /// A trade idea you asked for always replaces the earlier one.
    pub fn add(&mut self, a: Alert) -> bool {
        if let Some(k) = self.alerts.iter().position(|x| x.id == a.id) {
            if a.source == "Trade idea" || a.source == "Algo" {
                self.alerts.remove(k);
            } else {
                return false;
            }
        }
        self.alerts.insert(0, a);
        self.alerts.truncate(300);
        true
    }
    pub fn unseen(&self) -> usize {
        self.alerts.iter().filter(|a| !a.seen).count()
    }
}

// ───────────────────────────── sources ─────────────────────────────

/// Quant Lab plan → alert (BUY / SHORT plans with levels that have not closed yet).
pub fn from_quant(a: &Advice) -> Option<Alert> {
    let long = match a.verdict {
        Verdict::Long => true,
        Verdict::Short => false,
        _ => return None,
    };
    let p = &a.plan;
    if !matches!(p.status.as_str(), "triggered" | "armed") {
        return None;
    }
    let (entry, stop, target) = (p.entry?, p.stop?, p.target?);
    let strat = a.best.map(|s| s.name()).unwrap_or("Quant Lab");
    let action = if p.status == "triggered" {
        format!("{} now (triggered)", if long { "BUY" } else { "SHORT" })
    } else {
        format!("{} at {}", if long { "BUY" } else { "SHORT" }, fmt_px(entry))
    };
    let mut al = Alert::new("Quant Lab", &a.symbol, long, action, entry, stop, target);
    al.exit = if p.exit.is_empty() { format!("Flat by 15:55 {}", a.market.tz_label()) } else { p.exit.clone() };
    al.confidence = a.confidence;
    if let Some(f) = a.findings.iter().find(|f| Some(f.strat) == a.best) {
        al.track_record = format!("won {:.0}% of {} tested trades (avg {:+.2}R)", f.all.win_rate() * 100.0, f.all.n, f.all.avg());
    }
    al.evidence.push(ev("Strategy test", format!("{strat}: {}", a.headline), if long { 1 } else { -1 }));
    for w in a.why.iter().take(4) {
        al.evidence.push(ev("Strategy test", w.clone(), 0));
    }
    if !p.steps.is_empty() {
        al.evidence.push(ev("Plan", p.steps.clone(), 0));
    }
    al.sane().then_some(al)
}

/// Daily chart plan in ENTER → alert (confirmed breakout).
pub fn from_plan(p: &crate::plan::Plan) -> Option<Alert> {
    if p.stance != crate::plan::Stance::Enter {
        return None;
    }
    let (entry, stop, target) = (p.entry?, p.stop?, p.target?);
    let mut al = Alert::new("Chart breakout", &p.symbol, true, "BUY (confirmed daily breakout)".into(), entry, stop, target);
    al.exit = format!(
        "Swing, up to {} trading days: out at the stop or target, on a daily close below {}, or after {} days. Use a GTC order.",
        crate::plan::SWING_MAX_DAYS,
        fmt_px(p.exit_below),
        crate::plan::SWING_MAX_DAYS
    );
    al.confidence = p.score.clamp(0.0, 100.0) as u8;
    al.track_record = format!("signal score {:.0}/100", p.score);
    al.evidence.push(ev("Chart", p.headline.clone(), 1));
    for w in p.why.iter().take(5) {
        al.evidence.push(ev("Chart", w.clone(), 0));
    }
    if let Some(d) = p.earnings_days.filter(|d| *d < 7.0) {
        al.evidence.push(ev("Earnings", format!("Earnings in {d:.0} days: expect a big move either way."), 0));
    }
    al.sane().then_some(al)
}

/// Agent pool proposal → alert.
pub fn from_pool(e: &crate::pool::Entry) -> Option<Alert> {
    if !e.proposed {
        return None;
    }
    let long = e.side.eq_ignore_ascii_case("long") || e.side.eq_ignore_ascii_case("buy");
    let mut al = Alert::new("Agent pool", &e.ticker, long, format!("{} {} shares", if long { "BUY" } else { "SHORT" }, e.shares), e.entry, e.stop, e.target);
    al.exit = format!(
        "Swing, up to {} trading days (the agents grade ideas 10 daily bars later): stop and target as GTC bracket orders; out after {} days if neither hits.",
        crate::plan::SWING_MAX_DAYS,
        crate::plan::SWING_MAX_DAYS
    );
    al.confidence = (e.confidence * if e.confidence <= 1.0 { 100.0 } else { 1.0 }).clamp(0.0, 100.0) as u8;
    let agree = e.votes.len();
    al.track_record = format!("{agree} agents voted");
    if let Some(p) = if long { e.p_long } else { e.p_short } {
        al.track_record.push_str(&format!(", ML model {:.0}% chance of reaching the target", p * 100.0));
    }
    for w in e.why.iter().take(5) {
        al.evidence.push(ev("Agents", w.clone(), 0));
    }
    if let Some(t) = &e.thesis {
        al.evidence.push(ev("Agents", t.clone(), 0));
    }
    al.sane().then_some(al)
}

/// The auto-trader opened a position → alert.
pub fn from_algo(p: &crate::autotrade::AlgoPos, why: &str) -> Option<Alert> {
    let target = p.target.unwrap_or(if p.long { p.entry + 2.0 * (p.entry - p.stop) } else { p.entry - 2.0 * (p.stop - p.entry) });
    let mut al = Alert::new("Algo", &p.symbol, p.long, format!("Algo {} {} shares", if p.long { "bought" } else { "shorted" }, p.qty), p.entry, p.stop, target);
    al.id = format!("Algo|{}|{}", p.symbol, p.opened);
    al.exit = if p.intraday { "Closed automatically 10 minutes before the close".into() } else { "Closed automatically on the strategy's exit signal".into() };
    al.confidence = 100;
    al.track_record = format!("{} · {}", algo::info(&p.strategy).map(|s| s.name).unwrap_or(&p.strategy), p.venue);
    al.evidence.push(ev("Strategy test", why.to_string(), if p.long { 1 } else { -1 }));
    Some(al)
}

// ───────────────────────────── trade ideas ─────────────────────────────

/// A full answer to "should I trade X, long or short?".
#[derive(serde::Serialize)]
pub struct Idea {
    pub symbol: String,
    pub company: String,
    pub price: f64,
    /// "LONG", "SHORT" or "NO TRADE".
    pub verdict: String,
    pub confidence: u8,
    pub summary: String,
    /// The alert (levels) when there is a trade.
    pub alert: Option<Alert>,
    pub evidence: Vec<Evidence>,
    /// Each strategy over the last two years on this stock, best first.
    pub backtests: Vec<BtResult>,
    /// What each strategy says on the latest bar: (strategy name, "LONG"/"SHORT"/"in a long"/"—").
    pub strategy_now: Vec<(String, String)>,
    pub quant: Option<Advice>,
    pub research: Research,
}

/// Research a stock from every angle (chart, two years of strategy tests, the Quant Lab's
/// intraday study, news, earnings, analysts and volume) and make one call.
pub async fn idea(sc: &Scanner, sources: &[Source], symbol: &str) -> Result<Idea> {
    let r = research::run(sc, sources, symbol, crate::bars::Timeframe::Daily).await?;
    let sym = qsym(&r.ticker);
    let keys: Vec<String> = algo::STRATEGIES.iter().map(|s| s.key.to_string()).collect();
    let one = [sym.clone()];
    let (data, quant_r) = tokio::join!(algo::load_bars(sc.http(), &one, &[Tf::Daily, Tf::Hourly]), quant::study_one(sc.http(), &sym));
    let now = chrono::Utc::now().timestamp();
    let mut bts: Vec<BtResult> = keys.iter().map(|k| algo::backtest(k, &data, &[sym.clone()], 2, 10_000.0, now)).collect();
    algo::rank(&mut bts);
    let sig = &r.signal;
    let price = r.row.as_ref().and_then(|x| x.close).unwrap_or(sig.ind.close);
    let atr = sig.ind.atr;
    let mut evidence = vec![];
    let mut score = 0.0f64;

    // Chart.
    match sig.action {
        Action::BuyBreakout => {
            score += 2.0;
            evidence.push(ev("Chart", format!("Confirmed daily breakout above {} on volume.", fmt_px(sig.breakout_level)), 1));
        }
        Action::SellBreakdown => {
            score -= 2.0;
            evidence.push(ev("Chart", format!("Confirmed daily breakdown below {} on volume.", fmt_px(sig.breakdown_level)), -1));
        }
        Action::Avoid => evidence.push(ev("Chart", "Chart conditions where breakout trades usually fail (choppy, extended or thin).", 0)),
        _ => {}
    }
    let i = &sig.ind;
    if i.close > i.ema50 && i.ema50 > i.ema200 {
        score += 1.0;
        evidence.push(ev("Chart", format!("Uptrend: price above the 50-day ({}) and 200-day ({}) averages.", fmt_px(i.ema50), fmt_px(i.ema200)), 1));
    } else if i.close < i.ema50 && i.ema50 < i.ema200 {
        score -= 1.0;
        evidence.push(ev("Chart", format!("Downtrend: price below the 50-day ({}) and 200-day ({}) averages.", fmt_px(i.ema50), fmt_px(i.ema200)), -1));
    } else {
        evidence.push(ev("Chart", "No clear daily trend (averages mixed).", 0));
    }
    evidence.push(ev("Chart", format!("RSI {:.0}, ADX {:.0} ({}), ATR {} a day.", i.rsi, i.adx, if i.adx >= 25.0 { "trending" } else { "weak trend" }, fmt_px(i.atr)), 0));

    // Strategies now, weighted by how they did on this stock.
    let mut strategy_now = vec![];
    let mut best_sig: Option<(&BtResult, Sig)> = None;
    for bt in &bts {
        let Some(si) = algo::info(&bt.key) else { continue };
        let Some(Ok(raw)) = data.get(&(sym.clone(), si.tf)) else { continue };
        let s = Series::new(si.tf, Market::of(&sym), raw, now);
        let Some(l) = algo::live(&bt.key, &s) else { continue };
        let w = if bt.validated { 1.5 } else if bt.total_ret_pct > 0.0 && bt.profit_factor > 1.0 { 0.6 } else { 0.0 };
        let now_txt = match l.sig {
            Sig::Long { .. } => {
                score += w;
                "LONG signal now"
            }
            Sig::Short { .. } => {
                score -= w;
                "SHORT signal now"
            }
            _ if l.state > 0 => {
                score += w * 0.4;
                "in a long"
            }
            _ if l.state < 0 => {
                score -= w * 0.4;
                "in a short"
            }
            _ => "no signal",
        };
        strategy_now.push((si.name.to_string(), now_txt.to_string()));
        if matches!(l.sig, Sig::Long { .. } | Sig::Short { .. }) && w > 0.0 && best_sig.is_none() {
            best_sig = Some((bt, l.sig));
        }
        if w > 0.0 && !matches!(l.sig, Sig::Hold | Sig::Exit) {
            evidence.push(ev(
                "Strategy test",
                format!("{}: {} — 2-year test on this stock: {}", si.name, now_txt, bt.verdict()),
                if matches!(l.sig, Sig::Long { .. }) { 1 } else { -1 },
            ));
        }
    }
    if let Some(top) = bts.first().filter(|b| b.trades > 0) {
        evidence.push(ev("Strategy test", format!("Best strategy on this stock over 2 years: {} ({}).", top.name, top.verdict()), 0));
    }

    // Quant Lab intraday study.
    let quant = quant_r.ok();
    if let Some(q) = &quant {
        let w = q.confidence as f64 / 40.0;
        match q.verdict {
            Verdict::Long => {
                score += w;
                evidence.push(ev("Intraday", format!("Quant Lab ({}% confidence): {}", q.confidence, q.headline), 1));
            }
            Verdict::Short => {
                score -= w;
                evidence.push(ev("Intraday", format!("Quant Lab ({}% confidence): {}", q.confidence, q.headline), -1));
            }
            _ => evidence.push(ev("Intraday", format!("Quant Lab: {}", q.headline), 0)),
        }
    }

    // News and investor mood.
    let mood = &r.mood;
    let m = (mood.score / 50.0).clamp(-2.0, 2.0);
    score += m;
    evidence.push(ev("News", format!("Investor mood {:+.0} ({}): {}", mood.score, mood.label, mood.summary), if m > 0.3 { 1 } else if m < -0.3 { -1 } else { 0 }));
    for n in r.news.iter().filter(|n| n.age_min() <= 72 * 60).take(4) {
        let t = sentiment::tone(&n.title);
        evidence.push(ev("News", format!("{} ({}, {})", n.title, n.source, sentiment::classify(&n.title).label()), if t > 0.2 { 1 } else if t < -0.2 { -1 } else { 0 }));
    }

    // Earnings.
    let mut earnings_soon = false;
    if let Some(ts) = r.row.as_ref().and_then(|x| x.earnings_ts) {
        let days = (ts - now) as f64 / 86_400.0;
        if (-1.0..=3.0).contains(&days) {
            earnings_soon = true;
            evidence.push(ev("Earnings", format!("Earnings in {days:.0} day(s): a gap can jump the stop either way. Smaller size or wait."), 0));
        } else if days > 3.0 && days < 30.0 {
            evidence.push(ev("Earnings", format!("Next earnings in {days:.0} days."), 0));
        }
    }

    // Analysts.
    if let Some(a) = &r.analyst {
        let up = a.upside_pct();
        let tone = match (a.mark, up) {
            (Some(mk), Some(u)) if mk <= 2.0 && u > 10.0 => 1,
            (Some(mk), _) if mk >= 3.5 => -1,
            _ => 0,
        };
        score += 0.5 * tone as f64;
        evidence.push(ev(
            "Analysts",
            format!("{} ({} buy / {} hold / {} sell){}", a.label(), a.buy, a.hold, a.sell, up.map(|u| format!(", average target {u:+.0}% away")).unwrap_or_default()),
            tone,
        ));
    }

    // Volume (where the orders are going).
    let rv = r.row.as_ref().and_then(|x| x.rel_volume).unwrap_or(i.rel_volume);
    let chg = r.row.as_ref().and_then(|x| x.change_pct).unwrap_or(i.change_pct);
    if rv >= 1.5 {
        let t = if chg > 0.0 { 1 } else { -1 };
        score += 0.5 * t as f64;
        evidence.push(ev("Volume", format!("Volume {rv:.1}x normal with the price {chg:+.1}%: heavy {} today.", if t > 0 { "buying" } else { "selling" }), t));
    } else {
        evidence.push(ev("Volume", format!("Volume {rv:.1}x normal (no unusual order flow)."), 0));
    }

    // Decision.
    let side = if score >= 1.5 { Some(true) } else if score <= -1.5 { Some(false) } else { None };
    let mut confidence = (40.0 + score.abs() * 8.0).min(90.0);
    if earnings_soon {
        confidence *= 0.7;
    }
    let mut alert = None;
    if let Some(long) = side {
        // Levels: the Quant Lab's intraday plan if it agrees, else the best agreeing strategy, else ATR.
        let q_agrees = quant.as_ref().and_then(|q| from_quant(q).filter(|a| a.long == long));
        let mut al = if let Some(mut qa) = q_agrees {
            qa.source = "Trade idea".into();
            qa
        } else if let Some((bt, sg)) = best_sig.filter(|(_, s)| matches!(s, Sig::Long { .. }) == long) {
            let (stop, tgt) = match sg {
                Sig::Long { stop, target } | Sig::Short { stop, target } => (stop, target),
                _ => unreachable!(),
            };
            let target = tgt.unwrap_or(if long { price + 2.0 * (price - stop) } else { price - 2.0 * (stop - price) });
            let mut a = Alert::new("Trade idea", &sym, long, format!("{} now ({})", if long { "BUY" } else { "SHORT" }, bt.name), price, stop, target);
            a.exit = format!("Exit on {}'s exit signal, or at the stop / target.", bt.name);
            a.track_record = format!("{}: won {:.0}% of {} trades in 2 years, profit factor {:.2}", bt.name, bt.win_rate * 100.0, bt.trades, bt.profit_factor);
            a
        } else {
            let stop = if long { price - 1.5 * atr } else { price + 1.5 * atr };
            let target = if long { price + 3.0 * atr } else { price - 3.0 * atr };
            let mut a = Alert::new("Trade idea", &sym, long, format!("{} near {}", if long { "BUY" } else { "SHORT" }, fmt_px(price)), price, stop, target);
            a.exit = "Stop 1.5 daily ATR away, target 3 ATR (2R); exit early if the trend breaks.".into();
            a
        };
        al.id = format!("Trade idea|{sym}");
        al.confidence = confidence as u8;
        al.evidence = evidence.clone();
        if al.track_record.is_empty() {
            if let Some(b) = bts.iter().find(|b| b.validated) {
                al.track_record = format!("{} on this stock: {:.0}% winners over {} trades in 2 years", b.name, b.win_rate * 100.0, b.trades);
            }
        }
        if al.sane() {
            alert = Some(al);
        }
    }
    let verdict = match (side, &alert) {
        (Some(true), Some(_)) => "LONG",
        (Some(false), Some(_)) => "SHORT",
        _ => "NO TRADE",
    };
    let pro: Vec<&Evidence> = evidence.iter().filter(|e| e.tone != 0 && (side.is_none() || (e.tone > 0) == side.unwrap_or(true))).collect();
    let con = evidence.iter().filter(|e| e.tone != 0).count() - pro.len().min(evidence.iter().filter(|e| e.tone != 0).count());
    let summary = match verdict {
        "NO TRADE" => format!(
            "No clear edge right now (score {score:+.1}): the signals disagree or are too weak. Wait for a confirmed breakout / breakdown or a strategy signal."
        ),
        v => format!(
            "{v}: {} of the signals point the same way (score {score:+.1}), {con} point against.{}",
            pro.len(),
            if earnings_soon { " Earnings are close: size down." } else { "" }
        ),
    };
    Ok(Idea {
        symbol: sym,
        company: r.company.clone(),
        price,
        verdict: verdict.into(),
        confidence: if verdict == "NO TRADE" { 0 } else { confidence as u8 },
        summary,
        alert,
        evidence,
        backtests: bts,
        strategy_now,
        quant,
        research: r,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_dedups_and_formats() {
        let mut b = AlertBook::default();
        let mut a = Alert::new("Quant Lab", "ASX:BHP", true, "BUY now".into(), 45.2, 44.6, 46.4);
        a.track_record = "won 61% of 38 tested trades".into();
        assert!(a.sane());
        assert_eq!(a.symbol, "BHP.AX");
        assert!(b.add(a.clone()));
        assert!(!b.add(a.clone()));
        assert_eq!(b.unseen(), 1);
        assert_eq!(a.title(), "LONG BHP.AX · Quant Lab");
        assert!(a.body().contains("stop 44.60") && a.body().contains("2.0R"));
        let bad = Alert::new("Trade idea", "AAPL", false, "SHORT".into(), 100.0, 99.0, 98.0);
        assert!(!bad.sane());
    }
}
