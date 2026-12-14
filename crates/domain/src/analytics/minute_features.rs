//! Causal features of a one-minute bar, for the hierarchical reinforcement-learning agents.
//!
//! A row describes the market at the **close** of one minute and reads nothing later (the tests
//! truncate and rewrite the future and check that a row never changes). The groups follow the
//! factor families of the MedalHFT paper (appendix A.1), with the order-book group replaced by a
//! proxy built from Binance `bookDepth` snapshots (cumulative notional within 1 to 5 % of mid):
//!
//! | Group | Features |
//! |---|---|
//! | Trading flow and candle, for 1, 3 and 5 minutes | `{t}m_vol_rel`, `{t}m_buy_ratio`, `{t}m_flow_imb`, `{t}m_klen`, `{t}m_kmid`, `{t}m_kup`, `{t}m_klow`, `{t}m_ksft`, `{t}m_ret` |
//! | Regime | `log_ret_1`, `trend_60`, `trend_360`, `vol_360`, `vol_ratio`, `liq_360` |
//! | Book proxy | `book_imb_5`, `book_imb_1`, `book_depth_rel`, `bid_conc`, `ask_conc`, `bid_reach`, `ask_reach` |
//!
//! Price moves are expressed in units of the 360-minute volatility so rows from calm and wild
//! months are comparable. The `t`-minute block is the rolling window of the last `t` bars, so the
//! 3- and 5-minute sequences of the observer are the rows `t`, `t - 3`, `t - 6`, ... (resp. 5).
//! All arithmetic is fixed-point [`Decimal`].

use std::collections::VecDeque;

use rust_decimal::{Decimal, MathematicalOps};

use crate::error::DomainError;

/// One minute in milliseconds.
pub const MINUTE_MS: i64 = 60_000;

/// Scales of the trading-flow blocks, in minutes.
pub const SCALES: [usize; 3] = [1, 3, 5];

/// Per-scale features, in block order.
pub const BLOCK_NAMES: [&str; 9] = [
    "vol_rel",
    "buy_ratio",
    "flow_imb",
    "klen",
    "kmid",
    "kup",
    "klow",
    "ksft",
    "ret",
];

/// Number of features in a row.
pub const MINUTE_FEATURE_COUNT: usize = 40;

/// Feature names, in the order of [`MinuteRow::values`].
pub const MINUTE_FEATURE_NAMES: [&str; MINUTE_FEATURE_COUNT] = [
    "1m_vol_rel",
    "1m_buy_ratio",
    "1m_flow_imb",
    "1m_klen",
    "1m_kmid",
    "1m_kup",
    "1m_klow",
    "1m_ksft",
    "1m_ret",
    "3m_vol_rel",
    "3m_buy_ratio",
    "3m_flow_imb",
    "3m_klen",
    "3m_kmid",
    "3m_kup",
    "3m_klow",
    "3m_ksft",
    "3m_ret",
    "5m_vol_rel",
    "5m_buy_ratio",
    "5m_flow_imb",
    "5m_klen",
    "5m_kmid",
    "5m_kup",
    "5m_klow",
    "5m_ksft",
    "5m_ret",
    "log_ret_1",
    "trend_60",
    "trend_360",
    "vol_360",
    "vol_ratio",
    "liq_360",
    "book_imb_5",
    "book_imb_1",
    "book_depth_rel",
    "bid_conc",
    "ask_conc",
    "bid_reach",
    "ask_reach",
];

/// Minutes of history a row needs: 360 returns, hence 361 closes.
pub const MINUTE_WARM_UP: usize = 361;

const LONG: usize = 360;
const SHORT: usize = 60;

/// A closed one-minute bar (a Binance kline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinuteBar {
    /// Start of the minute (Unix ms, a multiple of [`MINUTE_MS`]).
    pub open_time_ms: i64,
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
    /// Quote quantity traded.
    pub quote_volume: Decimal,
    /// Base quantity bought by takers.
    pub taker_buy_volume: Decimal,
}

impl MinuteBar {
    /// Instant the bar closed (the start of the next minute).
    pub fn close_ms(&self) -> i64 {
        self.open_time_ms + MINUTE_MS
    }
}

