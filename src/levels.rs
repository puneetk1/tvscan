//! Key Levels: the prices intraday traders watch, as pure functions on 5-minute bars.
//!
//! * pre-market high and low (extended-hours bars, see [`crate::bars::fetch_range_ext`]);
//! * the prior session's high, low and close;
//! * the opening range of the first N minutes;
//! * the session VWAP with ±1σ and ±2σ bands (volume-weighted spread of the typical price);
//! * an anchored VWAP from any bar;
//! * the point of control (POC): the price with the most volume in a simple volume profile.
//!
//! The Day Trader shows them next to each candidate; the strategies keep their own stops.

use crate::bars::Bar;
use crate::market::Market;
use chrono::{NaiveDate, Timelike};
use serde::{Deserialize, Serialize};

/// Bar length assumed for the opening range (5-minute bars).
const BAR_S: i64 = 300;

fn local(mk: Market, t: i64) -> (NaiveDate, u32) {
    let d = mk.at(t);
    (d.date_naive(), d.hour() * 60 + d.minute())
}

fn regular(mk: Market, b: &Bar) -> bool {
    let (d, m) = local(mk, b.t);
    m >= mk.open_min() && m < mk.close_on(d)
}

/// A bar fit for a level: finite prices with high ≥ low (bad data feeds send the odd one).
fn good(b: &Bar) -> bool {
    b.o.is_finite() && b.h.is_finite() && b.l.is_finite() && b.c.is_finite() && b.h >= b.l
}

/// A bar's volume, 0 when it is missing, negative or not a number.
fn vol(b: &Bar) -> f64 {
    if b.v.is_finite() { b.v.max(0.0) } else { 0.0 }
}

fn hi_lo<'a>(it: impl Iterator<Item = &'a Bar>) -> Option<(f64, f64)> {
    let mut out: Option<(f64, f64)> = None;
    for b in it.filter(|b| good(b)) {
        out = Some(match out {
            None => (b.h, b.l),
            Some((h, l)) => (h.max(b.h), l.min(b.l)),
        });
    }
    out
}

/// Pre-market high and low on local date `day` (bars from 04:00 to the open; US only).
pub fn premarket(bars: &[Bar], mk: Market, day: NaiveDate) -> Option<(f64, f64)> {
    hi_lo(bars.iter().filter(|b| {
        let (d, m) = local(mk, b.t);
        d == day && m >= 4 * 60 && m < mk.open_min()
    }))
}

/// The last regular session before `day`: (high, low, close).
pub fn prior_day(bars: &[Bar], mk: Market, day: NaiveDate) -> Option<(f64, f64, f64)> {
    let prev = bars.iter().filter(|b| regular(mk, b)).map(|b| local(mk, b.t).0).filter(|d| *d < day).max()?;
    let sess: Vec<&Bar> = bars.iter().filter(|b| regular(mk, b) && local(mk, b.t).0 == prev).collect();
    let (h, l) = hi_lo(sess.iter().copied())?;
    Some((h, l, sess.last()?.c))
}

/// The opening range of the first `minutes` of the regular session on `day`, once complete
/// (the session's first bar must start at the open and a bar must reach the range's end).
pub fn opening_range(bars: &[Bar], mk: Market, day: NaiveDate, minutes: u32) -> Option<(f64, f64)> {
    let open = mk.open_min();
    let sess: Vec<&Bar> = bars.iter().filter(|b| regular(mk, b) && local(mk, b.t).0 == day).collect();
    let first = sess.first()?;
    if local(mk, first.t).1 != open || minutes == 0 {
        return None;
    }
    let end = first.t + minutes as i64 * 60;
    if !sess.iter().any(|b| b.t + BAR_S >= end) {
        return None;
    }
    hi_lo(sess.into_iter().filter(|b| b.t < end))
}

/// Volume-weighted average of the typical price over `bars`, and the volume-weighted standard
/// deviation of the typical price around it. Bars without volume count once each.
pub fn vwap_sd(bars: &[Bar]) -> Option<(f64, f64)> {
    let bars: Vec<&Bar> = bars.iter().filter(|b| good(b)).collect();
    if bars.is_empty() {
        return None;
    }
    let any_vol = bars.iter().any(|b| vol(b) > 0.0);
    let w = |b: &Bar| if any_vol { vol(b) } else { 1.0 };
    let tp = |b: &Bar| (b.h + b.l + b.c) / 3.0;
    let sw: f64 = bars.iter().map(|b| w(b)).sum();
    if !(sw > 0.0) || !sw.is_finite() {
        return None;
    }
    let vw = bars.iter().map(|b| w(b) * tp(b)).sum::<f64>() / sw;
    let var = bars.iter().map(|b| w(b) * (tp(b) - vw).powi(2)).sum::<f64>() / sw;
    (vw.is_finite() && var.is_finite()).then(|| (vw, var.max(0.0).sqrt()))
}

