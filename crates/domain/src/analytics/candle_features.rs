//! Causal features of an hourly candle, for the viability classifier.
//!
//! A row describes the market at the **close** of one hourly candle and reads nothing later: it
//! is built from that candle and the ones before it. That is what lets a model trained on rows
//! trade live, where only the past exists. The tests pin it: a row is the same whatever follows it.
//!
//! There are 18 features, one per idea, sized for a small sample (a handful of weeks of hourly
//! candles) where more columns would only find noise:
//!
//! | Group | Features |
//! |---|---|
//! | Returns, in ATR | `ret_1`, `ret_6`, `ret_24`, `ret_72` |
//! | Position in range, 0 to 1 | `range_pos_24`, `range_pos_168` |
//! | Distance to averages, in ATR | `ema_dist_24`, `ema_dist_168` |
//! | The candle | `clv`, `body_atr`, `range_atr` |
//! | Volume | `volume_rel_24`, `vwap_dist_24` |
//! | Volatility | `atr_pct`, `atr_ratio` |
//! | Aggressor imbalance | `imbalance_1`, `imbalance_24` |
//! | Trade intensity | `trades_rel_24` |
//!
//! The imbalance is the real one, from the side of the aggressor of every print, which a bar of
//! open, high, low, close and volume cannot give. All arithmetic is fixed-point [`Decimal`].

use std::collections::VecDeque;

use rust_decimal::Decimal;

use super::indicators::{AtrRatio, BarInput, WilderAtr};
use crate::error::DomainError;
use crate::trade::{Side, Trade};

/// One hour in milliseconds.
pub const HOUR_MS: i64 = 3_600_000;

/// Number of features in a row.
pub const FEATURE_COUNT: usize = 18;

/// Feature names, in the order of [`FeatureRow::values`].
pub const FEATURE_NAMES: [&str; FEATURE_COUNT] = [
    "ret_1",
    "ret_6",
    "ret_24",
    "ret_72",
    "range_pos_24",
    "range_pos_168",
    "ema_dist_24",
    "ema_dist_168",
    "clv",
    "body_atr",
    "range_atr",
    "volume_rel_24",
    "vwap_dist_24",
    "atr_pct",
    "atr_ratio",
    "imbalance_1",
    "imbalance_24",
    "trades_rel_24",
];

/// Candles of history a row needs: the longest lookback (168 h).
pub const WARM_UP_BARS: usize = 168;

const ATR_PERIOD: usize = 14;
const ATR_RATIO_WINDOW: usize = 72;

/// A closed hourly candle, with the split of its volume by aggressor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourlyBar {
    /// Start of the hour (Unix ms, a multiple of [`HOUR_MS`]).
    pub start_ms: i64,
    /// First trade price.
    pub open: Decimal,
    /// Highest trade price.
    pub high: Decimal,
    /// Lowest trade price.
    pub low: Decimal,
    /// Last trade price.
    pub close: Decimal,
    /// Base quantity traded.
    pub volume: Decimal,
    /// Base quantity of buyer-initiated prints.
    pub buy_volume: Decimal,
    /// Base quantity of seller-initiated prints.
    pub sell_volume: Decimal,
    /// Number of prints.
    pub trades: u64,
}

impl HourlyBar {
    /// The close of the candle: the instant a decision on it is taken.
    pub fn end_ms(&self) -> i64 {
        self.start_ms + HOUR_MS
    }
}

/// Builds hourly candles from a stream of trades.
#[derive(Debug, Clone, Default)]
pub struct HourlyBarBuilder {
    current: Option<HourlyBar>,
}

impl HourlyBarBuilder {
    /// An empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a trade; returns the candle that this trade's arrival closes, if any. A trade that
    /// is earlier than the open candle is absorbed into it. An hour with no trades yields no
    /// candle.
    pub fn push_trade(&mut self, trade: &Trade) -> Option<HourlyBar> {
        let start_ms = trade.timestamp.div_euclid(HOUR_MS) * HOUR_MS;
        let (buy, sell) = match trade.side {
            Side::Buy => (trade.quantity, Decimal::ZERO),
            Side::Sell => (Decimal::ZERO, trade.quantity),
        };
        match self.current.as_mut() {
            Some(bar) if start_ms <= bar.start_ms => {
                bar.high = bar.high.max(trade.price);
                bar.low = bar.low.min(trade.price);
                bar.close = trade.price;
                bar.volume += trade.quantity;
                bar.buy_volume += buy;
                bar.sell_volume += sell;
                bar.trades += 1;
                None
            }
            _ => {
                let closed = self.current.take();
                self.current = Some(HourlyBar {
                    start_ms,
                    open: trade.price,
                    high: trade.price,
                    low: trade.price,
                    close: trade.price,
                    volume: trade.quantity,
                    buy_volume: buy,
                    sell_volume: sell,
                    trades: 1,
                });
                closed
            }
        }
    }