/// One `bookDepth` snapshot: cumulative notional within 1, 2, ... 5 % of the mid price.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepthSnapshot {
    /// Instant of the snapshot (Unix ms).
    pub ts_ms: i64,
    /// Bid-side cumulative notional within 1 to 5 %.
    pub bid: [Decimal; 5],
    /// Ask-side cumulative notional within 1 to 5 %.
    pub ask: [Decimal; 5],
}

/// The features of one closed minute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinuteRow {
    /// Instant the minute closed (Unix ms).
    pub close_ms: i64,
    /// Close price of the minute.
    pub close: Decimal,
    /// Feature values, in the order of [`MINUTE_FEATURE_NAMES`].
    pub values: [Decimal; MINUTE_FEATURE_COUNT],
}

/// Window sums that slide by one value, exactly (no floating-point drift).
#[derive(Debug, Clone)]
struct Rolling {
    n: usize,
    values: VecDeque<Decimal>,
    sum: Decimal,
    sum_sq: Decimal,
    /// `sum(i * y_i)` with the oldest value at index 0 (used for the slope).
    weighted: Decimal,
}

impl Rolling {
    fn new(n: usize) -> Self {
        Self {
            n,
            values: VecDeque::with_capacity(n + 1),
            sum: Decimal::ZERO,
            sum_sq: Decimal::ZERO,
            weighted: Decimal::ZERO,
        }
    }

    fn push(&mut self, y: Decimal) {
        if self.values.len() == self.n {
            if let Some(old) = self.values.pop_front() {
                self.weighted = self.weighted - self.sum + old;
                self.sum -= old;
                self.sum_sq -= old * old;
            }
        }
        self.weighted += Decimal::from(self.values.len()) * y;
        self.values.push_back(y);
        self.sum += y;
        self.sum_sq += y * y;
    }

    fn full(&self) -> bool {
        self.values.len() == self.n
    }

    fn mean(&self) -> Decimal {
        self.sum / Decimal::from(self.values.len().max(1))
    }

    /// Population standard deviation.
    fn std(&self) -> Decimal {
        let n = Decimal::from(self.values.len().max(1));
        let mean = self.sum / n;
        let variance = self.sum_sq / n - mean * mean;
        if variance <= Decimal::ZERO {
            Decimal::ZERO
        } else {
            variance.sqrt().unwrap_or(Decimal::ZERO)
        }
    }

    /// Least-squares slope per step of the window.
    fn slope(&self) -> Decimal {
        let n = Decimal::from(self.values.len());
        if self.values.len() < 2 {
            return Decimal::ZERO;
        }
        let x_mean = (n - Decimal::ONE) / Decimal::TWO;
        let sxx = n * (n * n - Decimal::ONE) / Decimal::from(12);
        (self.weighted - x_mean * self.sum) / sxx
    }
}

fn invalid(what: &str) -> DomainError {
    DomainError::InsufficientData(format!("minute features: {what}"))
}

/// Builds [`MinuteRow`]s from minute bars and book snapshots arriving in time order.
///
/// The caller feeds every snapshot taken at or before a bar's close *before* that bar, so a row
/// sees the latest book that existed when its minute closed and nothing later.
#[derive(Debug, Clone)]
pub struct MinuteFeatureEngine {
    bars: VecDeque<MinuteBar>,
    log_close: Option<Decimal>,
    returns_long: Rolling,
    returns_short: Rolling,
    slope_long: Rolling,
    slope_short: Rolling,
    volume: Rolling,
    quote_volume: Rolling,
    depth_total: Rolling,
    book: Option<DepthSnapshot>,
}

impl Default for MinuteFeatureEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MinuteFeatureEngine {
    /// An engine with no history.
    pub fn new() -> Self {
        Self {
            bars: VecDeque::with_capacity(LONG + 2),
            log_close: None,
            returns_long: Rolling::new(LONG),
            returns_short: Rolling::new(SHORT),
            slope_long: Rolling::new(LONG),
            slope_short: Rolling::new(SHORT),
            volume: Rolling::new(LONG),
            quote_volume: Rolling::new(LONG),
            depth_total: Rolling::new(LONG),
            book: None,
        }
    }

    /// Records a book snapshot; it is used by the next bar that closes at or after it.
    pub fn push_depth(&mut self, snapshot: DepthSnapshot) {
        self.book = Some(snapshot);
    }

