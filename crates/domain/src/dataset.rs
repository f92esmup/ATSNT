//! The training dataset: one row per hourly candle and preset, from the tick tape.
//!
//! [`DatasetBuilder`] takes trades in time order and, at the close of every hourly candle, makes
//! one row per preset: the candle's causal features ([`crate::FeatureEngine`]), the preset's
//! parameters and the outcome of the trade as the tick venue would have run it
//! ([`crate::label_long`]), charged with the funding it would have paid.
//!
//! The tape is read once, in order. The labels look ahead (up to the longest horizon) but the
//! features never do, and a candle is labelled only once the tape has run past its horizon, so the
//! builder holds just the window it needs. Candles before `from_ms` warm the features up and are
//! not emitted; a candle whose trade the tape cannot finish carries no label and is marked so.

use std::collections::VecDeque;

use rust_decimal::Decimal;

use crate::analytics::{FeatureEngine, FeatureRow, HourlyBarBuilder, FEATURE_COUNT, FEATURE_NAMES};
use crate::error::DomainError;
use crate::labeling::{label_long, ExitKind, LabelOutcome, LabelRules, TradePreset};
use crate::trade::Trade;

/// Margin, in milliseconds, past a trade's horizon that the tape must reach before the trade is
/// labelled: room for the closing order to arrive and find a seller-initiated print.
const EXIT_MARGIN_MS: i64 = 120_000;

/// What the tape allowed for the row's trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    /// The trade ran to its exit; the label is valid.
    Labeled,
    /// No buyer-initiated print before the time barrier: the entry never filled.
    Unfilled,
    /// The tape ended before the trade could close: no label.
    Unresolved,
}

impl RowStatus {
    /// Stable name used in files.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Labeled => "labeled",
            Self::Unfilled => "unfilled",
            Self::Unresolved => "unresolved",
        }
    }
}

/// The trade's outcome, when it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowOutcome {
    /// Entry fill time (Unix ms).
    pub entry_ms: i64,
    /// Entry fill price.
    pub entry_price: Decimal,
    /// Exit fill time (Unix ms).
    pub exit_ms: i64,
    /// Exit fill price.
    pub exit_price: Decimal,
    /// The barrier that closed it.
    pub exit_kind: ExitKind,
    /// Net result per unit of notional, before funding.
    pub net_return: Decimal,
    /// Funding the long paid while it held, per unit of notional (negative when it received).
    pub funding_cost: Decimal,
    /// Whether the net result after funding is positive: the classifier's target.
    pub viable: bool,
}

/// One example: a candle, a preset, and what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetRow {
    /// Close of the candle: the instant of the decision (Unix ms).
    pub decision_ms: i64,
    /// Name of the preset.
    pub preset: &'static str,
    /// Stop distance of the preset, in ATR.
    pub stop_atr: Decimal,
    /// Take-profit distance of the preset, in ATR.
    pub take_profit_atr: Decimal,
    /// Time barrier of the preset, in hours.
    pub horizon_hours: i64,
    /// Close of the candle.
    pub close: Decimal,
    /// ATR at the close, in price units.
    pub atr: Decimal,
    /// The candle's features, in the order of [`FEATURE_NAMES`].
    pub features: [Decimal; FEATURE_COUNT],
    /// What the tape allowed.
    pub status: RowStatus,
    /// The outcome, present only when `status` is [`RowStatus::Labeled`].
    pub outcome: Option<RowOutcome>,
}

