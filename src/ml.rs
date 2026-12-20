//! Machine learning for the trading agents.
//!
//! * **Features**: 30 readings per bar: 24 from the stock's own chart (trend, momentum,
//!   volatility, volume, Parabolic SAR state, candlestick patterns), scaled by ATR or price
//!   so they mean the same thing for a $20 stock and a $900 stock, plus 6 market-regime
//!   readings from SPY (S&P 500 trend and volatility, and the stock's strength against it).
//! * **Labels** (triple barrier): from a bar's close, does price hit +2 ATR before -1 ATR
//!   within 10 bars? Separate labels for longs and shorts, so the model answers the
//!   question a trader asks: "is a 2:1 trade here worth taking?"
//! * **Model**: a random forest (bagged decision trees on quantile-binned features), written
//!   in plain Rust so it trains in seconds with no Python.
//! * **Validation**: walk-forward over three test periods (roughly the last three years).
//!   For each, the model is trained only on older data (with an embargo gap so labels can't
//!   leak) and scored on bars it has never seen. The most recent period is also run through
//!   the backtester. The Quant's voting strength uses the AUC averaged over all three, so
//!   one lucky year can't make it loud. The deployed model is then refit on everything.

use crate::bars::Bar;
use crate::indicators as ind;
use crate::patterns::{self, Pattern};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const HORIZON: usize = 10;
pub const TARGET_ATR: f64 = 2.0;
pub const STOP_ATR: f64 = 1.0;
const WARMUP: usize = 210;

/// The market benchmark used for regime and relative-strength features.
pub const MARKET: &str = "SPY";

pub const FEATURES: [&str; 30] = [
    "ret_1d_pct",
    "ret_5d_pct",
    "ret_20d_pct",
    "dist_ema20_atr",
    "dist_ema50_atr",
    "dist_ema200_atr",
    "ema50_vs_ema200_pct",
    "rsi14",
    "macd_hist_atr",
    "adx14",
    "chop14",
    "bollinger_pct_b",
    "bollinger_width_pct",
    "log_rel_volume",
    "atr_pct",
    "dist_20bar_high_atr",
    "dist_20bar_low_atr",
    "psar_long",
    "psar_bars_since_flip",
    "bullish_candle_pattern",
    "bearish_candle_pattern",
    "abandoned_baby",
    "gap_pct",
    "close_in_bar_range",
    "mkt_ret_20d_pct",
    "mkt_dist_ema200_pct",
    "mkt_atr_pct",
    "rel_strength_5d_pct",
    "rel_strength_20d_pct",
    "rel_strength_60d_pct",
];

/// Index of a feature by name (panics on a typo, caught by tests).
pub fn feature(name: &str) -> usize {
    FEATURES.iter().position(|f| *f == name).unwrap_or_else(|| panic!("unknown feature {name}"))
}

/// Market regime from SPY daily bars, looked up without look-ahead: a stock's daily bar sees
/// only SPY sessions that closed strictly before the stock's own session closed (ASX bars see
/// the previous New York session; US bars the session before theirs, since today's SPY close
/// is not final while the stock's bar is forming).
pub struct Market {
    /// (SPY session close, unix seconds; ret_5d %, ret_20d %, ret_60d %, dist from 200 EMA %,
    /// ATR % of price), in time order.
    rows: Vec<(i64, [f64; 5])>,
}

/// The market a daily bar belongs to, from its timestamp: Yahoo stamps daily bars at the
/// session open, which falls in Sydney's trading day (07:00-17:00) for ASX stocks and in the
/// Sydney night for US stocks (09:30 New York = 00:30-01:30 Sydney).
pub fn bar_market(t: i64) -> crate::market::Market {
    use chrono::Timelike;
    let d = crate::market::Market::Asx.at(t);
    let m = d.hour() * 60 + d.minute();
    if (7 * 60..17 * 60).contains(&m) { crate::market::Market::Asx } else { crate::market::Market::Us }
}

/// Unix seconds of the regular-session close on the local date of a daily bar stamped `t`.
pub fn session_close(mk: crate::market::Market, t: i64) -> i64 {
    use chrono::TimeZone;
    let day = mk.at(t).date_naive();
    let m = mk.close_on(day);
    day.and_hms_opt(m / 60, m % 60, 0).and_then(|x| mk.tz().from_local_datetime(&x).single()).map(|x| x.timestamp()).unwrap_or(t)
}

