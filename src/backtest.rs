//! Out-of-sample backtest: rule-based entries vs ML entries vs rules filtered by ML,
//! on bars the model never trained on. Results are in R (multiples of the risk per trade),
//! after a 0.05% cost per side.

use crate::ml::{feature, Sample, HORIZON, STOP_ATR};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StrategyResult {
    pub name: String,
    pub side: String,
    pub trades: usize,
    pub win_rate: f64,
    pub avg_r: f64,
    pub total_r: f64,
    pub profit_factor: f64,
    pub max_drawdown_r: f64,
    /// Cumulative R after each trade, in time order (for the equity chart).
    pub equity: Vec<f64>,
}

fn quantile(v: &[f64], q: f64) -> f64 {
    let mut s: Vec<f64> = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if s.is_empty() {
        return f64::INFINITY;
    }
    s[((s.len() - 1) as f64 * q) as usize]
}

/// Simulate taking every sample where `take` is true, one position per symbol at a time.
fn run(name: &str, side: &str, test: &[&Sample], take: &dyn Fn(usize) -> bool, long: bool) -> StrategyResult {
    // Process each symbol in time order so a position blocks the next HORIZON bars.
    let mut by_sym: HashMap<u32, Vec<usize>> = HashMap::new();
    for (k, s) in test.iter().enumerate() {
        by_sym.entry(s.sym).or_default().push(k);
    }
    let mut trades: Vec<(i64, f64)> = vec![];
    for (_, mut ks) in by_sym {
        ks.sort_by_key(|&k| test[k].t);
        let mut skip_until = 0usize;
        for (pos, &k) in ks.iter().enumerate() {
            if pos < skip_until || !take(k) {
                continue;
            }
            let s = test[k];
            let atr_pct = s.x[feature("atr_pct")] as f64;
            let cost_r = if atr_pct > 0.0 { 0.1 / (atr_pct * STOP_ATR) } else { 0.0 };
            let r = if long { s.r_long } else { s.r_short } - cost_r;
            trades.push((s.t, r));
            skip_until = pos + HORIZON;
        }
    }
    trades.sort_by_key(|t| t.0);
    let n = trades.len();
    let wins = trades.iter().filter(|t| t.1 > 0.0).count();
    let gross_win: f64 = trades.iter().filter(|t| t.1 > 0.0).map(|t| t.1).sum();
    let gross_loss: f64 = -trades.iter().filter(|t| t.1 < 0.0).map(|t| t.1).sum::<f64>();
    let (mut eq, mut peak, mut dd) = (0.0f64, 0.0f64, 0.0f64);
    let mut equity = Vec::with_capacity(n);
    for (_, r) in &trades {
        eq += r;
        peak = peak.max(eq);
        dd = dd.max(peak - eq);
        equity.push((eq * 100.0).round() / 100.0);
    }
    // Keep the equity curve small for the UI.
    if equity.len() > 400 {
        let step = equity.len() as f64 / 400.0;
        equity = (0..400).map(|k| equity[(k as f64 * step) as usize]).collect();
    }
    StrategyResult {
        name: name.into(),
        side: side.into(),
        trades: n,
        win_rate: if n > 0 { wins as f64 / n as f64 } else { 0.0 },
        avg_r: if n > 0 { eq / n as f64 } else { 0.0 },
        total_r: eq,
        profit_factor: if gross_loss > 0.0 { gross_win / gross_loss } else if gross_win > 0.0 { 99.0 } else { 0.0 },
        max_drawdown_r: dd,
        equity,
    }
}

/// Compare strategies on the out-of-sample test set. `pl`/`ps` are the model's long/short
/// probabilities for each test sample (same order as `test`).
pub fn compare(test: &[&Sample], pl: &[f64], ps: &[f64]) -> Vec<StrategyResult> {
    // Thresholds from the prediction distribution only (no labels): the model's top 10%,
    // and its top 30% as a filter on rule signals.
    let (l90, l70) = (quantile(pl, 0.90), quantile(pl, 0.70));
    let (s90, s70) = (quantile(ps, 0.90), quantile(ps, 0.70));
    let spy_trend = feature("mkt_dist_ema200_pct");
    let spy_up = |k: usize| test[k].x[spy_trend] > 0.0;
    vec![
        run("Every bar (baseline)", "long", test, &|_| true, true),
        run("Rules: breakout", "long", test, &|k| test[k].rule_long, true),
        run("Rules + SPY uptrend", "long", test, &|k| test[k].rule_long && spy_up(k), true),
        run("ML: top 10% long", "long", test, &|k| pl[k] >= l90, true),
        run("Rules + ML filter", "long", test, &|k| test[k].rule_long && pl[k] >= l70, true),
        run("Rules: breakdown", "short", test, &|k| test[k].rule_short, false),
        run("Rules + SPY downtrend", "short", test, &|k| test[k].rule_short && !spy_up(k), false),
        run("ML: top 10% short", "short", test, &|k| ps[k] >= s90, false),
        run("Rules + ML filter", "short", test, &|k| test[k].rule_short && ps[k] >= s70, false),
    ]
}