impl DatasetRow {
    /// Column names of [`DatasetRow::csv_fields`].
    pub fn csv_header() -> Vec<String> {
        let mut header: Vec<String> = [
            "decision_ms",
            "preset",
            "stop_atr",
            "tp_atr",
            "horizon_hours",
            "close",
            "atr",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        header.extend(FEATURE_NAMES.iter().map(ToString::to_string));
        header.extend(
            [
                "status",
                "entry_ms",
                "entry_price",
                "exit_ms",
                "exit_price",
                "exit_kind",
                "net_return",
                "funding_cost",
                "viable",
            ]
            .iter()
            .map(ToString::to_string),
        );
        header
    }

    /// The row as text fields, in the order of [`DatasetRow::csv_header`]. Decimals print as they
    /// are stored, so the same rows always give the same text.
    pub fn csv_fields(&self) -> Vec<String> {
        let mut fields = vec![
            self.decision_ms.to_string(),
            self.preset.to_string(),
            self.stop_atr.to_string(),
            self.take_profit_atr.to_string(),
            self.horizon_hours.to_string(),
            self.close.to_string(),
            self.atr.to_string(),
        ];
        fields.extend(self.features.iter().map(ToString::to_string));
        fields.push(self.status.as_str().to_string());
        match &self.outcome {
            Some(o) => fields.extend([
                o.entry_ms.to_string(),
                o.entry_price.to_string(),
                o.exit_ms.to_string(),
                o.exit_price.to_string(),
                format!("{:?}", o.exit_kind),
                o.net_return.to_string(),
                o.funding_cost.to_string(),
                u8::from(o.viable).to_string(),
            ]),
            None => fields.extend(std::iter::repeat(String::new()).take(8)),
        }
        fields
    }
}

/// Settings of a dataset build.
#[derive(Debug, Clone)]
pub struct DatasetConfig {
    /// First decision to emit (Unix ms); earlier candles only warm the features up.
    pub from_ms: i64,
    /// Decisions at or after this instant are not emitted (Unix ms).
    pub to_ms: i64,
    /// The execution and fee rules every label replays.
    pub rules: LabelRules,
    /// The presets tried on every candle.
    pub presets: Vec<TradePreset>,
}

/// Funding paid by a long that holds from `entry_ms` to `exit_ms`: the sum of the rates settled
/// in `(entry_ms, exit_ms]`, per unit of notional. `history` is `(settlement_ms, rate)` in time
/// order; a positive rate is paid by longs.
pub fn funding_cost(history: &[(i64, Decimal)], entry_ms: i64, exit_ms: i64) -> Decimal {
    let first = history.partition_point(|(time, _)| *time <= entry_ms);
    history[first..]
        .iter()
        .take_while(|(time, _)| *time <= exit_ms)
        .map(|(_, rate)| *rate)
        .sum()
}

struct Pending {
    row: DatasetRow,
    preset: TradePreset,
    ready_ms: i64,
}

/// Builds the dataset from trades in time order.
pub struct DatasetBuilder {
    config: DatasetConfig,
    funding: Vec<(i64, Decimal)>,
    bars: HourlyBarBuilder,
    features: FeatureEngine,
    window: VecDeque<Trade>,
    pending: VecDeque<Pending>,
    done: Vec<DatasetRow>,
    last_ms: i64,
}

impl DatasetBuilder {
    /// A builder for `config`; `funding` is `(settlement_ms, rate)` in time order.
    pub fn new(config: DatasetConfig, funding: Vec<(i64, Decimal)>) -> Result<Self, DomainError> {
        if config.presets.is_empty() || config.to_ms <= config.from_ms {
            return Err(DomainError::InvalidThreshold(
                "a dataset needs presets and a non-empty period".to_string(),
            ));
        }
        Ok(Self {
            config,
            funding,
            bars: HourlyBarBuilder::new(),
            features: FeatureEngine::new()?,
            window: VecDeque::new(),
            pending: VecDeque::new(),
            done: Vec::new(),
            last_ms: i64::MIN,
        })
    }

    /// Feeds one trade, in time order.
    pub fn push_trade(&mut self, trade: &Trade) -> Result<(), DomainError> {
        if trade.timestamp < self.last_ms {
            return Err(DomainError::InvalidThreshold(format!(
                "the tape is out of order at {}",
                trade.timestamp
            )));
        }
        self.last_ms = trade.timestamp;
        self.window.push_back(trade.clone());
        if let Some(bar) = self.bars.push_trade(trade) {
            if let Some(row) = self.features.push_bar(bar) {
                self.open_rows(&row);
            }
        }
        self.label_ready(trade.timestamp, false)
    }

    /// Ends the tape: labels what it allows, marks the rest unresolved, and returns every row in
    /// time order (by decision, then by preset order).
    pub fn finish(mut self) -> Result<Vec<DatasetRow>, DomainError> {
        self.label_ready(i64::MAX, true)?;
        let order: Vec<&'static str> = self.config.presets.iter().map(|p| p.name).collect();
        let mut rows = self.done;
        rows.sort_by_key(|row| {
            (
                row.decision_ms,
                order.iter().position(|name| *name == row.preset),
            )
        });
        Ok(rows)
    }

