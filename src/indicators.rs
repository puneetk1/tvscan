//! Technical indicators. Every function returns a series the same length as the
//! input, with `f64::NAN` where the value is not yet defined.

use crate::bars::Bar;

pub fn closes(b: &[Bar]) -> Vec<f64> {
    b.iter().map(|x| x.c).collect()
}

pub fn sma(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if n == 0 || x.len() < n {
        return out;
    }
    let mut sum: f64 = x[..n].iter().sum();
    out[n - 1] = sum / n as f64;
    for i in n..x.len() {
        sum += x[i] - x[i - n];
        out[i] = sum / n as f64;
    }
    out
}

pub fn ema(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if n == 0 || x.len() < n {
        return out;
    }
    let k = 2.0 / (n as f64 + 1.0);
    let mut prev = x[..n].iter().sum::<f64>() / n as f64;
    out[n - 1] = prev;
    for i in n..x.len() {
        prev = x[i] * k + prev * (1.0 - k);
        out[i] = prev;
    }
    out
}

/// Wilder's RSI.
pub fn rsi(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if x.len() <= n {
        return out;
    }
    let (mut g, mut l) = (0.0, 0.0);
    for i in 1..=n {
        let d = x[i] - x[i - 1];
        if d > 0.0 { g += d } else { l -= d }
    }
    g /= n as f64;
    l /= n as f64;
    out[n] = if l == 0.0 { 100.0 } else { 100.0 - 100.0 / (1.0 + g / l) };
    for i in n + 1..x.len() {
        let d = x[i] - x[i - 1];
        g = (g * (n as f64 - 1.0) + d.max(0.0)) / n as f64;
        l = (l * (n as f64 - 1.0) + (-d).max(0.0)) / n as f64;
        out[i] = if l == 0.0 { 100.0 } else { 100.0 - 100.0 / (1.0 + g / l) };
    }
    out
}

pub struct Macd {
    pub macd: Vec<f64>,
    pub signal: Vec<f64>,
    pub hist: Vec<f64>,
}

pub fn macd(x: &[f64], fast: usize, slow: usize, sig: usize) -> Macd {
    let (f, s) = (ema(x, fast), ema(x, slow));
    let macd: Vec<f64> = f.iter().zip(&s).map(|(a, b)| a - b).collect();
    // EMA of the defined part of the MACD line
    let start = macd.iter().position(|v| !v.is_nan()).unwrap_or(macd.len());
    let mut signal = vec![f64::NAN; x.len()];
    let tail = ema(&macd[start..], sig);
    signal[start..].copy_from_slice(&tail);
    let hist = macd.iter().zip(&signal).map(|(a, b)| a - b).collect();
    Macd { macd, signal, hist }
}

fn true_range(b: &[Bar]) -> Vec<f64> {
    b.iter()
        .enumerate()
        .map(|(i, x)| {
            if i == 0 {
                x.h - x.l
            } else {
                let pc = b[i - 1].c;
                (x.h - x.l).max((x.h - pc).abs()).max((x.l - pc).abs())
            }
        })
        .collect()
}

/// Wilder-smoothed series (used by ATR and ADX).
fn wilder(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![f64::NAN; x.len()];
    if x.len() < n {
        return out;
    }
    let mut prev = x[..n].iter().sum::<f64>() / n as f64;
    out[n - 1] = prev;
    for i in n..x.len() {
        prev = (prev * (n as f64 - 1.0) + x[i]) / n as f64;
        out[i] = prev;
    }
    out
}

pub fn atr(b: &[Bar], n: usize) -> Vec<f64> {
    wilder(&true_range(b), n)
}

/// Average Directional Index (trend strength).
pub fn adx(b: &[Bar], n: usize) -> Vec<f64> {
    let len = b.len();
    let mut pdm = vec![0.0; len];
    let mut ndm = vec![0.0; len];
    for i in 1..len {
        let up = b[i].h - b[i - 1].h;
        let dn = b[i - 1].l - b[i].l;
        if up > dn && up > 0.0 {
            pdm[i] = up;
        }
        if dn > up && dn > 0.0 {
            ndm[i] = dn;
        }
    }
    // Bar 0 has no directional movement (no prior bar): seed the averages from bar 1 on.
    let from1 = |x: &[f64]| {
        let mut out = vec![f64::NAN; x.len()];
        if x.len() > 1 {
            out[1..].copy_from_slice(&wilder(&x[1..], n));
        }
        out
    };
    let (tr, p, m) = (from1(&true_range(b)), from1(&pdm), from1(&ndm));
    let dx: Vec<f64> = (0..len)
        .map(|i| {
            let (pdi, ndi) = (100.0 * p[i] / tr[i], 100.0 * m[i] / tr[i]);
            if (pdi + ndi).abs() < f64::EPSILON { f64::NAN } else { 100.0 * (pdi - ndi).abs() / (pdi + ndi) }
        })
        .collect();
    let start = dx.iter().position(|v| !v.is_nan()).unwrap_or(len);
    let mut out = vec![f64::NAN; len];
    if start >= len {
        return out;
    }
    let tail = wilder(&dx[start..], n);
    out[start..].copy_from_slice(&tail);
    out
}