impl Market {
    pub fn new(spy: &[Bar]) -> Self {
        let c = ind::closes(spy);
        let e200 = ind::ema(&c, 200);
        let atr = ind::atr(spy, 14);
        let mut rows = vec![];
        for i in WARMUP..spy.len() {
            let v = [
                (c[i] / c[i - 5] - 1.0) * 100.0,
                (c[i] / c[i - 20] - 1.0) * 100.0,
                (c[i] / c[i - 60] - 1.0) * 100.0,
                (c[i] / e200[i] - 1.0) * 100.0,
                atr[i] / c[i] * 100.0,
            ];
            if v.iter().all(|x| x.is_finite()) {
                rows.push((session_close(crate::market::Market::Us, spy[i].t), v));
            }
        }
        rows.sort_by_key(|r| r.0);
        Self { rows }
    }
    /// SPY's readings for a stock's daily bar stamped `t`: the latest SPY session that closed
    /// strictly before the bar's own session close. None when SPY history doesn't reach back.
    fn at(&self, t: i64) -> Option<&[f64; 5]> {
        let close = session_close(bar_market(t), t);
        let k = self.rows.partition_point(|r| r.0 < close);
        // Too stale to describe the market (more than a week of missing SPY data).
        let r = self.rows.get(k.checked_sub(1)?)?;
        (close - r.0 <= 7 * 86_400).then_some(&r.1)
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// All indicator series for one symbol, computed once.
pub struct Frame<'a> {
    b: &'a [Bar],
    c: Vec<f64>,
    e20: Vec<f64>,
    e50: Vec<f64>,
    e200: Vec<f64>,
    rsi: Vec<f64>,
    hist: Vec<f64>,
    atr: Vec<f64>,
    adx: Vec<f64>,
    chop: Vec<f64>,
    bbu: Vec<f64>,
    bbl: Vec<f64>,
    bbm: Vec<f64>,
    vavg: Vec<f64>,
    sar: patterns::Sar,
    mkt: &'a Market,
}

impl<'a> Frame<'a> {
    pub fn new(b: &'a [Bar], mkt: &'a Market) -> Self {
        let c = ind::closes(b);
        let vols: Vec<f64> = b.iter().map(|x| x.v).collect();
        let bb = ind::bollinger(&c, 20, 2.0);
        Self {
            e20: ind::ema(&c, 20),
            e50: ind::ema(&c, 50),
            e200: ind::ema(&c, 200),
            rsi: ind::rsi(&c, 14),
            hist: ind::macd(&c, 12, 26, 9).hist,
            atr: ind::atr(b, 14),
            adx: ind::adx(b, 14),
            chop: ind::chop(b, 14),
            bbu: bb.upper,
            bbl: bb.lower,
            bbm: bb.mid,
            vavg: ind::sma(&vols, 20),
            sar: patterns::psar(b, 0.02, 0.2),
            mkt,
            c,
            b,
        }
    }

    pub fn len(&self) -> usize {
        self.b.len()
    }

    /// Feature vector for bar i, or None during warm-up / bad data.
    pub fn row(&self, i: usize) -> Option<Vec<f32>> {
        if i < WARMUP || i >= self.b.len() {
            return None;
        }
        let (b, c) = (self.b, &self.c);
        let a = self.atr[i];
        if !(a > 0.0) || c[i] <= 0.0 {
            return None;
        }
        let hi = ind::prior_high(b, i, 20)?;
        let lo = ind::prior_low(b, i, 20)?;
        let pats = patterns::detect(b, i);
        let bull = pats.iter().filter(|p| p.bias() > 0.0).count() as f64;
        let bear = pats.iter().filter(|p| p.bias() < 0.0).count() as f64;
        let baby = if pats.contains(&Pattern::BullishAbandonedBaby) {
            1.0
        } else if pats.contains(&Pattern::BearishAbandonedBaby) {
            -1.0
        } else {
            0.0
        };
        let vavg = self.vavg[i - 1];
        let rv = if vavg > 0.0 { (b[i].v / vavg).max(1e-3).ln() } else { 0.0 };
        let width = self.bbu[i] - self.bbl[i];
        // No SPY bar for this day (or not enough SPY history): skip the bar.
        let m = self.mkt.at(b[i].t)?;
        let ret = |n: usize| (c[i] / c[i - n] - 1.0) * 100.0;
        let v = [
            (c[i] / c[i - 1] - 1.0) * 100.0,
            (c[i] / c[i - 5] - 1.0) * 100.0,
            (c[i] / c[i - 20] - 1.0) * 100.0,
            (c[i] - self.e20[i]) / a,
            (c[i] - self.e50[i]) / a,
            (c[i] - self.e200[i]) / a,
            (self.e50[i] / self.e200[i] - 1.0) * 100.0,
            self.rsi[i],
            self.hist[i] / a,
            self.adx[i],
            self.chop[i],
            if width > 0.0 { (c[i] - self.bbl[i]) / width } else { 0.5 },
            width / self.bbm[i] * 100.0,
            rv,
            a / c[i] * 100.0,
            (c[i] - hi) / a,
            (c[i] - lo) / a,
            if self.sar.long[i] { 1.0 } else { 0.0 },
            patterns::bars_since_flip(&self.sar, i).min(30) as f64,
            bull,
            bear,
            baby,
            (b[i].o / c[i - 1] - 1.0) * 100.0,
            (c[i] - b[i].l) / (b[i].h - b[i].l).max(1e-9),
            m[1],
            m[3],
            m[4],
            ret(5) - m[0],
            ret(20) - m[1],
            ret(60) - m[2],
        ];
        if v.iter().any(|x| !x.is_finite()) {
            return None;
        }
        Some(v.iter().map(|x| *x as f32).collect())
    }