/// VWAP anchored at bar `from` (inclusive) to the last bar.
pub fn anchored_vwap(bars: &[Bar], from: usize) -> Option<f64> {
    bars.get(from..).and_then(vwap_sd).map(|x| x.0)
}

/// Point of control: the centre of the busiest of `bins` equal price bins, each bar's volume
/// spread evenly over its high-low range.
pub fn poc(bars: &[Bar], bins: usize) -> Option<f64> {
    let (hi, lo) = hi_lo(bars.iter())?;
    let last_close = || bars.iter().rev().find(|b| good(b)).map(|b| b.c);
    if bins == 0 || !(hi > lo) {
        return last_close();
    }
    let step = (hi - lo) / bins as f64;
    let mut v = vec![0.0f64; bins];
    // Clamped in floating point first: a price outside [lo, hi] can never index out of range.
    let idx = |p: f64| (((p - lo) / step).clamp(0.0, (bins - 1) as f64)) as usize;
    for b in bars.iter().filter(|b| good(b)) {
        let (a, z) = (idx(b.l), idx(b.h));
        let (a, z) = (a.min(z), a.max(z));
        let k = (z - a + 1) as f64;
        let x = vol(b);
        for c in &mut v[a..=z] {
            *c += x / k;
        }
    }
    if v.iter().all(|x| *x <= 0.0) {
        return last_close();
    }
    let best = (0..bins).max_by(|&a, &b| v[a].partial_cmp(&v[b]).unwrap_or(std::cmp::Ordering::Equal))?;
    Some(lo + (best as f64 + 0.5) * step)
}

/// The levels for the session of the last bar.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Levels {
    pub day: String,
    pub pm_high: Option<f64>,
    pub pm_low: Option<f64>,
    pub pd_high: Option<f64>,
    pub pd_low: Option<f64>,
    pub pd_close: Option<f64>,
    pub or_minutes: u32,
    pub or_high: Option<f64>,
    pub or_low: Option<f64>,
    pub vwap: Option<f64>,
    /// One volume-weighted standard deviation of the session's typical price.
    pub vwap_sd: Option<f64>,
    /// Point of control of today's regular session.
    pub poc: Option<f64>,
}

impl Levels {
    /// Levels for the session of the last bar in `bars` (5-minute bars, extended hours allowed).
    pub fn compute(bars: &[Bar], mk: Market, or_minutes: u32) -> Levels {
        let Some(last) = bars.iter().rev().find(|b| regular(mk, b)).or(bars.last()) else { return Levels::default() };
        let day = local(mk, last.t).0;
        let today: Vec<Bar> = bars.iter().filter(|b| regular(mk, b) && local(mk, b.t).0 == day).copied().collect();
        let pm = premarket(bars, mk, day);
        let pd = prior_day(bars, mk, day);
        let or = opening_range(bars, mk, day, or_minutes);
        let vw = vwap_sd(&today);
        Levels {
            day: day.to_string(),
            pm_high: pm.map(|x| x.0),
            pm_low: pm.map(|x| x.1),
            pd_high: pd.map(|x| x.0),
            pd_low: pd.map(|x| x.1),
            pd_close: pd.map(|x| x.2),
            or_minutes,
            or_high: or.map(|x| x.0),
            or_low: or.map(|x| x.1),
            vwap: vw.map(|x| x.0),
            vwap_sd: vw.map(|x| x.1),
            poc: poc(&today, 40),
        }
    }

    /// VWAP ± k standard deviations.
    pub fn band(&self, k: f64) -> Option<(f64, f64)> {
        let (v, s) = (self.vwap?, self.vwap_sd?);
        Some((v - k * s, v + k * s))
    }

