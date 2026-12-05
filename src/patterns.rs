//! Parabolic SAR and candlestick reversal patterns.
//!
//! Standard textbook definitions (Wilder's SAR with step 0.02 / max 0.2; Nison's
//! candlestick patterns). Whether they actually help is left to the ML model,
//! which sees them as features and reports their measured importance.

use crate::bars::Bar;
use serde::{Deserialize, Serialize};

pub struct Sar {
    /// SAR value for each bar.
    pub sar: Vec<f64>,
    /// true while SAR is below price (long trend).
    pub long: Vec<bool>,
}

/// Wilder's Parabolic SAR.
pub fn psar(b: &[Bar], step: f64, max: f64) -> Sar {
    let n = b.len();
    let mut sar = vec![f64::NAN; n];
    let mut long = vec![true; n];
    if n < 3 {
        return Sar { sar, long };
    }
    let mut is_long = b[1].c >= b[0].c;
    let mut ep = if is_long { b[0].h.max(b[1].h) } else { b[0].l.min(b[1].l) };
    let mut s = if is_long { b[0].l.min(b[1].l) } else { b[0].h.max(b[1].h) };
    let mut af = step;
    sar[1] = s;
    long[1] = is_long;
    for i in 2..n {
        s += af * (ep - s);
        if is_long {
            s = s.min(b[i - 1].l).min(b[i - 2].l);
            if b[i].l < s {
                is_long = false;
                s = ep;
                ep = b[i].l;
                af = step;
            } else if b[i].h > ep {
                ep = b[i].h;
                af = (af + step).min(max);
            }
        } else {
            s = s.max(b[i - 1].h).max(b[i - 2].h);
            if b[i].h > s {
                is_long = true;
                s = ep;
                ep = b[i].h;
                af = step;
            } else if b[i].l < ep {
                ep = b[i].l;
                af = (af + step).min(max);
            }
        }
        sar[i] = s;
        long[i] = is_long;
    }
    Sar { sar, long }
}

/// Bars since the last SAR flip at bar i (0 = flipped on this bar).
pub fn bars_since_flip(s: &Sar, i: usize) -> usize {
    let mut k = 0;
    while k < i && s.long[i - k] == s.long[i - k - 1] {
        k += 1;
    }
    k
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pattern {
    BullishAbandonedBaby,
    BearishAbandonedBaby,
    BullishEngulfing,
    BearishEngulfing,
    Hammer,
    ShootingStar,
    MorningStar,
    EveningStar,
}

impl Pattern {
    pub fn label(&self) -> &'static str {
        match self {
            Pattern::BullishAbandonedBaby => "Bullish abandoned baby",
            Pattern::BearishAbandonedBaby => "Bearish abandoned baby",
            Pattern::BullishEngulfing => "Bullish engulfing",
            Pattern::BearishEngulfing => "Bearish engulfing",
            Pattern::Hammer => "Hammer",
            Pattern::ShootingStar => "Shooting star",
            Pattern::MorningStar => "Morning star",
            Pattern::EveningStar => "Evening star",
        }
    }
    /// +1 bullish, -1 bearish.
    pub fn bias(&self) -> f64 {
        match self {
            Pattern::BullishAbandonedBaby | Pattern::BullishEngulfing | Pattern::Hammer | Pattern::MorningStar => 1.0,
            _ => -1.0,
        }
    }
}

fn body(b: &Bar) -> f64 {
    (b.c - b.o).abs()
}
fn range(b: &Bar) -> f64 {
    (b.h - b.l).max(1e-9)
}
fn is_doji(b: &Bar) -> bool {
    body(b) <= 0.1 * range(b)
}
/// Trend into bar i: close vs close `n` bars earlier.
fn trend(b: &[Bar], i: usize, n: usize) -> f64 {
    if i < n {
        0.0
    } else {
        b[i].c / b[i - n].c - 1.0
    }
}