    /// Discards the candle in formation.
    pub fn reset(&mut self) {
        self.current = None;
    }
}

/// The features of one candle, at its close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRow {
    /// The instant of the decision: the close of the candle (Unix ms).
    pub decision_ms: i64,
    /// Close of the candle.
    pub close: Decimal,
    /// Wilder ATR at the close, in price units: the unit of the preset barriers.
    pub atr: Decimal,
    /// The features, in the order of [`FEATURE_NAMES`].
    pub values: [Decimal; FEATURE_COUNT],
}

/// An exponential average seeded with the simple mean of its first `period` closes.
#[derive(Debug, Clone)]
struct Ema {
    period: usize,
    seed_sum: Decimal,
    seen: usize,
    value: Option<Decimal>,
}

impl Ema {
    fn new(period: usize) -> Self {
        Self {
            period,
            seed_sum: Decimal::ZERO,
            seen: 0,
            value: None,
        }
    }

    fn update(&mut self, x: Decimal) -> Option<Decimal> {
        let n = Decimal::from(self.period);
        match self.value {
            Some(prev) => {
                let alpha = Decimal::TWO / (n + Decimal::ONE);
                self.value = Some(prev + alpha * (x - prev));
            }
            None => {
                self.seed_sum += x;
                self.seen += 1;
                if self.seen == self.period {
                    self.value = Some(self.seed_sum / n);
                }
            }
        }
        self.value
    }
}

/// Streams closed hourly candles into [`FeatureRow`]s.
#[derive(Debug, Clone)]
pub struct FeatureEngine {
    bars: VecDeque<HourlyBar>,
    atr: WilderAtr,
    atr_ratio: AtrRatio,
    ema_24: Ema,
    ema_168: Ema,
}

impl FeatureEngine {
    /// A fresh engine.
    pub fn new() -> Result<Self, DomainError> {
        Ok(Self {
            bars: VecDeque::with_capacity(WARM_UP_BARS + 1),
            atr: WilderAtr::new(ATR_PERIOD)?,
            atr_ratio: AtrRatio::new(ATR_RATIO_WINDOW)?,
            ema_24: Ema::new(24),
            ema_168: Ema::new(168),
        })
    }