    fn open_rows(&mut self, features: &FeatureRow) {
        if features.decision_ms < self.config.from_ms || features.decision_ms >= self.config.to_ms {
            return;
        }
        for preset in &self.config.presets {
            self.pending.push_back(Pending {
                row: DatasetRow {
                    decision_ms: features.decision_ms,
                    preset: preset.name,
                    stop_atr: preset.stop_atr,
                    take_profit_atr: preset.take_profit_atr,
                    horizon_hours: preset.horizon_ms / 3_600_000,
                    close: features.close,
                    atr: features.atr,
                    features: features.values,
                    status: RowStatus::Unresolved,
                    outcome: None,
                },
                preset: preset.clone(),
                ready_ms: features.decision_ms + preset.horizon_ms + EXIT_MARGIN_MS,
            });
        }
    }

    /// Labels every pending row the tape has run past (all of them at the end), then drops the
    /// trades no later row can read.
    fn label_ready(&mut self, now_ms: i64, at_end: bool) -> Result<(), DomainError> {
        let ready = self.pending.iter().any(|p| p.ready_ms <= now_ms);
        if ready {
            let tape = self.window.make_contiguous();
            let mut kept = VecDeque::with_capacity(self.pending.len());
            for mut pending in std::mem::take(&mut self.pending) {
                if pending.ready_ms > now_ms && !at_end {
                    kept.push_back(pending);
                    continue;
                }
                let outcome = label_long(
                    tape,
                    pending.row.decision_ms,
                    pending.row.atr,
                    &pending.preset,
                    &self.config.rules,
                )?;
                match outcome {
                    LabelOutcome::Resolved(trade) => {
                        let funding = funding_cost(&self.funding, trade.entry_ms, trade.exit_ms);
                        pending.row.status = RowStatus::Labeled;
                        pending.row.outcome = Some(RowOutcome {
                            entry_ms: trade.entry_ms,
                            entry_price: trade.entry_price,
                            exit_ms: trade.exit_ms,
                            exit_price: trade.exit_price,
                            exit_kind: trade.exit_kind,
                            net_return: trade.net_return,
                            funding_cost: funding,
                            viable: trade.net_return - funding > Decimal::ZERO,
                        });
                    }
                    LabelOutcome::Unfilled => pending.row.status = RowStatus::Unfilled,
                    LabelOutcome::Unresolved => pending.row.status = RowStatus::Unresolved,
                }
                self.done.push(pending.row);
            }
            self.pending = kept;
        }
        // Trades before the earliest decision still waiting are never read again.
        let keep_from = self.pending.front().map_or(i64::MAX, |p| p.row.decision_ms);
        while self
            .window
            .front()
            .is_some_and(|trade| trade.timestamp < keep_from)
        {
            self.window.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::{HOUR_MS, WARM_UP_BARS};
    use crate::trade::Side;
    use rust_decimal_macros::dec;

    /// A seeded tape of four prints an hour for `hours` hours, a gentle wandering price.
    fn tape(hours: i64, seed: u64) -> Vec<Trade> {
        let mut state = seed;
        let mut next = move |modulus: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            i64::try_from((state >> 33) % modulus).unwrap_or(0)
        };
        let mut price = dec!(40000);
        let mut trades = Vec::new();
        for hour in 0..hours {
            for k in 0..8 {
                price += Decimal::from(next(61) - 30);
                let side = if next(2) == 0 { Side::Buy } else { Side::Sell };
                let at = hour * HOUR_MS + k * 400_000 + next(1000);
                trades.push(Trade::new(at, price, dec!(2), side).unwrap());
            }
        }
        trades
    }

    fn config(from_ms: i64, to_ms: i64) -> DatasetConfig {
        DatasetConfig {
            from_ms,
            to_ms,
            rules: LabelRules {
                latency_ms: 1_000,
                taker_fee: dec!(0.008),
                maker_fee: Some(dec!(0.004)),
            },
            presets: TradePreset::starting_set().to_vec(),
        }
    }

    fn build(trades: &[Trade], config: DatasetConfig) -> Vec<DatasetRow> {
        let mut builder = DatasetBuilder::new(config, Vec::new()).unwrap();
        for trade in trades {
            builder.push_trade(trade).unwrap();
        }
        builder.finish().unwrap()
    }

    #[test]
    fn funding_is_summed_over_the_settlements_the_trade_held_through() {
        let history = [
            (100, dec!(0.0001)),
            (200, dec!(-0.0003)),
            (300, dec!(0.0002)),
        ];
        // Settlements at exactly the entry do not count; those at the exit do.
        assert_eq!(funding_cost(&history, 100, 300), dec!(-0.0001));
        assert_eq!(funding_cost(&history, 99, 100), dec!(0.0001));
        assert_eq!(funding_cost(&history, 300, 400), Decimal::ZERO);
        assert_eq!(funding_cost(&[], 0, 1_000), Decimal::ZERO);
    }

    #[test]
    fn it_emits_three_rows_per_candle_after_the_warm_up_in_order() {
        let hours = (WARM_UP_BARS as i64) + 150;
        let trades = tape(hours, 5);
        let from = (WARM_UP_BARS as i64 + 1) * HOUR_MS;
        let rows = build(&trades, config(from, hours * HOUR_MS));

        assert!(!rows.is_empty());
        assert_eq!(rows.len() % 3, 0);
        assert!(rows.iter().all(|row| row.decision_ms >= from));
        for chunk in rows.chunks(3) {
            assert_eq!(
                chunk.iter().map(|r| r.preset).collect::<Vec<_>>(),
                ["A", "B", "C"]
            );
            assert!(chunk.iter().all(|r| r.decision_ms == chunk[0].decision_ms));
        }
        assert!(rows
            .windows(2)
            .all(|w| w[0].decision_ms <= w[1].decision_ms));
        // The early candles had time to close; the last ones ran out of tape.
        assert!(rows.iter().any(|r| r.status == RowStatus::Labeled));
        assert_eq!(rows.last().map(|r| r.status), Some(RowStatus::Unresolved));
    }

    #[test]
    fn a_label_is_the_same_whether_the_tape_continues_or_not() {
        let hours = (WARM_UP_BARS as i64) + 130;
        let trades = tape(hours, 9);
        let from = (WARM_UP_BARS as i64 + 1) * HOUR_MS;
        let to = from + 3 * HOUR_MS;
        let full = build(&trades, config(from, to));
        // The same period built from a tape that stops right after the longest horizon.
        let enough = (to + 100 * HOUR_MS) / HOUR_MS;
        let shorter: Vec<Trade> = trades
            .iter()
            .filter(|t| t.timestamp < enough * HOUR_MS)
            .cloned()
            .collect();
        let cut = build(&shorter, config(from, to));
        assert_eq!(full, cut);
        assert!(full.iter().any(|r| r.status == RowStatus::Labeled));
    }

    #[test]
    fn features_do_not_depend_on_the_labels_or_the_future() {
        let hours = (WARM_UP_BARS as i64) + 20;
        let trades = tape(hours, 13);
        let from = (WARM_UP_BARS as i64 + 1) * HOUR_MS;
        let rows = build(&trades, config(from, from + 5 * HOUR_MS));
        let more = tape(hours + 80, 13);
        let longer = build(&more, config(from, from + 5 * HOUR_MS));
        for (a, b) in rows.iter().zip(&longer) {
            assert_eq!(a.features, b.features);
            assert_eq!(a.atr, b.atr);
        }
    }

    #[test]
    fn csv_fields_follow_the_header() {
        let hours = (WARM_UP_BARS as i64) + 130;
        let trades = tape(hours, 3);
        let from = (WARM_UP_BARS as i64 + 1) * HOUR_MS;
        let rows = build(&trades, config(from, from + HOUR_MS));
        let header = DatasetRow::csv_header();
        for row in &rows {
            assert_eq!(row.csv_fields().len(), header.len());
        }
        assert_eq!(header.len(), 7 + FEATURE_COUNT + 9);
    }

    #[test]
    fn an_out_of_order_tape_or_an_empty_period_is_an_error() {
        let mut builder = DatasetBuilder::new(config(0, 10), Vec::new()).unwrap();
        let t = |ts: i64| Trade::new(ts, dec!(1), dec!(1), Side::Buy).unwrap();
        builder.push_trade(&t(10)).unwrap();
        assert!(builder.push_trade(&t(5)).is_err());
        assert!(DatasetBuilder::new(config(10, 10), Vec::new()).is_err());
    }
}