/// Patterns that complete on bar i.
pub fn detect(b: &[Bar], i: usize) -> Vec<Pattern> {
    let mut out = vec![];
    if i < 6 {
        return out;
    }
    let (a, m, c) = (&b[i - 2], &b[i - 1], &b[i]);
    let down_into = trend(b, i - 2, 5) < -0.01;
    let up_into = trend(b, i - 2, 5) > 0.01;

    // Abandoned baby: doji that gaps away from candle 1 (no overlapping shadows),
    // then candle 3 gaps back the other way and closes into candle 1's body.
    if down_into && a.c < a.o && is_doji(m) && m.h < a.l && c.l > m.h && c.c > c.o && c.c > (a.o + a.c) / 2.0 {
        out.push(Pattern::BullishAbandonedBaby);
    }
    if up_into && a.c > a.o && is_doji(m) && m.l > a.h && c.h < m.l && c.c < c.o && c.c < (a.o + a.c) / 2.0 {
        out.push(Pattern::BearishAbandonedBaby);
    }
    // Morning / evening star (gaps on bodies only, small middle body).
    if !out.contains(&Pattern::BullishAbandonedBaby)
        && down_into
        && a.c < a.o
        && body(a) > 0.5 * range(a)
        && body(m) < 0.3 * body(a)
        && m.o.max(m.c) < a.c
        && c.c > c.o
        && c.c > (a.o + a.c) / 2.0
    {
        out.push(Pattern::MorningStar);
    }
    if !out.contains(&Pattern::BearishAbandonedBaby)
        && up_into
        && a.c > a.o
        && body(a) > 0.5 * range(a)
        && body(m) < 0.3 * body(a)
        && m.o.min(m.c) > a.c
        && c.c < c.o
        && c.c < (a.o + a.c) / 2.0
    {
        out.push(Pattern::EveningStar);
    }
    // Engulfing.
    let down_into1 = trend(b, i - 1, 5) < -0.01;
    let up_into1 = trend(b, i - 1, 5) > 0.01;
    if down_into1 && m.c < m.o && c.c > c.o && c.o <= m.c && c.c >= m.o && body(c) > body(m) {
        out.push(Pattern::BullishEngulfing);
    }
    if up_into1 && m.c > m.o && c.c < c.o && c.o >= m.c && c.c <= m.o && body(c) > body(m) {
        out.push(Pattern::BearishEngulfing);
    }
    // Hammer / shooting star.
    let lower = c.o.min(c.c) - c.l;
    let upper = c.h - c.o.max(c.c);
    if down_into1 && body(c) > 0.05 * range(c) && lower >= 2.0 * body(c) && upper <= 0.5 * body(c).max(0.1 * range(c)) {
        out.push(Pattern::Hammer);
    }
    if up_into1 && body(c) > 0.05 * range(c) && upper >= 2.0 * body(c) && lower <= 0.5 * body(c).max(0.1 * range(c)) {
        out.push(Pattern::ShootingStar);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bar(o: f64, h: f64, l: f64, c: f64) -> Bar {
        Bar { t: 0, o, h, l, c, v: 1e6 }
    }
    #[test]
    fn abandoned_baby() {
        let mut b: Vec<Bar> = (0..6).map(|k| {
            let p = 120.0 - k as f64 * 3.0;
            bar(p, p + 1.0, p - 2.0, p - 1.5)
        }).collect();
        b.push(bar(104.0, 104.5, 99.0, 99.5)); // big red
        b.push(bar(97.0, 97.6, 96.4, 97.05)); // doji gapped below
        b.push(bar(99.0, 103.0, 98.5, 102.5)); // gap up, strong green
        let p = detect(&b, b.len() - 1);
        assert!(p.contains(&Pattern::BullishAbandonedBaby), "{p:?}");
    }
    #[test]
    fn sar_flips() {
        let mut b = vec![];
        for k in 0..30 {
            let p = 100.0 + k as f64;
            b.push(bar(p, p + 1.0, p - 1.0, p + 0.5));
        }
        for k in 0..15 {
            let p = 130.0 - 3.0 * k as f64;
            b.push(bar(p, p + 1.0, p - 1.0, p - 0.5));
        }
        let s = psar(&b, 0.02, 0.2);
        assert!(s.long[29]);
        assert!(!s.long[44]);
    }
}