    /// Adds a closed bar and returns its row once the history and a book exist.
    ///
    /// Returns `Ok(None)` while warming up, when the market was flat over the long window, or when
    /// the book is empty.
    pub fn push_bar(&mut self, bar: MinuteBar) -> Result<Option<MinuteRow>, DomainError> {
        if bar.close <= Decimal::ZERO || bar.open <= Decimal::ZERO {
            return Err(invalid("a bar needs positive prices"));
        }
        let y = bar.close.checked_ln().ok_or_else(|| invalid("ln(close)"))?;
        let ret = self.log_close.map(|previous| y - previous);
        self.log_close = Some(y);
        if let Some(r) = ret {
            self.returns_long.push(r);
            self.returns_short.push(r);
        }
        self.slope_long.push(y);
        self.slope_short.push(y);
        self.volume.push(bar.volume);
        self.quote_volume.push(bar.quote_volume);
        if let Some(book) = &self.book {
            self.depth_total.push(book.bid[4] + book.ask[4]);
        }
        self.bars.push_back(bar);
        while self.bars.len() > LONG + 1 {
            self.bars.pop_front();
        }

        if !self.returns_long.full() || !self.depth_total.full() {
            return Ok(None);
        }
        self.row()
    }

    fn row(&self) -> Result<Option<MinuteRow>, DomainError> {
        let (Some(last), Some(book), Some(ret)) = (
            self.bars.back(),
            self.book.as_ref(),
            self.returns_long.values.back(),
        ) else {
            return Ok(None);
        };
        let sigma = self.returns_long.std();
        let mean_volume = self.volume.mean();
        let mean_quote = self.quote_volume.mean();
        let depth_mean = self.depth_total.mean();
        let depth_now = book.bid[4] + book.ask[4];
        if sigma.is_zero()
            || mean_volume <= Decimal::ZERO
            || mean_quote <= Decimal::ZERO
            || depth_mean <= Decimal::ZERO
            || depth_now <= Decimal::ZERO
            || book.bid[0] <= Decimal::ZERO
            || book.ask[0] <= Decimal::ZERO
        {
            return Ok(None);
        }

        let mut values = [Decimal::ZERO; MINUTE_FEATURE_COUNT];
        let len = self.bars.len();
        for (block, &scale) in SCALES.iter().enumerate() {
            let window: Vec<&MinuteBar> = self.bars.iter().skip(len - scale).collect();
            let previous = self
                .bars
                .get(len - 1 - scale)
                .ok_or_else(|| invalid("history shorter than a scale"))?;
            let open = window.first().map_or(last.open, |b| b.open);
            let high = window.iter().map(|b| b.high).max().unwrap_or(last.high);
            let low = window.iter().map(|b| b.low).min().unwrap_or(last.low);
            let close = last.close;
            let volume: Decimal = window.iter().map(|b| b.volume).sum();
            let taker: Decimal = window.iter().map(|b| b.taker_buy_volume).sum();
            let normal = mean_volume * Decimal::from(scale);
            let sigma_scale = sigma
                * Decimal::from(scale)
                    .sqrt()
                    .ok_or_else(|| invalid("sqrt(scale)"))?;
            let range = high - low;
            let (kmid, kup, klow) = if range.is_zero() {
                (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO)
            } else {
                (
                    (close - open) / range,
                    (high - open.max(close)) / range,
                    (open.min(close) - low) / range,
                )
            };
            let base = block * BLOCK_NAMES.len();
            values[base] = volume / normal;
            values[base + 1] = if volume.is_zero() {
                Decimal::new(5, 1)
            } else {
                taker / volume
            };
            values[base + 2] = (Decimal::TWO * taker - volume) / normal;
            values[base + 3] = range / open / sigma_scale;
            values[base + 4] = kmid;
            values[base + 5] = kup;
            values[base + 6] = klow;
            values[base + 7] = (Decimal::TWO * close - high - low) / open / sigma_scale;
            values[base + 8] = (close - previous.close) / previous.close / sigma_scale;
        }

        let base = SCALES.len() * BLOCK_NAMES.len();
        let sqrt_of = |n: usize| Decimal::from(n).sqrt().ok_or_else(|| invalid("sqrt"));
        values[base] = *ret / sigma;
        values[base + 1] =
            self.slope_short.slope() * Decimal::from(SHORT) / (sigma * sqrt_of(SHORT)?);
        values[base + 2] = self.slope_long.slope() * Decimal::from(LONG) / (sigma * sqrt_of(LONG)?);
        values[base + 3] = sigma * Decimal::from(10_000);
        values[base + 4] = self.returns_short.std() / sigma;
        values[base + 5] = mean_quote
            .checked_ln()
            .ok_or_else(|| invalid("ln(liquidity)"))?;

        let base = base + 6;
        values[base] = (book.bid[4] - book.ask[4]) / depth_now;
        values[base + 1] = (book.bid[0] - book.ask[0]) / (book.bid[0] + book.ask[0]);
        values[base + 2] = depth_now / depth_mean;
        values[base + 3] = book.bid[0] / book.bid[4].max(Decimal::new(1, 8));
        values[base + 4] = book.ask[0] / book.ask[4].max(Decimal::new(1, 8));
        values[base + 5] = reach(&book.bid);
        values[base + 6] = reach(&book.ask);

        Ok(Some(MinuteRow {
            close_ms: last.close_ms(),
            close: last.close,
            values,
        }))
    }
}