    /// One line for the UI, e.g. "PDH 101.20 · PDL 98.40 · VWAP 100.10 (±1σ 99.60-100.60) · POC 100.00".
    pub fn summary(&self) -> String {
        let f = |name: &str, x: Option<f64>| x.map(|v| format!("{name} {v:.2}"));
        let mut parts: Vec<String> = [f("PMH", self.pm_high), f("PML", self.pm_low), f("PDH", self.pd_high), f("PDL", self.pd_low), f("PDC", self.pd_close)].into_iter().flatten().collect();
        if let (Some(h), Some(l)) = (self.or_high, self.or_low) {
            parts.push(format!("OR{} {l:.2}-{h:.2}", self.or_minutes));
        }
        if let (Some(v), Some((a, b)), Some((c, d))) = (self.vwap, self.band(1.0), self.band(2.0)) {
            parts.push(format!("VWAP {v:.2} (±1σ {a:.2}-{b:.2}, ±2σ {c:.2}-{d:.2})"));
        }
        parts.extend(f("POC", self.poc));
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ny(d: u32, h: u32, m: u32) -> i64 {
        Market::Us.tz().with_ymd_and_hms(2026, 12, d, h, m, 0).single().unwrap().timestamp()
    }
    fn bar(t: i64, o: f64, h: f64, l: f64, c: f64, v: f64) -> Bar {
        Bar { t, o, h, l, c, v }
    }

    /// Wed 16 Dec (regular session 98-102) and Thu 17 Dec with a pre-market.
    fn sample() -> Vec<Bar> {
        let mut v = vec![];
        for k in 0..78 {
            let p: f64 = 100.0 + if k == 10 { 2.0 } else if k == 20 { -2.0 } else { 0.0 };
            v.push(bar(ny(16, 9, 30) + k * 300, 100.0, p.max(100.0) + 0.1, p.min(100.0) - 0.1, 100.0 + 0.01 * k as f64, 1000.0));
        }
        v.push(bar(ny(17, 7, 0), 101.0, 103.0, 100.5, 102.0, 0.0));
        v.push(bar(ny(17, 8, 0), 102.0, 102.5, 99.5, 101.5, 0.0));
        for k in 0..12 {
            let c = 101.0 + 0.1 * k as f64;
            // The busiest bars sit around 101.2.
            let vol = if (2..=4).contains(&k) { 5000.0 } else { 1000.0 };
            v.push(bar(ny(17, 9, 30) + k * 300, c - 0.05, c + 0.1, c - 0.1, c, vol));
        }
        v
    }

    #[test]
    fn levels_from_bars() {
        let b = sample();
        let mk = Market::Us;
        let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        assert_eq!(premarket(&b, mk, day), Some((103.0, 99.5)));
        let (h, l, c) = prior_day(&b, mk, day).unwrap();
        assert!((h - 102.1).abs() < 1e-9 && (l - 97.9).abs() < 1e-9 && (c - 100.77).abs() < 1e-9);
        // First 15 minutes: bars 9:30, 9:35, 9:40.
        let (oh, ol) = opening_range(&b, mk, day, 15).unwrap();
        assert!((oh - 101.3).abs() < 1e-9 && (ol - 100.9).abs() < 1e-9);
        // An opening range that hasn't finished is None.
        assert!(opening_range(&b, mk, day, 90).is_none());
        let lv = Levels::compute(&b, mk, 15);
        assert_eq!(lv.day, "2026-12-17");
        let (vw, sd) = (lv.vwap.unwrap(), lv.vwap_sd.unwrap());
        assert!(vw > 101.0 && vw < 102.1 && sd > 0.0);
        let (lo1, hi1) = lv.band(1.0).unwrap();
        let (lo2, hi2) = lv.band(2.0).unwrap();
        assert!(lo2 < lo1 && lo1 < vw && vw < hi1 && hi1 < hi2);
        let p = lv.poc.unwrap();
        assert!((p - 101.25).abs() < 0.15, "poc {p}");
        assert!(lv.summary().contains("PDH 102.10") && lv.summary().contains("POC"));
    }

    #[test]
    fn vwap_and_anchored_vwap() {
        let b = vec![bar(0, 10.0, 10.0, 10.0, 10.0, 100.0), bar(300, 20.0, 20.0, 20.0, 20.0, 300.0)];
        let (vw, sd) = vwap_sd(&b).unwrap();
        assert!((vw - 17.5).abs() < 1e-9);
        assert!((sd - (0.25f64 * 56.25 + 0.75 * 6.25).sqrt()).abs() < 1e-9);
        assert!((anchored_vwap(&b, 1).unwrap() - 20.0).abs() < 1e-9);
        assert!(anchored_vwap(&b, 5).is_none());
        assert!(vwap_sd(&[]).is_none());
    }

    #[test]
    fn bad_bars_never_panic() {
        // High below low, NaN prices, infinite and zero volume.
        let b = vec![
            bar(0, 10.0, 9.0, 11.0, 10.0, 100.0),
            bar(300, f64::NAN, 12.0, 10.0, 11.0, 100.0),
            bar(600, 10.0, 10.5, 9.5, 10.2, f64::INFINITY),
            bar(900, 10.0, 10.4, 9.8, 10.1, 0.0),
        ];
        let p = poc(&b, 40).unwrap();
        assert!(p.is_finite() && (9.5..=10.5).contains(&p), "{p}");
        assert!(poc(&b[..1], 40).is_none(), "only a bad bar");
        assert!(poc(&[], 40).is_none());
        let (vw, sd) = vwap_sd(&b).unwrap();
        assert!(vw.is_finite() && sd.is_finite());
        assert!(vwap_sd(&b[..2]).is_none());
        let lv = Levels::compute(&b, Market::Us, 15);
        assert!(lv.summary().is_empty() || !lv.summary().contains("NaN"));
    }
}