    /// Triple-barrier outcome in R for a long (or short) entered at bar i's close.
    /// Returns (hit_target, r_multiple). If both barriers are inside one bar, the stop wins.
    pub fn outcome(&self, i: usize, long: bool) -> Option<(bool, f64)> {
        let b = self.b;
        if i + HORIZON >= b.len() {
            return None;
        }
        let a = self.atr[i];
        let e = self.c[i];
        let (tgt, stp) = if long { (e + TARGET_ATR * a, e - STOP_ATR * a) } else { (e - TARGET_ATR * a, e + STOP_ATR * a) };
        for j in i + 1..=i + HORIZON {
            let (hit_t, hit_s) = if long { (b[j].h >= tgt, b[j].l <= stp) } else { (b[j].l <= tgt, b[j].h >= stp) };
            if hit_s {
                return Some((false, -1.0));
            }
            if hit_t {
                return Some((true, TARGET_ATR / STOP_ATR));
            }
        }
        let last = self.c[i + HORIZON];
        let r = if long { (last - e) / (STOP_ATR * a) } else { (e - last) / (STOP_ATR * a) };
        Some((false, r))
    }

    /// The simple rule-based breakout entry (same idea as signals::analyze), for comparison.
    pub fn rule_breakout(&self, i: usize) -> bool {
        let b = self.b;
        let Some(hi) = ind::prior_high(b, i, 20) else { return false };
        let vavg = self.vavg[i - 1];
        self.c[i] > hi
            && vavg > 0.0
            && b[i].v >= 1.5 * vavg
            && self.c[i] > self.e50[i]
            && self.rsi[i] >= 50.0
            && self.rsi[i] <= 80.0
            && self.c[i] <= self.e20[i] + 3.0 * self.atr[i]
    }
    pub fn rule_breakdown(&self, i: usize) -> bool {
        let b = self.b;
        let Some(lo) = ind::prior_low(b, i, 20) else { return false };
        let vavg = self.vavg[i - 1];
        self.c[i] < lo && vavg > 0.0 && b[i].v >= 1.5 * vavg && self.c[i] < self.e50[i] && self.e50[i] < self.e200[i]
    }
    pub fn time(&self, i: usize) -> i64 {
        self.b[i].t
    }
}

// ───────────────────────────── random forest ─────────────────────────────

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Node {
    Leaf { p: f32 },
    Split { f: u16, t: f32, l: u32, r: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

impl Tree {
    fn predict(&self, x: &[f32]) -> f32 {
        let mut k = 0usize;
        loop {
            match &self.nodes[k] {
                Node::Leaf { p } => return *p,
                Node::Split { f, t, l, r } => k = if x[*f as usize] <= *t { *l as usize } else { *r as usize },
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForestParams {
    pub trees: usize,
    pub max_depth: usize,
    pub min_leaf: usize,
    pub bins: usize,
    pub seed: u64,
}

impl Default for ForestParams {
    fn default() -> Self {
        Self { trees: 80, max_depth: 7, min_leaf: 40, bins: 32, seed: 0x5EED_CAFE }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Forest {
    pub trees: Vec<Tree>,
    /// Gini-gain importance per feature, normalised to sum to 1.
    pub importance: Vec<f64>,
}

impl Forest {
    pub fn predict(&self, x: &[f32]) -> f64 {
        if self.trees.is_empty() {
            return 0.0;
        }
        self.trees.iter().map(|t| t.predict(x) as f64).sum::<f64>() / self.trees.len() as f64
    }

    pub fn fit(x: &[Vec<f32>], y: &[bool], p: &ForestParams) -> Forest {
        Self::fit_oob(x, y, p, &[]).0
    }

    /// Fit, and give the out-of-bag prediction of each row in `oob_rows` (indices into `x`):
    /// the average over only the trees whose bootstrap sample left that row out, so it is an
    /// honest, out-of-sample score of a training row. None for a row no tree left out.
    pub fn fit_oob(x: &[Vec<f32>], y: &[bool], p: &ForestParams, oob_rows: &[usize]) -> (Forest, Vec<Option<f64>>) {
        let n = x.len();
        let nf = x.first().map(|r| r.len()).unwrap_or(0);
        if n == 0 || nf == 0 {
            return (Forest { trees: vec![], importance: vec![0.0; nf] }, vec![None; oob_rows.len()]);
        }
        // Quantile bin edges per feature.
        let edges: Vec<Vec<f32>> = (0..nf)
            .map(|f| {
                let mut v: Vec<f32> = x.iter().map(|r| r[f]).collect();
                v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let mut e: Vec<f32> = (1..p.bins).map(|k| v[(k * (n - 1)) / p.bins]).collect();
                e.dedup();
                e
            })
            .collect();
        let binned: Vec<Vec<u8>> = x
            .iter()
            .map(|r| (0..nf).map(|f| edges[f].partition_point(|e| *e < r[f]) as u8).collect())
            .collect();
        let mtry = ((nf as f64).sqrt().round() as usize).max(1);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
        type Grown = (Tree, Vec<f64>, Vec<f64>, Vec<u32>);
        let results: Vec<Grown> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    let (binned, edges) = (&binned, &edges);
                    s.spawn(move || {
                        let mut out = vec![];
                        for k in (t..p.trees).step_by(threads) {
                            let mut rng = Rng(p.seed ^ (k as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                            let idx: Vec<u32> = (0..n).map(|_| rng.below(n) as u32).collect();
                            let mut inbag = vec![false; if oob_rows.is_empty() { 0 } else { n }];
                            if !oob_rows.is_empty() {
                                for &i in &idx {
                                    inbag[i as usize] = true;
                                }
                            }
                            let mut b = Builder { x: binned, y, edges, p, mtry, nf, rng, nodes: vec![], imp: vec![0.0; nf] };
                            b.grow(idx, 0);
                            let tree = Tree { nodes: b.nodes };
                            let (mut sums, mut cnts) = (vec![0.0f64; oob_rows.len()], vec![0u32; oob_rows.len()]);
                            for (j, &row) in oob_rows.iter().enumerate() {
                                if row < n && !inbag[row] {
                                    sums[j] += tree.predict(&x[row]) as f64;
                                    cnts[j] += 1;
                                }
                            }
                            out.push((tree, b.imp, sums, cnts));
                        }
                        out
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        let mut importance = vec![0.0; nf];
        let mut trees = vec![];
        let (mut sums, mut cnts) = (vec![0.0f64; oob_rows.len()], vec![0u32; oob_rows.len()]);
        for (t, imp, s, c) in results {
            for (a, b) in importance.iter_mut().zip(imp) {
                *a += b;
            }
            for j in 0..oob_rows.len() {
                sums[j] += s[j];
                cnts[j] += c[j];
            }
            trees.push(t);
        }
        let s: f64 = importance.iter().sum();
        if s > 0.0 {
            importance.iter_mut().for_each(|v| *v /= s);
        }
        let oob = sums.iter().zip(&cnts).map(|(s, c)| (*c > 0).then(|| s / *c as f64)).collect();
        (Forest { trees, importance }, oob)
    }
}

struct Builder<'a> {
    x: &'a [Vec<u8>],
    y: &'a [bool],
    edges: &'a [Vec<f32>],
    p: &'a ForestParams,
    mtry: usize,
    nf: usize,
    rng: Rng,
    nodes: Vec<Node>,
    imp: Vec<f64>,
}

impl Builder<'_> {
    fn grow(&mut self, idx: Vec<u32>, depth: usize) -> u32 {
        let id = self.nodes.len() as u32;
        let n = idx.len() as f64;
        let pos = idx.iter().filter(|&&i| self.y[i as usize]).count() as f64;
        let prob = ((pos + 1.0) / (n + 2.0)) as f32; // Laplace-smoothed leaf probability
        self.nodes.push(Node::Leaf { p: prob });
        if depth >= self.p.max_depth || idx.len() < 2 * self.p.min_leaf || pos == 0.0 || pos == n {
            return id;
        }
        let gini = |p: f64, n: f64| if n > 0.0 { 2.0 * (p / n) * (1.0 - p / n) } else { 0.0 };
        let parent = gini(pos, n);
        let mut best: Option<(usize, usize, f64)> = None; // feature, bin, gain
        for _ in 0..self.mtry {
            let f = self.rng.below(self.nf);
            let nb = self.edges[f].len() + 1;
            if nb < 2 {
                continue;
            }
            let mut cnt = vec![0f64; nb];
            let mut cp = vec![0f64; nb];
            for &i in &idx {
                let bin = self.x[i as usize][f] as usize;
                cnt[bin] += 1.0;
                if self.y[i as usize] {
                    cp[bin] += 1.0;
                }
            }
            let (mut ln, mut lp) = (0.0, 0.0);
            for bin in 0..nb - 1 {
                ln += cnt[bin];
                lp += cp[bin];
                let (rn, rp) = (n - ln, pos - lp);
                if ln < self.p.min_leaf as f64 || rn < self.p.min_leaf as f64 {
                    continue;
                }
                let gain = parent - (ln / n) * gini(lp, ln) - (rn / n) * gini(rp, rn);
                if best.map(|b| gain > b.2).unwrap_or(gain > 1e-7) {
                    best = Some((f, bin, gain));
                }
            }
        }
        let Some((f, bin, gain)) = best else { return id };
        self.imp[f] += gain * n;
        let (li, ri): (Vec<u32>, Vec<u32>) = idx.into_iter().partition(|&i| (self.x[i as usize][f] as usize) <= bin);
        let l = self.grow(li, depth + 1);
        let r = self.grow(ri, depth + 1);
        self.nodes[id as usize] = Node::Split { f: f as u16, t: self.edges[f][bin], l, r };
        id
    }
}

// ───────────────────────────── metrics ─────────────────────────────

/// Area under the ROC curve (0.5 = coin flip).
pub fn auc(scores: &[f64], y: &[bool]) -> f64 {
    let mut v: Vec<(f64, bool)> = scores.iter().copied().zip(y.iter().copied()).collect();
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let (mut rank_sum, mut npos) = (0.0, 0.0);
    let mut i = 0;
    while i < v.len() {
        let mut j = i;
        while j + 1 < v.len() && v[j + 1].0 == v[i].0 {
            j += 1;
        }
        let avg_rank = (i + j) as f64 / 2.0 + 1.0;
        for k in i..=j {
            if v[k].1 {
                rank_sum += avg_rank;
                npos += 1.0;
            }
        }
        i = j + 1;
    }
    let nneg = v.len() as f64 - npos;
    if npos == 0.0 || nneg == 0.0 {
        return 0.5;
    }
    (rank_sum - npos * (npos + 1.0) / 2.0) / (npos * nneg)
}

// ───────────────────────────── model file ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SideReport {
    pub test_samples: usize,
    pub base_rate: f64,
    pub auc: f64,
    /// Hit rate of the 10% of test bars the model liked most.
    pub top_decile_hit_rate: f64,
    pub top_decile_avg_r: f64,
    pub all_avg_r: f64,
}

/// One walk-forward test period.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FoldReport {
    pub test_from: i64,
    pub test_to: i64,
    pub train_samples: usize,
    pub test_samples: usize,
    pub long_auc: f64,
    pub short_auc: f64,
    /// Avg R per trade out-of-sample: rule breakouts alone, the model's top 10% longs, rules filtered by the model.
    pub rules_long_r: f64,
    pub ml_top_long_r: f64,
    pub rules_ml_long_r: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrainReport {
    pub trained_at: i64,
    pub symbols: usize,
    pub samples: usize,
    pub train_samples: usize,
    pub test_samples: usize,
    pub test_from: i64,
    pub test_to: i64,
    pub long: SideReport,
    pub short: SideReport,
    /// (feature, importance) sorted, for the long model.
    pub top_features: Vec<(String, f64)>,
    pub backtest: Vec<crate::backtest::StrategyResult>,
    pub notes: Vec<String>,
    /// Walk-forward periods, oldest first (the last one is the period above).
    #[serde(default)]
    pub folds: Vec<FoldReport>,
}

impl TrainReport {
    /// Out-of-sample AUC (long, short) averaged over every walk-forward period.
    pub fn mean_auc(&self) -> (f64, f64) {
        if self.folds.is_empty() {
            return (self.long.auc, self.short.auc);
        }
        let n = self.folds.len() as f64;
        (self.folds.iter().map(|f| f.long_auc).sum::<f64>() / n, self.folds.iter().map(|f| f.short_auc).sum::<f64>() / n)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    pub version: u32,
    pub features: Vec<String>,
    pub horizon: usize,
    pub target_atr: f64,
    pub stop_atr: f64,
    pub long: Forest,
    pub short: Forest,
    pub report: TrainReport,
}

impl Model {
    pub fn path() -> Option<PathBuf> {
        crate::config::Config::data_dir().map(|d| d.join("models").join("daily.json"))
    }
    pub fn load() -> Option<Model> {
        let p = Self::path()?;
        let m: Model = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
        (m.features.len() == FEATURES.len()).then_some(m)
    }
    pub fn save(&self) -> Result<PathBuf> {
        let p = Self::path().context("no home directory")?;
        std::fs::create_dir_all(p.parent().unwrap())?;
        let bytes = serde_json::to_vec(self)?;
        // Keep every trained model, so any past model can be reloaded and compared.
        let hist = p.parent().unwrap().join("history");
        std::fs::create_dir_all(&hist)?;
        let name = format!("daily-{}.json", chrono::DateTime::from_timestamp(self.report.trained_at, 0).map(|d| d.format("%Y%m%d-%H%M%S").to_string()).unwrap_or_else(|| self.report.trained_at.to_string()));
        std::fs::write(hist.join(&name), &bytes)?;
        crate::store::record("model_trained", "", "", &serde_json::json!({ "file": format!("models/history/{name}"), "version": self.version, "report": &self.report }));
        std::fs::write(&p, &bytes)?;
        Ok(p)
    }
    /// (P(long 2:1 works), P(short 2:1 works)) for the last bar.
    pub fn predict_last(&self, bars: &[Bar], mkt: &Market) -> Option<(f64, f64)> {
        let f = Frame::new(bars, mkt);
        let x = f.row(bars.len() - 1)?;
        Some((self.long.predict(&x), self.short.predict(&x)))
    }
    pub fn age_days(&self) -> f64 {
        (chrono::Utc::now().timestamp() - self.report.trained_at) as f64 / 86_400.0
    }
}

/// One labelled example.
pub struct Sample {
    pub sym: u32,
    pub t: i64,
    pub x: Vec<f32>,
    pub y_long: bool,
    pub y_short: bool,
    pub r_long: f64,
    pub r_short: f64,
    pub rule_long: bool,
    pub rule_short: bool,
}

pub fn samples_for(sym: u32, bars: &[Bar], mkt: &Market) -> Vec<Sample> {
    let f = Frame::new(bars, mkt);
    let mut out = vec![];
    for i in WARMUP..bars.len() {
        let (Some(x), Some((yl, rl)), Some((ys, rs))) = (f.row(i), f.outcome(i, true), f.outcome(i, false)) else { continue };
        out.push(Sample {
            sym,
            t: f.time(i),
            x,
            y_long: yl,
            y_short: ys,
            r_long: rl,
            r_short: rs,
            rule_long: f.rule_breakout(i),
            rule_short: f.rule_breakdown(i),
        });
    }
    out
}

fn side_report(p: &[f64], y: &[bool], r: &[f64]) -> SideReport {
    let n = p.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|a, b| p[*b].partial_cmp(&p[*a]).unwrap());
    let top = &order[..(n / 10).max(1).min(n)];
    let mean = |v: &mut dyn Iterator<Item = f64>| {
        let (s, c) = v.fold((0.0, 0.0), |(s, c), x| (s + x, c + 1.0));
        if c > 0.0 { s / c } else { 0.0 }
    };
    SideReport {
        test_samples: n,
        base_rate: mean(&mut y.iter().map(|b| if *b { 1.0 } else { 0.0 })),
        auc: auc(p, y),
        top_decile_hit_rate: mean(&mut top.iter().map(|i| if y[*i] { 1.0 } else { 0.0 })),
        top_decile_avg_r: mean(&mut top.iter().map(|i| r[*i])),
        all_avg_r: mean(&mut r.iter().copied()),
    }
}

struct Fold {
    report: FoldReport,
    long: SideReport,
    short: SideReport,
    backtest: Vec<crate::backtest::StrategyResult>,
}

/// Train on samples before the `lo` time quantile (minus an embargo), test on [lo, hi).
fn fold(data: &[Sample], times: &[i64], lo: f64, hi: f64, fp: &ForestParams) -> Fold {
    let q = |f: f64| times[((times.len() as f64 * f) as usize).min(times.len() - 1)];
    let cutoff = q(lo);
    let end = if hi >= 1.0 { i64::MAX } else { q(hi) };
    // Embargo: drop training bars whose 10-bar label window reaches into the test period.
    let embargo = cutoff - (HORIZON as i64 + 5) * 86_400 * 7 / 5;
    let train_idx: Vec<usize> = (0..data.len()).filter(|&i| data[i].t < embargo).collect();
    let test_idx: Vec<usize> = (0..data.len()).filter(|&i| data[i].t >= cutoff && data[i].t < end).collect();
    let xs = |ix: &[usize]| ix.iter().map(|&i| data[i].x.clone()).collect::<Vec<_>>();
    let (xtr, xte) = (xs(&train_idx), xs(&test_idx));
    // Cut-offs come from out-of-bag predictions on the training rows (every k-th, at most
    // ~20,000): in-sample predictions of a forest are inflated, which set the top-10% / top-30%
    // cut-offs too high.
    let step = (xtr.len() / 20_000).max(1);
    let rows: Vec<usize> = (0..xtr.len()).step_by(step).collect();
    let (eval_l, oob_l) = Forest::fit_oob(&xtr, &train_idx.iter().map(|&i| data[i].y_long).collect::<Vec<_>>(), fp, &rows);
    let (eval_s, oob_s) = Forest::fit_oob(&xtr, &train_idx.iter().map(|&i| data[i].y_short).collect::<Vec<_>>(), fp, &rows);
    let pl: Vec<f64> = xte.iter().map(|x| eval_l.predict(x)).collect();
    let ps: Vec<f64> = xte.iter().map(|x| eval_s.predict(x)).collect();
    let g = |f: &dyn Fn(&Sample) -> f64| test_idx.iter().map(|&i| f(&data[i])).collect::<Vec<f64>>();
    let yte_l: Vec<bool> = test_idx.iter().map(|&i| data[i].y_long).collect();
    let yte_s: Vec<bool> = test_idx.iter().map(|&i| data[i].y_short).collect();
    let long = side_report(&pl, &yte_l, &g(&|s| s.r_long));
    let short = side_report(&ps, &yte_s, &g(&|s| s.r_short));
    let test: Vec<&Sample> = test_idx.iter().map(|&i| &data[i]).collect();
    let train_pl: Vec<f64> = oob_l.into_iter().flatten().collect();
    let train_ps: Vec<f64> = oob_s.into_iter().flatten().collect();
    let thr = crate::backtest::Thresholds::from_train(&train_pl, &train_ps);
    let backtest = crate::backtest::compare(&test, &pl, &ps, &thr);
    let r_of = |name: &str| backtest.iter().find(|b| b.name == name && b.side == "long").map(|b| b.avg_r).unwrap_or(0.0);
    let last_t = test_idx.iter().map(|&i| data[i].t).max().unwrap_or(cutoff);
    Fold {
        report: FoldReport {
            test_from: cutoff,
            test_to: last_t,
            train_samples: train_idx.len(),
            test_samples: test_idx.len(),
            long_auc: long.auc,
            short_auc: short.auc,
            rules_long_r: r_of("Rules: breakout"),
            ml_top_long_r: r_of("ML: top 10% long"),
            rules_ml_long_r: r_of("Rules + ML filter"),
        },
        long,
        short,
        backtest,
    }
}

/// Walk-forward over three test periods, backtest the latest, then refit on all data.
pub fn train(data: Vec<Sample>, symbols: usize, fp: &ForestParams) -> Result<Model> {
    if data.len() < 2000 {
        bail!("only {} labelled bars: need at least 2,000 (add symbols or history)", data.len());
    }
    let mut times: Vec<i64> = data.iter().map(|s| s.t).collect();
    times.sort_unstable();
    // Three test periods: 25–50%, 50–75% and 75–100% of the timeline (~a year each on 5 years
    // of bars, after the 200-bar warm-up). Each trains only on what came before it.
    let mut folds: Vec<Fold> = [(0.25, 0.5), (0.5, 0.75), (0.75, 1.0)].iter().map(|&(lo, hi)| fold(&data, &times, lo, hi, fp)).collect();
    let latest = folds.pop().unwrap();
    let mut fold_reports: Vec<FoldReport> = folds.into_iter().map(|f| f.report).collect();
    fold_reports.push(latest.report.clone());

    // Deployed model: refit on everything.
    let xall: Vec<Vec<f32>> = data.iter().map(|s| s.x.clone()).collect();
    let fl = Forest::fit(&xall, &data.iter().map(|s| s.y_long).collect::<Vec<_>>(), fp);
    let fs = Forest::fit(&xall, &data.iter().map(|s| s.y_short).collect::<Vec<_>>(), fp);
    let mut top: Vec<(String, f64)> = FEATURES.iter().map(|s| s.to_string()).zip(fl.importance.iter().copied()).collect();
    top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

    let mut report = TrainReport {
        trained_at: chrono::Utc::now().timestamp(),
        symbols,
        samples: data.len(),
        train_samples: latest.report.train_samples,
        test_samples: latest.report.test_samples,
        test_from: latest.report.test_from,
        test_to: latest.report.test_to,
        long: latest.long,
        short: latest.short,
        top_features: top,
        backtest: latest.backtest,
        notes: vec![],
        folds: fold_reports,
    };
    let (al, as_) = report.mean_auc();
    let mut notes = vec![];
    if al < 0.53 {
        notes.push(format!("Long model AUC averages {al:.3} over {} test years: close to a coin flip, so its votes are weak.", report.folds.len()));
    }
    if as_ < 0.53 {
        notes.push(format!("Short model AUC averages {as_:.3} over {} test years: close to a coin flip, so its votes are weak.", report.folds.len()));
    }
    let beat = report.folds.iter().filter(|f| f.ml_top_long_r > f.rules_long_r).count();
    notes.push(format!(
        "The model's top 10% longs beat plain rule breakouts in {beat} of {} test years.",
        report.folds.len()
    ));
    notes.push("Backtest is out-of-sample (the model never saw these bars), daily bars, 0.05% cost per side, no slippage model beyond that.".into());
    report.notes = notes;

    Ok(Model {
        version: 2,
        features: FEATURES.iter().map(|s| s.to_string()).collect(),
        horizon: HORIZON,
        target_atr: TARGET_ATR,
        stop_atr: STOP_ATR,
        long: fl,
        short: fs,
        report,
    })
}

/// Fetch history for `tickers` (5 years, daily) and train. `progress` gets (done, total).
pub async fn train_from_market(
    http: &reqwest::Client,
    tickers: &[String],
    fp: &ForestParams,
    progress: impl Fn(usize, usize) + Send + Sync + 'static,
) -> Result<Model> {
    use std::sync::Arc;
    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let progress = Arc::new(progress);
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let total = tickers.len();
    let mut set = tokio::task::JoinSet::new();
    for (k, t) in tickers.iter().enumerate() {
        let (h, t, sem, progress, done) = (http.clone(), t.clone(), sem.clone(), progress.clone(), done.clone());
        set.spawn(async move {
            let _permit = sem.acquire_owned().await;
            let r = crate::bars::fetch_range(&h, &t, "1d", "5y").await;
            let d = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            progress(d, total);
            (k as u32, r)
        });
    }
    let spy = crate::bars::fetch_range(http, MARKET, "1d", "5y").await.context("could not download SPY (market regime)")?;
    let mut series = vec![];
    while let Some(Ok((k, r))) = set.join_next().await {
        if let Ok(b) = r {
            series.push((k, b));
        }
    }
    // Download order is random; sort so the same data always trains the same model.
    series.sort_by_key(|(k, _)| *k);
    let n = series.len();
    let fp = fp.clone();
    tokio::task::spawn_blocking(move || {
        let mkt = Market::new(&spy);
        if mkt.is_empty() {
            bail!("not enough SPY history for market-regime features");
        }
        let data: Vec<Sample> = series.iter().flat_map(|(k, b)| samples_for(*k, b, &mkt)).collect();
        train(data, n, &fp)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forest_learns_a_simple_rule() {
        let mut rng = Rng(42);
        let x: Vec<Vec<f32>> = (0..4000).map(|_| (0..4).map(|_| (rng.below(1000) as f32) / 1000.0).collect()).collect();
        let y: Vec<bool> = x.iter().map(|r| r[1] > 0.6).collect();
        let f = Forest::fit(&x, &y, &ForestParams { trees: 20, ..Default::default() });
        let p: Vec<f64> = x.iter().map(|r| f.predict(r)).collect();
        assert!(auc(&p, &y) > 0.95);
        assert!(f.importance[1] > 0.5);
    }
    #[test]
    fn out_of_bag_scores_are_honest() {
        // A weak signal (like the real one): out-of-bag scores of training rows rank like
        // unseen rows, so a top-10% cut-off from them picks about 10% of new data; cut-offs
        // from in-sample scores are set by an inflated distribution.
        let mut rng = Rng(7);
        let mut gen = |n: usize| {
            let x: Vec<Vec<f32>> = (0..n).map(|_| (0..4).map(|_| (rng.below(1000) as f32) / 1000.0).collect()).collect();
            let y: Vec<bool> = x.iter().map(|r| (rng.below(1000) as f32) / 1000.0 < 0.35 + 0.3 * r[1]).collect();
            (x, y)
        };
        let (x, y) = gen(4000);
        let (xt, yt) = gen(4000);
        let rows: Vec<usize> = (0..x.len()).collect();
        let (f, oob) = Forest::fit_oob(&x, &y, &ForestParams::default(), &rows);
        let ins: Vec<f64> = x.iter().map(|r| f.predict(r)).collect();
        let (oy, op): (Vec<bool>, Vec<f64>) = oob.iter().zip(&y).filter_map(|(p, y)| p.map(|p| (*y, p))).unzip();
        assert!(op.len() > 3900, "nearly every row is out of bag for some tree");
        let test: Vec<f64> = xt.iter().map(|r| f.predict(r)).collect();
        let (a_in, a_oob, a_test) = (auc(&ins, &y), auc(&op, &oy), auc(&test, &yt));
        assert!((a_oob - a_test).abs() < (a_in - a_test).abs(), "OOB skill {a_oob} is nearer the unseen {a_test} than in-sample {a_in}");
        let thr_oob = crate::backtest::Thresholds::from_train(&op, &op);
        let share = |c: f64| test.iter().filter(|p| **p >= c).count() as f64 / test.len() as f64;
        assert!((share(thr_oob.long_top10) - 0.10).abs() < 0.04, "OOB cut-off picks {:.3} of unseen rows", share(thr_oob.long_top10));
        assert!((share(thr_oob.long_top30) - 0.30).abs() < 0.06);
        assert!(Forest::fit_oob(&x, &y, &ForestParams { trees: 2, ..Default::default() }, &[]).1.is_empty());
    }

    #[test]
    fn feature_names_resolve() {
        assert_eq!(feature("atr_pct"), 14); // backtest.rs reads cost from this slot
        assert_eq!(feature("rel_strength_60d_pct"), FEATURES.len() - 1);
    }
    #[test]
    fn spy_regime_has_no_look_ahead() {
        use chrono::TimeZone;
        let us = crate::market::Market::Us;
        let asx = crate::market::Market::Asx;
        let ny = |y, m, d| us.tz().with_ymd_and_hms(y, m, d, 9, 30, 0).single().unwrap().timestamp();
        // SPY daily bars (stamped 9:30 ET) on every US trading day from mid-2025.
        let mut spy = vec![];
        let mut d = chrono::NaiveDate::from_ymd_opt(2025, 6, 2).unwrap();
        let mut p = 500.0;
        while d <= chrono::NaiveDate::from_ymd_opt(2026, 12, 18).unwrap() {
            if us.trading_day(d) {
                p *= 1.001;
                let t = us.tz().from_local_datetime(&d.and_hms_opt(9, 30, 0).unwrap()).single().unwrap().timestamp();
                spy.push(Bar { t, o: p, h: p + 1.0, l: p - 1.0, c: p, v: 1.0 });
            }
            d = d.succ_opt().unwrap();
        }
        let m = Market::new(&spy);
        let idx_of = |t: i64| m.rows.iter().position(|r| std::ptr::eq(&r.1, m.at(t).unwrap())).unwrap();
        // A US bar on Thu 17 Dec 2026 sees Wed 16 Dec's SPY close, not its own day's.
        let us_bar = ny(2026, 12, 17);
        assert_eq!(bar_market(us_bar), us);
        let k = idx_of(us_bar);
        assert!(m.rows[k].0 < session_close(us, us_bar));
        assert_eq!(m.rows[k].0, session_close(us, ny(2026, 12, 16)));
        // An ASX bar for Fri 18 Dec (10:00 Sydney, closing 16:00 Sydney = 00:00 ET on the 18th)
        // sees Thu 17 Dec's New York close (16:00 ET on the 17th), never a later one.
        let asx_bar = asx.tz().with_ymd_and_hms(2026, 12, 18, 10, 0, 0).single().unwrap().timestamp();
        assert_eq!(bar_market(asx_bar), asx);
        let k = idx_of(asx_bar);
        assert!(m.rows[k].0 < session_close(asx, asx_bar));
        assert_eq!(m.rows[k].0, session_close(us, ny(2026, 12, 17)));
        // A Monday ASX bar is no longer dropped for a missing "UTC day".
        let monday = asx.tz().with_ymd_and_hms(2026, 12, 14, 10, 0, 0).single().unwrap().timestamp();
        assert!(m.at(monday).is_some());
    }

    #[test]
    fn auc_basics() {
        assert!((auc(&[0.1, 0.2, 0.8, 0.9], &[false, false, true, true]) - 1.0).abs() < 1e-9);
        assert!((auc(&[0.9, 0.8, 0.2, 0.1], &[false, false, true, true])).abs() < 1e-9);
    }
}