    /// Feeds one closed candle, in time order. Returns its row once [`WARM_UP_BARS`] candles
    /// have been seen and the market has moved (a positive ATR).
    pub fn push_bar(&mut self, bar: HourlyBar) -> Option<FeatureRow> {
        let atr = self.atr.update(&BarInput {
            high: bar.high,
            low: bar.low,
            close: bar.close,
            volume: bar.volume,
        });
        let atr_ratio = atr.and_then(|atr| self.atr_ratio.update(atr));
        let ema_24 = self.ema_24.update(bar.close);
        let ema_168 = self.ema_168.update(bar.close);
        self.bars.push_back(bar);
        if self.bars.len() > WARM_UP_BARS {
            self.bars.pop_front();
        }
        if self.bars.len() < WARM_UP_BARS {
            return None;
        }
        let (atr, atr_ratio, ema_24, ema_168) = (atr?, atr_ratio?, ema_24?, ema_168?);
        if atr <= Decimal::ZERO {
            return None;
        }
        let last = self.bars.back()?;
        let close = last.close;

        let ret = |hours: usize| -> Option<Decimal> {
            let past = self.bars.get(self.bars.len().checked_sub(1 + hours)?)?;
            Some((close - past.close) / atr)
        };
        let range_pos = |hours: usize| -> Option<Decimal> {
            let window = self.bars.iter().rev().take(hours);
            let high = window.clone().map(|b| b.high).max()?;
            let low = window.map(|b| b.low).min()?;
            Some(if high > low {
                (close - low) / (high - low)
            } else {
                Decimal::new(5, 1)
            })
        };
        let span = last.high - last.low;
        let clv = if span > Decimal::ZERO {
            ((close - last.low) - (last.high - close)) / span
        } else {
            Decimal::ZERO
        };

        // The medians look at the 24 candles before this one.
        let previous = |value: fn(&HourlyBar) -> Decimal| -> Vec<Decimal> {
            self.bars.iter().rev().skip(1).take(24).map(value).collect()
        };
        let relative = |now: Decimal, history: Vec<Decimal>| -> Decimal {
            let median = median(history);
            if median > Decimal::ZERO {
                now / median
            } else {
                Decimal::ONE
            }
        };
        let volume_rel = relative(last.volume, previous(|b| b.volume));
        let trades_rel = relative(
            Decimal::from(last.trades),
            previous(|b| Decimal::from(b.trades)),
        );

        let last_24 = || self.bars.iter().rev().take(24);
        let (vwap_value, vwap_volume) = last_24().fold((Decimal::ZERO, Decimal::ZERO), |acc, b| {
            let typical = (b.high + b.low + b.close) / Decimal::from(3);
            (acc.0 + typical * b.volume, acc.1 + b.volume)
        });
        let vwap_dist = if vwap_volume > Decimal::ZERO {
            (close - vwap_value / vwap_volume) / atr
        } else {
            Decimal::ZERO
        };
        let imbalance = |bars: &mut dyn Iterator<Item = &HourlyBar>| -> Decimal {
            let (buy, sell) = bars.fold((Decimal::ZERO, Decimal::ZERO), |acc, b| {
                (acc.0 + b.buy_volume, acc.1 + b.sell_volume)
            });
            if buy + sell > Decimal::ZERO {
                (buy - sell) / (buy + sell)
            } else {
                Decimal::ZERO
            }
        };

        let values = [
            ret(1)?,
            ret(6)?,
            ret(24)?,
            ret(72)?,
            range_pos(24)?,
            range_pos(168)?,
            (close - ema_24) / atr,
            (close - ema_168) / atr,
            clv,
            (close - last.open) / atr,
            span / atr,
            volume_rel,
            vwap_dist,
            atr / close,
            atr_ratio,
            imbalance(&mut std::iter::once(last)),
            imbalance(&mut last_24()),
            trades_rel,
        ];
        Some(FeatureRow {
            decision_ms: last.end_ms(),
            close,
            atr,
            values,
        })
    }

    /// Clears all history.
    pub fn reset(&mut self) {
        self.bars.clear();
        self.atr.reset();
        self.atr_ratio.reset();
        self.ema_24 = Ema::new(24);
        self.ema_168 = Ema::new(168);
    }
}