/// Depth-weighted distance from the mid price, in percent: the average of the band mid-points
/// (0.5, 1.5, ...) weighted by the notional each band adds.
fn reach(cumulative: &[Decimal; 5]) -> Decimal {
    let total = cumulative[4];
    if total <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let mut weighted = Decimal::ZERO;
    let mut previous = Decimal::ZERO;
    for (k, &level) in cumulative.iter().enumerate() {
        let band = level - previous;
        weighted += band * (Decimal::from(k) + Decimal::new(5, 1));
        previous = level;
    }
    weighted / total
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn snapshot(ts_ms: i64, scale: Decimal) -> DepthSnapshot {
        DepthSnapshot {
            ts_ms,
            bid: [1, 2, 3, 4, 5].map(|k| Decimal::from(k) * dec!(100) * scale),
            ask: [1, 2, 3, 4, 6].map(|k| Decimal::from(k) * dec!(100) * scale),
        }
    }

    /// A deterministic wiggly market: bar `i` closes at `100 + wave(i)`.
    fn bar(i: i64) -> MinuteBar {
        let wave = Decimal::from((i * 7919) % 23 - 11) / dec!(40);
        let open = dec!(100) + Decimal::from(i % 5) / dec!(10);
        let close = dec!(100) + wave + Decimal::from(i) / dec!(500);
        MinuteBar {
            open_time_ms: i * MINUTE_MS,
            open,
            high: open.max(close) + dec!(0.2),
            low: open.min(close) - dec!(0.1),
            close,
            volume: dec!(10) + Decimal::from(i % 7),
            quote_volume: (dec!(10) + Decimal::from(i % 7)) * dec!(100),
            taker_buy_volume: dec!(4) + Decimal::from(i % 3),
        }
    }

    fn run(bars: i64) -> Vec<MinuteRow> {
        let mut engine = MinuteFeatureEngine::new();
        let mut rows = Vec::new();
        for i in 0..bars {
            engine.push_depth(snapshot(
                i * MINUTE_MS,
                dec!(1) + Decimal::from(i % 4) / dec!(10),
            ));
            if let Some(row) = engine.push_bar(bar(i)).unwrap() {
                rows.push(row);
            }
        }
        rows
    }

    #[test]
    fn names_and_widths_agree() {
        assert_eq!(
            MINUTE_FEATURE_COUNT,
            SCALES.len() * BLOCK_NAMES.len() + 6 + 7
        );
        for (block, scale) in SCALES.iter().enumerate() {
            for (k, name) in BLOCK_NAMES.iter().enumerate() {
                assert_eq!(
                    MINUTE_FEATURE_NAMES[block * BLOCK_NAMES.len() + k],
                    format!("{scale}m_{name}")
                );
            }
        }
    }

    #[test]
    fn no_row_before_the_warm_up() {
        let rows = run(MINUTE_WARM_UP as i64 - 1);
        assert!(rows.is_empty());
        let rows = run(MINUTE_WARM_UP as i64 + 3);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].close_ms, (MINUTE_WARM_UP as i64) * MINUTE_MS);
    }

    #[test]
    fn a_row_never_changes_when_the_future_changes() {
        let short = run(MINUTE_WARM_UP as i64 + 20);
        let long = run(MINUTE_WARM_UP as i64 + 200);
        assert_eq!(short.as_slice(), &long[..short.len()]);

        // Rewrite everything after minute 400 and compare the rows up to it.
        let mut engine = MinuteFeatureEngine::new();
        let mut rewritten = Vec::new();
        for i in 0..600 {
            engine.push_depth(snapshot(
                i * MINUTE_MS,
                dec!(1) + Decimal::from(i % 4) / dec!(10),
            ));
            let mut b = bar(i);
            if i > 400 {
                b.close += dec!(5);
                b.high += dec!(5);
                b.volume += dec!(3);
            }
            if let Some(row) = engine.push_bar(b).unwrap() {
                rewritten.push(row);
            }
        }
        let upto = (400 - MINUTE_WARM_UP as i64 + 1) as usize;
        assert_eq!(&rewritten[..upto], &long[..upto]);
    }

    #[test]
    fn the_candle_block_is_computed_by_hand() {
        let rows = run(MINUTE_WARM_UP as i64);
        let row = &rows[0];
        let last = bar(MINUTE_WARM_UP as i64 - 1);
        let range = last.high - last.low;
        let column = |name: &str| {
            MINUTE_FEATURE_NAMES
                .iter()
                .position(|n| *n == name)
                .map(|i| row.values[i])
                .unwrap()
        };
        assert_eq!(column("1m_kmid"), (last.close - last.open) / range);
        assert_eq!(
            column("1m_kup"),
            (last.high - last.open.max(last.close)) / range
        );
        assert_eq!(column("1m_buy_ratio"), last.taker_buy_volume / last.volume);
        assert!(column("1m_kup") >= Decimal::ZERO && column("1m_klow") >= Decimal::ZERO);
    }

    #[test]
    fn book_features_follow_the_snapshot() {
        let rows = run(MINUTE_WARM_UP as i64);
        let row = &rows[0];
        let idx = |name: &str| {
            MINUTE_FEATURE_NAMES
                .iter()
                .position(|n| *n == name)
                .unwrap()
        };
        // bid 5 % = 500 * s, ask 5 % = 600 * s: imbalance (500 - 600) / 1100.
        assert_eq!(row.values[idx("book_imb_5")], dec!(-100) / dec!(1100));
        // 1 % bands: equal.
        assert_eq!(row.values[idx("book_imb_1")], Decimal::ZERO);
        // Bid bands add 100 each: reach = mean of 0.5..4.5 = 2.5.
        assert_eq!(row.values[idx("bid_reach")], dec!(2.5));
        assert!(row.values[idx("ask_reach")] > dec!(2.5));
    }

    #[test]
    fn a_flat_market_gives_no_row() {
        let mut engine = MinuteFeatureEngine::new();
        for i in 0..500 {
            engine.push_depth(snapshot(i * MINUTE_MS, dec!(1)));
            let flat = MinuteBar {
                open_time_ms: i * MINUTE_MS,
                open: dec!(100),
                high: dec!(100),
                low: dec!(100),
                close: dec!(100),
                volume: dec!(1),
                quote_volume: dec!(100),
                taker_buy_volume: dec!(0.5),
            };
            assert!(engine.push_bar(flat).unwrap().is_none());
        }
    }

    #[test]
    fn the_rolling_slope_matches_least_squares() {
        let mut window = Rolling::new(5);
        for y in [1, 3, 2, 8, 5, 9, 4] {
            window.push(Decimal::from(y));
        }
        // Last five values 2, 8, 5, 9, 4 at x = 0..4: slope = sum((x-2)(y-5.6)) / 10.
        let expected = (dec!(-2) * dec!(-3.6)
            + dec!(-1) * dec!(2.4)
            + dec!(0) * dec!(-0.6)
            + dec!(1) * dec!(3.4)
            + dec!(2) * dec!(-1.6))
            / dec!(10);
        assert_eq!(window.slope(), expected);
    }
}
