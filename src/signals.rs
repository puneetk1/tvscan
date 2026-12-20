//! Rule-based breakout signal engine: applies indicators to price bars and
//! returns BUY / SELL / WATCH / AVOID with entry, stop, target, levels and reasons.

use crate::bars::{Bar, Timeframe};
use crate::indicators as ind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Confirmed breakout: close above resistance on volume, in an uptrend.
    BuyBreakout,
    /// Pressing resistance, not confirmed yet.
    Watch,
    /// Confirmed breakdown below support on volume, in a downtrend: exit / avoid longs.
    SellBreakdown,
    /// Conditions where breakout trades usually fail.
    Avoid,
    Neutral,
}

impl Action {
    pub fn label(&self) -> &'static str {
        match self {
            Action::BuyBreakout => "BUY (breakout)",
            Action::Watch => "WATCH",
            Action::SellBreakdown => "SELL (breakdown)",
            Action::Avoid => "AVOID",
            Action::Neutral => "NEUTRAL",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Zone {
    pub low: f64,
    pub high: f64,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Indicators {
    pub close: f64,
    pub change_pct: f64,
    pub ema20: f64,
    pub ema50: f64,
    pub ema200: f64,
    pub rsi: f64,
    pub macd: f64,
    pub macd_signal: f64,
    pub atr: f64,
    pub adx: f64,
    pub chop: f64,
    pub bb_upper: f64,
    pub bb_lower: f64,
    pub bb_width_pct: f64,
    pub rel_volume: f64,
    pub avg_volume: f64,
    /// Parabolic SAR (0.02 / 0.2) and whether it is below price.
    #[serde(default)]
    pub psar: f64,
    #[serde(default)]
    pub psar_long: bool,
    /// Bars since the SAR last flipped.
    #[serde(default)]
    pub psar_flip_bars: usize,
    /// Candlestick patterns completed on the last bar.
    #[serde(default)]
    pub patterns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signal {
    pub symbol: String,
    pub timeframe: Timeframe,
    pub action: Action,
    /// 0..100, higher = stronger long setup.
    pub score: f64,
    pub entry: Option<f64>,
    pub stop: Option<f64>,
    pub target: Option<f64>,
    /// Price that confirms a breakout (prior N-bar high).
    pub breakout_level: f64,
    /// Price that confirms a breakdown (prior N-bar low).
    pub breakdown_level: f64,
    pub resistances: Vec<f64>,
    pub supports: Vec<f64>,
    pub avoid_zones: Vec<Zone>,
    pub reasons: Vec<String>,
    pub warnings: Vec<String>,
    pub ind: Indicators,
    /// Number of bars analysed (a new listing has only a few).
    #[serde(default)]
    pub bars: usize,
}

/// Series kept for charting.
#[derive(serde::Serialize)]
pub struct Series {
    pub ema20: Vec<f64>,
    pub ema50: Vec<f64>,
    pub ema200: Vec<f64>,
    pub bb_upper: Vec<f64>,
    pub bb_lower: Vec<f64>,
    pub rsi: Vec<f64>,
}

pub struct Params {
    pub lookback: usize,
    pub vol_mult: f64,
    pub reward_r: f64,
    /// Days until earnings that count as "too close" (daily charts only).
    pub earnings_days: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self { lookback: 20, vol_mult: 1.5, reward_r: 2.0, earnings_days: 3.0 }
    }
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Fewer bars than this and the indicators are not meaningful yet (a recent IPO).
pub const NEW_LISTING_BARS: usize = 30;

pub fn analyze(symbol: &str, tf: Timeframe, bars: &[Bar], earnings_ts: Option<i64>, p: &Params) -> (Signal, Series) {
    let n = bars.len();
    let i = n - 1;
    let c = ind::closes(bars);
    let vols: Vec<f64> = bars.iter().map(|b| b.v).collect();
    let (e20, e50, e200) = (ind::ema(&c, 20), ind::ema(&c, 50), ind::ema(&c, 200));
    let rsi = ind::rsi(&c, 14);
    let m = ind::macd(&c, 12, 26, 9);
    let atr = ind::atr(bars, 14);
    let adx = ind::adx(bars, 14);
    let chop = ind::chop(bars, 14);
    let bb = ind::bollinger(&c, 20, 2.0);
    // Average volume of the bars before today (today's partial bar shouldn't dilute it).
    let avg_vol = ind::sma(&vols, 20).get(i.saturating_sub(1)).copied().unwrap_or(f64::NAN);
    let rel_vol = if avg_vol > 0.0 { bars[i].v / avg_vol } else { f64::NAN };

    let close = c[i];
    let a = atr[i];
    // A new listing has fewer bars than the lookback: use all its history before today.
    let hi = ind::prior_high(bars, i, p.lookback).or_else(|| (i > 0).then(|| ind::prior_high(bars, i, i)).flatten()).unwrap_or(close);
    let lo = ind::prior_low(bars, i, p.lookback).or_else(|| (i > 0).then(|| ind::prior_low(bars, i, i)).flatten()).unwrap_or(close);
    let bb_width = (bb.upper[i] - bb.lower[i]) / bb.mid[i] * 100.0;
    let bb_width_prev = {
        let w: Vec<f64> = (i.saturating_sub(60)..i)
            .filter_map(|j| {
                let v = (bb.upper[j] - bb.lower[j]) / bb.mid[j] * 100.0;
                v.is_finite().then_some(v)
            })
            .collect();
        if w.is_empty() { f64::NAN } else { w.iter().sum::<f64>() / w.len() as f64 }
    };

    // Support / resistance from swing pivots.
    let (ph, pl) = ind::pivots(bars, 3);
    let recent = n.saturating_sub(150);
    let levels = ind::cluster_levels(
        ph.iter().chain(pl.iter()).filter(|(j, _)| *j >= recent).map(|(_, v)| *v).collect(),
        0.012,
    );
    let mut resistances: Vec<f64> = levels.iter().copied().filter(|v| *v > close).take(3).collect();
    let mut supports: Vec<f64> = levels.iter().rev().copied().filter(|v| *v < close).take(3).collect();
    if !resistances.contains(&hi) && hi > close {
        resistances.insert(0, hi);
    }
    resistances.sort_by(|a, b| a.partial_cmp(b).unwrap());
    resistances.truncate(3);
    supports.sort_by(|a, b| b.partial_cmp(a).unwrap());
    supports.truncate(3);

    let mut reasons = vec![];
    let mut warnings = vec![];
    let mut avoid_zones = vec![];

    // Without 200 bars of history the 200 EMA is unknown: judge on the 50 EMA alone (as
    // `downtrend` does).
    let uptrend = close > e50[i] && (e200[i].is_nan() || e50[i] > e200[i]);
    let above200 = e200[i].is_nan() || close > e200[i];
    let downtrend = close < e50[i] && (e200[i].is_nan() || e50[i] < e200[i]);
    let vol_ok = rel_vol >= p.vol_mult;
    let broke_out = close > hi;
    let broke_down = close < lo;
    let near_high = close >= hi * 0.98 && !broke_out;
    let choppy = chop[i] > 61.8 || adx[i] < 18.0;
    let extended = !a.is_nan() && close > e20[i] + 3.0 * a;
    let overbought = rsi[i] > 80.0;
    let squeeze = bb_width < bb_width_prev * 0.75;
    let earnings_days = earnings_ts.map(|t| (t - chrono::Utc::now().timestamp()) as f64 / 86_400.0);
    let earnings_close = matches!(tf, Timeframe::Daily | Timeframe::Hour1)
        && earnings_days.map(|d| (-0.5..=p.earnings_days).contains(&d)).unwrap_or(false);
    let sar = crate::patterns::psar(bars, 0.02, 0.2);
    let flip = crate::patterns::bars_since_flip(&sar, i);
    let pats = crate::patterns::detect(bars, i);
    let illiquid = avg_vol < 300_000.0 && matches!(tf, Timeframe::Daily);

    // --- score (0..100) ---
    let mut score: f64 = 50.0;
    let mut add = |cond: bool, pts: f64, msg: String, list: &mut Vec<String>| {
        if cond {
            score += pts;
            list.push(msg);
        }
    };
    add(uptrend, 10.0, format!("Uptrend: close above EMA50 ({:.2}) and EMA50 above EMA200", e50[i]), &mut reasons);
    add(downtrend, -12.0, "Downtrend: below EMA50 and EMA50 below EMA200".into(), &mut warnings);
    add(broke_out, 12.0, format!("Closed above the {}-bar high {:.2}", p.lookback, hi), &mut reasons);
    add(near_high, 5.0, format!("Within 2% of the {}-bar high {:.2}", p.lookback, hi), &mut reasons);
    add(vol_ok, 8.0, format!("Volume {:.1}x the 20-bar average", rel_vol), &mut reasons);
    add(m.hist[i] > 0.0 && m.macd[i] > m.signal[i], 5.0, "MACD above signal line (momentum up)".into(), &mut reasons);
    add(m.hist[i] < 0.0, -5.0, "MACD below signal line".into(), &mut warnings);
    add((50.0..=75.0).contains(&rsi[i]), 5.0, format!("RSI {:.0}: strong but not overbought", rsi[i]), &mut reasons);
    add(adx[i] >= 25.0, 5.0, format!("ADX {:.0}: trending", adx[i]), &mut reasons);
    add(squeeze, 4.0, format!("Bollinger squeeze: bands {:.1}% wide vs {:.1}% average", bb_width, bb_width_prev), &mut reasons);
    add(choppy, -12.0, format!("Choppy market (CHOP {:.0}, ADX {:.0}): breakouts often fail", chop[i], adx[i]), &mut warnings);
    add(extended, -10.0, format!("Extended: more than 3 ATR above EMA20 ({:.2})", e20[i]), &mut warnings);
    add(overbought, -8.0, format!("RSI {:.0}: overbought", rsi[i]), &mut warnings);
    add(!above200 && !downtrend, -6.0, "Below the 200 EMA".into(), &mut warnings);
    add(earnings_close, -10.0, format!("Earnings in {:.1} days: gap risk", earnings_days.unwrap_or(0.0)), &mut warnings);
    add(illiquid, -8.0, format!("Thin volume: {:.0}K average", avg_vol / 1000.0), &mut warnings);
    add(sar.long[i] && flip <= 2, 6.0, format!("Parabolic SAR flipped bullish {} bar(s) ago", flip), &mut reasons);
    add(!sar.long[i] && flip <= 2, -6.0, format!("Parabolic SAR flipped bearish {} bar(s) ago", flip), &mut warnings);
    for pt in &pats {
        let msg = format!("Candlestick: {}", pt.label());
        if pt.bias() > 0.0 { add(true, 5.0, msg, &mut reasons) } else { add(true, -5.0, msg, &mut warnings) }
    }
    let score = score.clamp(0.0, 100.0);

    // --- avoid zones ---
    if choppy && hi > lo {
        avoid_zones.push(Zone { low: lo, high: hi, why: "No-trade range: price is chopping between support and resistance".into() });
    }
    if !a.is_nan() {
        let ext = e20[i] + 3.0 * a;
        avoid_zones.push(Zone { low: ext, high: ext + 2.0 * a, why: "Over-extended: chasing above EMA20 + 3 ATR".into() });
        if broke_out {
            // Failed-breakout zone: back below the level means the breakout failed.
            avoid_zones.push(Zone { low: hi - a, high: hi, why: "Failed-breakout zone: below the breakout level".into() });
        }
    }

    // --- action ---
    let action = if earnings_close || illiquid || (choppy && !broke_out) || extended || overbought {
        if broke_down && downtrend { Action::SellBreakdown } else { Action::Avoid }
    } else if broke_out && vol_ok && close > e50[i] && rsi[i] >= 50.0 {
        Action::BuyBreakout
    } else if broke_down && vol_ok && close < e50[i] {
        Action::SellBreakdown
    } else if (near_high || (broke_out && !vol_ok)) && close > e50[i] {
        if broke_out && !vol_ok {
            warnings.push("Broke out on light volume: wait for confirmation".into());
        }
        Action::Watch
    } else {
        Action::Neutral
    };

    // --- trade plan (long side for BUY/WATCH, exit level for SELL) ---
    let (entry, stop, target) = match action {
        Action::BuyBreakout | Action::Watch if !a.is_nan() => {
            let entry = if action == Action::Watch { hi + 0.01 } else { close };
            // stop: below the breakout level by 1 ATR, but never below EMA20 - 0.5 ATR when that is tighter
            let mut stop = (hi - a).max(e20[i] - 0.5 * a);
            if stop >= entry {
                stop = entry - a;
            }
            let target = entry + p.reward_r * (entry - stop);
            (Some(r2(entry)), Some(r2(stop)), Some(r2(target)))
        }
        Action::SellBreakdown if !a.is_nan() => (Some(r2(close)), Some(r2(lo + a)), Some(r2(close - p.reward_r * (lo + a - close)))),
        _ => (None, None, None),
    };

    let chg = if n >= 2 { (close / c[i - 1] - 1.0) * 100.0 } else { 0.0 };
    if n < NEW_LISTING_BARS {
        warnings.insert(0, format!("New listing: only {n} bars of history, too few for EMAs, RSI, ADX and ATR"));
    }
    let sig = Signal {
        bars: n,
        symbol: symbol.to_string(),
        timeframe: tf,
        action,
        score: r2(score),
        entry,
        stop,
        target,
        breakout_level: r2(hi),
        breakdown_level: r2(lo),
        resistances: resistances.into_iter().map(r2).collect(),
        supports: supports.into_iter().map(r2).collect(),
        avoid_zones: avoid_zones.into_iter().map(|z| Zone { low: r2(z.low), high: r2(z.high), why: z.why }).collect(),
        reasons,
        warnings,
        ind: Indicators {
            close: r2(close),
            change_pct: r2(chg),
            ema20: r2(e20[i]),
            ema50: r2(e50[i]),
            ema200: r2(e200[i]),
            rsi: r2(rsi[i]),
            macd: r2(m.macd[i]),
            macd_signal: r2(m.signal[i]),
            atr: r2(a),
            adx: r2(adx[i]),
            chop: r2(chop[i]),
            bb_upper: r2(bb.upper[i]),
            bb_lower: r2(bb.lower[i]),
            bb_width_pct: r2(bb_width),
            rel_volume: r2(rel_vol),
            avg_volume: avg_vol.round(),
            psar: r2(sar.sar[i]),
            psar_long: sar.long[i],
            psar_flip_bars: flip,
            patterns: pats.iter().map(|x| x.label().to_string()).collect(),
        },
    };
    let series = Series { ema20: e20, ema50: e50, ema200: e200, bb_upper: bb.upper, bb_lower: bb.lower, rsi };
    (sig, series)
}

/// Pine Script (v6) that draws the same indicators, levels and breakout signals on TradingView.
pub fn pine_script(sig: &Signal, p: &Params) -> String {
    let levels = |v: &[f64], color: &str| {
        v.iter().map(|x| format!("hline({x:.2}, \"\", color={color}, linestyle=hline.style_dotted)\n")).collect::<String>()
    };
    format!(
        r#"//@version=6
// Generated by tvscan for {sym} - paste into the Pine Editor and click "Add to chart"
indicator("tvscan breakout - {sym}", overlay=true)
len   = input.int({lb}, "Breakout lookback")
vmult = input.float({vm}, "Volume multiple")
e20  = ta.ema(close, 20)
e50  = ta.ema(close, 50)
e200 = ta.ema(close, 200)
plot(e20,  "EMA20",  color=color.orange)
plot(e50,  "EMA50",  color=color.blue)
plot(e200, "EMA200", color=color.purple)
hh = ta.highest(high, len)[1]
ll = ta.lowest(low, len)[1]
plot(hh, "Breakout level",  color=color.new(color.green, 0), style=plot.style_stepline)
plot(ll, "Breakdown level", color=color.new(color.red, 0),   style=plot.style_stepline)
relvol = volume / ta.sma(volume, 20)[1]
[_, _, adx] = ta.dmi(14, 14)
chop = 100 * math.log10(math.sum(ta.atr(1), 14) / (ta.highest(14) - ta.lowest(14))) / math.log10(14)
r = ta.rsi(close, 14)
choppy   = chop > 61.8 or adx < 18
extended = close > e20 + 3 * ta.atr(14)
buy  = close > hh and relvol >= vmult and close > e50 and r >= 50 and not choppy and not extended and r <= 80
sell = close < ll and relvol >= vmult and close < e50
plotshape(buy,  "Breakout",  shape.triangleup,   location.belowbar, color.green, size=size.small, text="BUY")
plotshape(sell, "Breakdown", shape.triangledown, location.abovebar, color.red,   size=size.small, text="SELL")
bgcolor(choppy ? color.new(color.gray, 85) : na, title="Avoid: choppy")
bgcolor(extended ? color.new(color.orange, 85) : na, title="Avoid: extended")
alertcondition(buy,  "tvscan breakout",  "{sym} breakout")
alertcondition(sell, "tvscan breakdown", "{sym} breakdown")
// Support / resistance found by tvscan
{res}{sup}"#,
        sym = sig.symbol,
        lb = p.lookback,
        vm = p.vol_mult,
        res = levels(&sig.resistances, "color.red"),
        sup = levels(&sig.supports, "color.green"),
    )
}