/// The median of `values` (the mean of the two middle ones for an even count); zero when empty.
fn median(mut values: Vec<Decimal>) -> Decimal {
    if values.is_empty() {
        return Decimal::ZERO;
    }
    values.sort();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / Decimal::TWO
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// A deterministic wandering series of hourly bars.
    fn bars(count: usize, seed: u64) -> Vec<HourlyBar> {
        let mut state = seed;
        let mut next = move |modulus: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            i64::try_from((state >> 33) % modulus).unwrap_or(0)
        };
        let mut price = dec!(40000);
        (0..count)
            .map(|i| {
                let open = price;
                let close = open + Decimal::from(next(401) - 200);
                let high = open.max(close) + Decimal::from(next(80));
                let low = open.min(close) - Decimal::from(next(80));
                let buy = Decimal::from(10 + next(90));
                let sell = Decimal::from(10 + next(90));
                price = close;
                HourlyBar {
                    start_ms: 1_767_225_600_000 + i as i64 * HOUR_MS,
                    open,
                    high,
                    low,
                    close,
                    volume: buy + sell,
                    buy_volume: buy,
                    sell_volume: sell,
                    trades: 100 + next(400) as u64,
                }
            })
            .collect()
    }

    fn rows(series: &[HourlyBar]) -> Vec<Option<FeatureRow>> {
        let mut engine = FeatureEngine::new().unwrap();
        series.iter().cloned().map(|b| engine.push_bar(b)).collect()
    }

    #[test]
    fn there_is_no_row_before_the_warm_up() {
        let produced = rows(&bars(WARM_UP_BARS + 5, 1));
        assert!(produced[..WARM_UP_BARS - 1].iter().all(Option::is_none));
        assert!(produced[WARM_UP_BARS - 1..].iter().all(Option::is_some));
    }

    #[test]
    fn a_row_never_depends_on_what_follows_it() {
        let full = bars(WARM_UP_BARS + 60, 7);
        let reference = rows(&full);
        for cut in [WARM_UP_BARS, WARM_UP_BARS + 17, WARM_UP_BARS + 59] {
            // The future truncated.
            let truncated = rows(&full[..=cut]);
            assert_eq!(truncated[cut], reference[cut], "truncated at {cut}");
            // The future replaced by something else entirely.
            let mut altered = full.clone();
            for (k, bar) in altered.iter_mut().enumerate().skip(cut + 1) {
                bar.close += Decimal::from(5_000 + k as i64);
                bar.high += Decimal::from(9_000);
                bar.volume *= dec!(50);
                bar.buy_volume *= dec!(50);
            }
            let altered_rows = rows(&altered);
            assert_eq!(
                altered_rows[..=cut],
                reference[..=cut],
                "altered after {cut}"
            );
        }
    }

    #[test]
    fn the_candle_features_match_a_hand_computation() {
        let series = bars(WARM_UP_BARS, 3);
        let row = rows(&series).pop().flatten().unwrap();
        let last = series.last().unwrap();
        let value = |name: &str| row.values[FEATURE_NAMES.iter().position(|n| *n == name).unwrap()];

        let clv = ((last.close - last.low) - (last.high - last.close)) / (last.high - last.low);
        assert_eq!(value("clv"), clv);
        assert_eq!(value("body_atr"), (last.close - last.open) / row.atr);
        assert_eq!(value("range_atr"), (last.high - last.low) / row.atr);
        assert_eq!(
            value("imbalance_1"),
            (last.buy_volume - last.sell_volume) / last.volume
        );
        assert_eq!(value("atr_pct"), row.atr / last.close);
        let back_6 = &series[series.len() - 7];
        assert_eq!(value("ret_6"), (last.close - back_6.close) / row.atr);
        assert_eq!(row.decision_ms, last.end_ms());
        assert_eq!(row.close, last.close);
    }

    #[test]
    fn the_range_position_stays_between_zero_and_one() {
        for row in rows(&bars(WARM_UP_BARS + 200, 11)).into_iter().flatten() {
            for index in [4, 5] {
                assert!(
                    row.values[index] >= Decimal::ZERO && row.values[index] <= Decimal::ONE,
                    "{} = {}",
                    FEATURE_NAMES[index],
                    row.values[index]
                );
            }
            assert!(row.values[8] >= -Decimal::ONE && row.values[8] <= Decimal::ONE);
            assert!(row.values[15] >= -Decimal::ONE && row.values[15] <= Decimal::ONE);
        }
    }

    #[test]
    fn a_flat_market_yields_no_row() {
        let flat: Vec<HourlyBar> = (0..WARM_UP_BARS + 3)
            .map(|i| HourlyBar {
                start_ms: i as i64 * HOUR_MS,
                open: dec!(100),
                high: dec!(100),
                low: dec!(100),
                close: dec!(100),
                volume: dec!(1),
                buy_volume: dec!(1),
                sell_volume: Decimal::ZERO,
                trades: 1,
            })
            .collect();
        assert!(rows(&flat).iter().all(Option::is_none));
    }

    #[test]
    fn the_builder_cuts_candles_at_the_hour_and_splits_the_volume_by_aggressor() {
        let mut builder = HourlyBarBuilder::new();
        let t = |ts: i64, price: Decimal, side: Side| Trade::new(ts, price, dec!(2), side).unwrap();
        assert!(builder.push_trade(&t(10, dec!(100), Side::Buy)).is_none());
        assert!(builder
            .push_trade(&t(HOUR_MS - 1, dec!(103), Side::Sell))
            .is_none());
        assert!(builder
            .push_trade(&t(1_000, dec!(99), Side::Sell))
            .is_none()); // late: absorbed
        let closed = builder
            .push_trade(&t(HOUR_MS, dec!(104), Side::Buy))
            .unwrap();
        assert_eq!(closed.start_ms, 0);
        assert_eq!(closed.end_ms(), HOUR_MS);
        assert_eq!(closed.open, dec!(100));
        assert_eq!(closed.high, dec!(103));
        assert_eq!(closed.low, dec!(99));
        assert_eq!(closed.close, dec!(99));
        assert_eq!(closed.volume, dec!(6));
        assert_eq!(closed.buy_volume, dec!(2));
        assert_eq!(closed.sell_volume, dec!(4));
        assert_eq!(closed.trades, 3);
    }

    #[test]
    fn the_median_handles_even_odd_and_empty() {
        assert_eq!(median(vec![]), Decimal::ZERO);
        assert_eq!(median(vec![dec!(3), dec!(1), dec!(2)]), dec!(2));
        assert_eq!(median(vec![dec!(4), dec!(1), dec!(3), dec!(2)]), dec!(2.5));
    }
}
