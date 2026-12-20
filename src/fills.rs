//! The fill model shared by the backtests (Quant Lab `walk`, the Algo's `sim_symbol` and the
//! Day Trader's `simulate`), so none of them assumes perfect fills.
//!
//! * A stop is a market order once touched: it fills `stop_slip` worse than the stop price
//!   (or worse than the open when the bar gaps through it), where
//!   `stop_slip = max(min_slip_ticks × tick, stop_slip_atr × ATR(5m))`.
//! * Commission is IBKR's fixed US rate: $0.005 a share, at least $1 an order. In a backtest
//!   measured in R there is no share count, so the minimum is spread over the shares a
//!   `notional`-dollar position would buy. ASX trades carry no per-share charge here: their
//!   brokerage is already inside the market's cost per side ([`crate::market::Market::cost`]).
//! * The market's cost per side (spread and slippage, in basis points) still applies on top.

use crate::market::Market;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FillModel {
    /// Stop slippage as a share of the 5-minute ATR.
    pub stop_slip_atr: f64,
    /// Smallest stop slippage, in ticks.
    pub min_slip_ticks: f64,
    /// Commission per share (US).
    pub per_share: f64,
    /// Smallest commission per order (US).
    pub min_per_order: f64,
    /// Position value assumed when spreading the per-order minimum over shares.
    pub notional: f64,
}

impl Default for FillModel {
    fn default() -> Self {
        Self { stop_slip_atr: 0.05, min_slip_ticks: 1.0, per_share: 0.005, min_per_order: 1.0, notional: 10_000.0 }
    }
}

impl FillModel {
    /// Perfect fills and no commission (for replays that only need the position state).
    pub fn frictionless() -> Self {
        Self { stop_slip_atr: 0.0, min_slip_ticks: 0.0, per_share: 0.0, min_per_order: 0.0, notional: 10_000.0 }
    }

    /// Slippage on a stop fill, in price.
    pub fn stop_slip(&self, tick: f64, atr5: f64) -> f64 {
        let a = if atr5.is_finite() && atr5 > 0.0 { atr5 } else { 0.0 };
        (self.min_slip_ticks * tick).max(self.stop_slip_atr * a)
    }

    /// Where a stop fills on a bar that opened at `open`: at the stop, or at the open when the
    /// bar gapped through it, then `slip` worse.
    pub fn stop_fill(&self, long: bool, stop: f64, open: f64, slip: f64) -> f64 {
        if long { open.min(stop) - slip } else { open.max(stop) + slip }
    }

    /// Commission per share for one order at `price` in market `mk`.
    pub fn commission_per_share(&self, mk: Market, price: f64) -> f64 {
        if mk != Market::Us || price <= 0.0 || self.per_share <= 0.0 && self.min_per_order <= 0.0 {
            return 0.0;
        }
        let shares = (self.notional / price).floor().max(1.0);
        (self.per_share * shares).max(self.min_per_order) / shares
    }

    /// Commission for one order, as a fraction of the price.
    pub fn commission_frac(&self, mk: Market, price: f64) -> f64 {
        if price > 0.0 { self.commission_per_share(mk, price) / price } else { 0.0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_slippage_is_at_least_a_tick() {
        let f = FillModel::default();
        assert!((f.stop_slip(0.01, 0.10) - 0.01).abs() < 1e-12);
        assert!((f.stop_slip(0.01, 1.00) - 0.05).abs() < 1e-12);
        assert!((f.stop_slip(0.01, f64::NAN) - 0.01).abs() < 1e-12);
        // Long stop at 99: a gap open at 98 fills under the open.
        assert!((f.stop_fill(true, 99.0, 98.0, 0.05) - 97.95).abs() < 1e-12);
        assert!((f.stop_fill(true, 99.0, 100.0, 0.05) - 98.95).abs() < 1e-12);
        assert!((f.stop_fill(false, 101.0, 100.0, 0.05) - 101.05).abs() < 1e-12);
    }

    #[test]
    fn ibkr_fixed_commission_with_minimum() {
        let f = FillModel::default();
        // $100 stock: 100 shares for $10,000 → $0.50, raised to the $1 minimum = 1¢ a share.
        assert!((f.commission_per_share(Market::Us, 100.0) - 0.01).abs() < 1e-12);
        // $10 stock: 1,000 shares → $5.00 = 0.5¢ a share.
        assert!((f.commission_per_share(Market::Us, 10.0) - 0.005).abs() < 1e-12);
        assert_eq!(f.commission_per_share(Market::Asx, 10.0), 0.0);
        assert_eq!(FillModel::frictionless().commission_per_share(Market::Us, 10.0), 0.0);
    }
}