pub struct Bands {
    pub mid: Vec<f64>,
    pub upper: Vec<f64>,
    pub lower: Vec<f64>,
}

pub fn bollinger(x: &[f64], n: usize, k: f64) -> Bands {
    let mid = sma(x, n);
    let mut upper = vec![f64::NAN; x.len()];
    let mut lower = vec![f64::NAN; x.len()];
    for i in n.saturating_sub(1)..x.len() {
        if i + 1 < n {
            continue;
        }
        let w = &x[i + 1 - n..=i];
        let var = w.iter().map(|v| (v - mid[i]).powi(2)).sum::<f64>() / n as f64;
        upper[i] = mid[i] + k * var.sqrt();
        lower[i] = mid[i] - k * var.sqrt();
    }
    Bands { mid, upper, lower }
}

/// Choppiness Index: > 61.8 = choppy / range-bound, < 38.2 = trending.
pub fn chop(b: &[Bar], n: usize) -> Vec<f64> {
    let tr = true_range(b);
    let mut out = vec![f64::NAN; b.len()];
    for i in n..b.len() {
        let w = &b[i + 1 - n..=i];
        let hh = w.iter().map(|x| x.h).fold(f64::MIN, f64::max);
        let ll = w.iter().map(|x| x.l).fold(f64::MAX, f64::min);
        let s: f64 = tr[i + 1 - n..=i].iter().sum();
        if hh > ll {
            out[i] = 100.0 * (s / (hh - ll)).log10() / (n as f64).log10();
        }
    }
    out
}

/// Highest high of the `n` bars *before* bar i (so a close above it is a breakout).
pub fn prior_high(b: &[Bar], i: usize, n: usize) -> Option<f64> {
    (i >= n).then(|| b[i - n..i].iter().map(|x| x.h).fold(f64::MIN, f64::max))
}

pub fn prior_low(b: &[Bar], i: usize, n: usize) -> Option<f64> {
    (i >= n).then(|| b[i - n..i].iter().map(|x| x.l).fold(f64::MAX, f64::min))
}

/// Swing highs/lows (fractal pivots with `k` bars each side).
pub fn pivots(b: &[Bar], k: usize) -> (Vec<(usize, f64)>, Vec<(usize, f64)>) {
    let (mut hi, mut lo) = (vec![], vec![]);
    if b.len() < 2 * k + 1 {
        return (hi, lo);
    }
    for i in k..b.len() - k {
        let w = &b[i - k..=i + k];
        if w.iter().all(|x| x.h <= b[i].h) {
            hi.push((i, b[i].h));
        }
        if w.iter().all(|x| x.l >= b[i].l) {
            lo.push((i, b[i].l));
        }
    }
    (hi, lo)
}

/// Cluster nearby price levels (within `tol` fraction) and return the cluster averages.
pub fn cluster_levels(mut v: Vec<f64>, tol: f64) -> Vec<f64> {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<(f64, usize)> = vec![];
    for x in v {
        match out.last_mut() {
            Some((avg, n)) if (x - *avg).abs() / *avg <= tol => {
                *avg = (*avg * *n as f64 + x) / (*n as f64 + 1.0);
                *n += 1;
            }
            _ => out.push((x, 1)),
        }
    }
    out.into_iter().map(|(a, _)| a).collect()
}

pub fn last(x: &[f64]) -> f64 {
    *x.last().unwrap_or(&f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sma_ema_rsi() {
        let x: Vec<f64> = (1..=30).map(|v| v as f64).collect();
        assert_eq!(sma(&x, 5)[4], 3.0);
        assert!((ema(&x, 5)[29] - 28.0).abs() < 1e-9);
        assert_eq!(rsi(&x, 14)[29], 100.0);
    }

    #[test]
    fn adx_seed_skips_bar_zero() {
        // Alternating up and down bars: +DM and -DM take turns from bar 1.
        let b: Vec<Bar> = (0..60)
            .map(|i| {
                let up = i % 2 == 1;
                let base = 100.0 + if up { 1.0 } else { 0.0 };
                Bar { t: i as i64, o: base, h: base + 1.0, l: base - 1.0, c: base, v: 1.0 }
            })
            .collect();
        let a = adx(&b, 14);
        // TR and the DMs average bars 1-14 (first at 14), DX is smoothed over 14 more.
        assert_eq!(a.iter().position(|v| v.is_finite()), Some(27));
        // The seed holds 7 up and 7 down moves: balanced, so the ADX is near zero, not skewed
        // by an empty bar 0.
        assert!(a[27] < 10.0, "{}", a[27]);
    }
}
