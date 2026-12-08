//! Triple-barrier labelling of a long entry on the tick tape.
//!
//! A *preset* is a trade shape (stop, take profit and time barrier in ATR and hours) decided
//! at the close of an hourly candle. [`label_long`] replays what the tick-level venue would do
//! with that trade and reports its net result, so a model can learn which presets were viable.
//!
//! The rules mirror `adapters::simulated_venue` so that a label and a simulated trade agree:
//!
//! * the entry is a market buy that reaches the market `latency_ms` after the decision and fills
//!   at the price of the first buyer-initiated print from then on; there is no fixed slippage,
//!   the tape decides the price;
//! * the stop (at or below the stop price) and the take profit (at or above the take-profit
//!   price) are armed by the first print after the fill that crosses them, and the time barrier by
//!   the first print at or after the deadline; the closing order reaches the market `latency_ms`
//!   later and fills at the first seller-initiated print from then on; a take profit with a
//!   maker fee configured fills at its limit price;
//! * fees are charged on the notional of each fill: taker on the entry and on stop and time
//!   exits, maker (when configured, else taker) on a take-profit exit.
//!
//! The result is per unit of entry notional, so it does not depend on the size the risk rules
//! later choose. A trade that the tape cannot finish is reported as such, never guessed.
//! Everything is fixed-point [`Decimal`].

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::DomainError;
use crate::trade::{Side, Trade};

const HOUR_MS: i64 = 3_600_000;

/// The shape of a long trade, in multiples of the ATR measured at the decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradePreset {
    /// Short name, used as the preset's id in datasets and reports.
    pub name: &'static str,
    /// Stop distance below the fill, in ATR.
    pub stop_atr: Decimal,
    /// Take-profit distance above the fill, in ATR.
    pub take_profit_atr: Decimal,
    /// Time barrier, in milliseconds after the decision.
    pub horizon_ms: i64,
}

impl TradePreset {
    /// The three starting presets: A (1.0 / 4 ATR, 24 h), B (1.5 / 3 ATR, 48 h) and C
    /// (2 / 6 ATR, 96 h). A was first 1.0 / 1.5 ATR; on the training month it took profit often
    /// but its target (about 0.5 % of price) never covered the 1.2 % round-trip cost of the
    /// Kraken tier, so it was widened (2026-12-08, before the validation data was read).
    pub fn starting_set() -> [TradePreset; 3] {
        [
            TradePreset {
                name: "A",
                stop_atr: Decimal::ONE,
                take_profit_atr: Decimal::from(4),
                horizon_ms: 24 * HOUR_MS,
            },
            TradePreset {
                name: "B",
                stop_atr: Decimal::new(15, 1),
                take_profit_atr: Decimal::from(3),
                horizon_ms: 48 * HOUR_MS,
            },
            TradePreset {
                name: "C",
                stop_atr: Decimal::TWO,
                take_profit_atr: Decimal::from(6),
                horizon_ms: 96 * HOUR_MS,
            },
        ]
    }
}

/// The execution and fee rules a label replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelRules {
    /// Delay of every order, in milliseconds.
    pub latency_ms: i64,
    /// Taker fee, as a fraction of notional (0.008 = 0.8 %).
    pub taker_fee: Decimal,
    /// Maker fee for a take-profit exit; `None` fills it as a taker market order.
    pub maker_fee: Option<Decimal>,
}

/// How a labelled trade closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitKind {
    /// The stop was crossed.
    StopLoss,
    /// The take profit was crossed.
    TakeProfit,
    /// The time barrier ran out.
    TimeBarrier,
}

/// A trade the tape carried from entry to exit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabeledTrade {
    /// Time of the entry fill (Unix ms).
    pub entry_ms: i64,
    /// Entry fill price.
    pub entry_price: Decimal,
    /// Time of the exit fill (Unix ms).
    pub exit_ms: i64,
    /// Exit fill price.
    pub exit_price: Decimal,
    /// Which barrier closed it.
    pub exit_kind: ExitKind,
    /// Net result per unit of entry notional, fees included.
    pub net_return: Decimal,
    /// Whether the net result is positive: the target of the classifier.
    pub viable: bool,
}

/// What the tape allowed for one candidate trade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelOutcome {
    /// The trade ran to its exit.
    Resolved(LabeledTrade),
    /// No buyer-initiated print arrived before the time barrier: the entry never filled.
    Unfilled,
    /// The tape ended before the trade could close: it carries no label.
    Unresolved,
}

fn invalid(what: &str, value: impl std::fmt::Display) -> DomainError {
    DomainError::InvalidThreshold(format!("{what}: {value}"))
}

/// Labels one long entry decided at `decision_ms` with the ATR `atr`.
///
/// `tape` holds the trades in time order. The trade is replayed under `rules`; the stop and
/// take-profit prices are set on the real entry fill.
pub fn label_long(
    tape: &[Trade],
    decision_ms: i64,
    atr: Decimal,
    preset: &TradePreset,
    rules: &LabelRules,
) -> Result<LabelOutcome, DomainError> {
    if atr <= Decimal::ZERO {
        return Err(invalid("the ATR must be positive", atr));
    }
    if preset.stop_atr <= Decimal::ZERO || preset.take_profit_atr <= Decimal::ZERO {
        return Err(invalid("the barriers must be positive", preset.name));
    }
    if preset.horizon_ms <= 0 || rules.latency_ms < 0 {
        return Err(invalid("the horizon and latency", preset.horizon_ms));
    }
    let deadline_ms = decision_ms + preset.horizon_ms;

    // Entry: the first buyer-initiated print once the order has reached the market.
    let reach_ms = decision_ms + rules.latency_ms;
    let first = tape.partition_point(|trade| trade.timestamp < reach_ms);
    let Some((entry_index, entry)) = tape
        .iter()
        .enumerate()
        .skip(first)
        .take_while(|(_, trade)| trade.timestamp < deadline_ms)
        .find(|(_, trade)| trade.side == Side::Buy)
    else {
        let reached_deadline = tape
            .last()
            .is_some_and(|last| last.timestamp >= deadline_ms);
        return Ok(if reached_deadline {
            LabelOutcome::Unfilled
        } else {
            LabelOutcome::Unresolved
        });
    };

    let entry_price = entry.price;
    let stop = entry_price - atr * preset.stop_atr;
    let take = entry_price + atr * preset.take_profit_atr;
    if stop <= Decimal::ZERO {
        return Err(invalid("the stop falls at or below zero", stop));
    }

    // Exit: the first print after the fill arms one barrier; the closing order fills later.
    let mut armed: Option<(ExitKind, i64)> = None;
    for trade in &tape[entry_index + 1..] {
        match armed {
            None => {
                let kind = if trade.price <= stop {
                    Some(ExitKind::StopLoss)
                } else if trade.price >= take {
                    Some(ExitKind::TakeProfit)
                } else if trade.timestamp >= deadline_ms {
                    Some(ExitKind::TimeBarrier)
                } else {
                    None
                };
                armed = kind.map(|kind| (kind, trade.timestamp + rules.latency_ms));
            }
            Some((kind, due_ms)) => {
                if trade.timestamp < due_ms || trade.side != Side::Sell {
                    continue;
                }
                let maker = kind == ExitKind::TakeProfit && rules.maker_fee.is_some();
                let exit_price = if maker { take } else { trade.price };
                let exit_fee = if maker {
                    rules.maker_fee.unwrap_or(rules.taker_fee)
                } else {
                    rules.taker_fee
                };
                let net_return = exit_price / entry_price
                    - Decimal::ONE
                    - rules.taker_fee
                    - exit_fee * exit_price / entry_price;
                return Ok(LabelOutcome::Resolved(LabeledTrade {
                    entry_ms: entry.timestamp,
                    entry_price,
                    exit_ms: trade.timestamp,
                    exit_price,
                    exit_kind: kind,
                    net_return,
                    viable: net_return > Decimal::ZERO,
                }));
            }
        }
    }
    Ok(LabelOutcome::Unresolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn t(ts: i64, price: Decimal, side: Side) -> Trade {
        Trade::new(ts, price, dec!(1), side).unwrap()
    }

    fn rules() -> LabelRules {
        LabelRules {
            latency_ms: 1_000,
            taker_fee: dec!(0.008),
            maker_fee: Some(dec!(0.004)),
        }
    }

    /// One hour horizon, 1 ATR stop, 2 ATR take profit.
    fn preset() -> TradePreset {
        TradePreset {
            name: "T",
            stop_atr: dec!(1),
            take_profit_atr: dec!(2),
            horizon_ms: HOUR_MS,
        }
    }

    fn resolved(outcome: LabelOutcome) -> LabeledTrade {
        match outcome {
            LabelOutcome::Resolved(trade) => trade,
            other => panic!("expected a resolved trade, got {other:?}"),
        }
    }

    #[test]
    fn the_starting_set_is_the_documented_one() {
        let set = TradePreset::starting_set();
        assert_eq!(
            set.iter().map(|p| p.name).collect::<Vec<_>>(),
            ["A", "B", "C"]
        );
        assert_eq!(set[0].take_profit_atr, dec!(4));
        assert_eq!(set[0].horizon_ms, 24 * HOUR_MS);
        assert_eq!(set[1].stop_atr, dec!(1.5));
        assert_eq!(set[2].take_profit_atr, dec!(6));
        assert_eq!(set[2].horizon_ms, 96 * HOUR_MS);
    }

    #[test]
    fn a_take_profit_fills_at_its_limit_with_the_maker_fee() {
        // ATR 10: fill 100, stop 90, take 120.
        let tape = [
            t(500, dec!(99), Side::Sell),    // before the order reaches the market
            t(1_000, dec!(100), Side::Sell), // the wrong aggressor: no entry
            t(1_200, dec!(100), Side::Buy),  // entry
            t(2_000, dec!(121), Side::Buy),  // crosses the take: armed
            t(2_500, dec!(125), Side::Sell), // before the closing order arrives
            t(3_100, dec!(123), Side::Sell), // fills at the limit price
        ];
        let trade = resolved(label_long(&tape, 0, dec!(10), &preset(), &rules()).unwrap());
        assert_eq!(trade.entry_ms, 1_200);
        assert_eq!(trade.entry_price, dec!(100));
        assert_eq!(trade.exit_kind, ExitKind::TakeProfit);
        assert_eq!(trade.exit_ms, 3_100);
        assert_eq!(trade.exit_price, dec!(120));
        // 20 % gross, 0.8 % entry fee, 0.4 % of 1.2 on the exit.
        assert_eq!(trade.net_return, dec!(0.20) - dec!(0.008) - dec!(0.0048));
        assert!(trade.viable);
    }

    #[test]
    fn a_stop_fills_at_the_print_that_follows_the_latency_not_at_the_stop() {
        let tape = [
            t(1_000, dec!(100), Side::Buy),
            t(2_000, dec!(90), Side::Sell), // crosses the stop: armed
            t(2_500, dec!(80), Side::Sell), // too early
            t(3_000, dec!(85), Side::Buy),  // wrong aggressor
            t(3_200, dec!(84), Side::Sell), // the exit
        ];
        let trade = resolved(label_long(&tape, 0, dec!(10), &preset(), &rules()).unwrap());
        assert_eq!(trade.exit_kind, ExitKind::StopLoss);
        assert_eq!(trade.exit_price, dec!(84));
        assert_eq!(
            trade.net_return,
            dec!(-0.16) - dec!(0.008) - dec!(0.008) * dec!(0.84)
        );
        assert!(!trade.viable);
    }

    #[test]
    fn a_take_profit_without_a_maker_fee_is_a_taker_market_exit() {
        let rules = LabelRules {
            maker_fee: None,
            ..rules()
        };
        let tape = [
            t(1_000, dec!(100), Side::Buy),
            t(2_000, dec!(121), Side::Buy),
            t(3_500, dec!(119), Side::Sell),
        ];
        let trade = resolved(label_long(&tape, 0, dec!(10), &preset(), &rules).unwrap());
        assert_eq!(trade.exit_price, dec!(119));
        assert_eq!(
            trade.net_return,
            dec!(0.19) - dec!(0.008) - dec!(0.008) * dec!(1.19)
        );
    }

    #[test]
    fn the_time_barrier_closes_a_trade_that_touched_nothing() {
        let tape = [
            t(1_000, dec!(100), Side::Buy),
            t(1_800_000, dec!(101), Side::Sell),
            t(HOUR_MS, dec!(102), Side::Buy), // first print at the deadline: armed
            t(HOUR_MS + 1_500, dec!(103), Side::Sell),
        ];
        let trade = resolved(label_long(&tape, 0, dec!(10), &preset(), &rules()).unwrap());
        assert_eq!(trade.exit_kind, ExitKind::TimeBarrier);
        assert_eq!(trade.exit_price, dec!(103));
    }

    #[test]
    fn a_trade_that_gains_less_than_its_fees_is_not_viable() {
        let tape = [
            t(1_000, dec!(100), Side::Buy),
            t(HOUR_MS, dec!(100.5), Side::Buy),
            t(HOUR_MS + 2_000, dec!(100.5), Side::Sell),
        ];
        let trade = resolved(label_long(&tape, 0, dec!(10), &preset(), &rules()).unwrap());
        assert_eq!(trade.exit_kind, ExitKind::TimeBarrier);
        assert!(trade.net_return < Decimal::ZERO);
        assert!(!trade.viable);
    }

    #[test]
    fn no_buyer_print_before_the_deadline_leaves_the_entry_unfilled() {
        let tape = [
            t(1_000, dec!(100), Side::Sell),
            t(HOUR_MS + 1, dec!(100), Side::Buy),
        ];
        assert_eq!(
            label_long(&tape, 0, dec!(10), &preset(), &rules()).unwrap(),
            LabelOutcome::Unfilled
        );
    }

    #[test]
    fn a_tape_that_ends_mid_trade_carries_no_label() {
        let tape = [
            t(1_000, dec!(100), Side::Buy),
            t(2_000, dec!(101), Side::Sell),
        ];
        assert_eq!(
            label_long(&tape, 0, dec!(10), &preset(), &rules()).unwrap(),
            LabelOutcome::Unresolved
        );
        assert_eq!(
            label_long(&[], 0, dec!(10), &preset(), &rules()).unwrap(),
            LabelOutcome::Unresolved
        );
    }

    #[test]
    fn a_label_never_reads_trades_before_the_decision() {
        // The same future with a different past gives the same label.
        let future = [
            t(11_000, dec!(100), Side::Buy),
            t(12_000, dec!(121), Side::Buy),
            t(13_500, dec!(121), Side::Sell),
        ];
        let mut with_past = vec![
            t(1_000, dec!(1), Side::Buy),
            t(5_000, dec!(1000), Side::Sell),
        ];
        with_past.extend_from_slice(&future);
        let a = label_long(&future, 10_000, dec!(10), &preset(), &rules()).unwrap();
        let b = label_long(&with_past, 10_000, dec!(10), &preset(), &rules()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn invalid_inputs_are_errors() {
        let tape = [t(1_000, dec!(100), Side::Buy)];
        assert!(label_long(&tape, 0, Decimal::ZERO, &preset(), &rules()).is_err());
        // A 12-ATR stop on a price of 100 with ATR 10 falls below zero.
        let wide = TradePreset {
            stop_atr: dec!(12),
            ..preset()
        };
        assert!(label_long(&tape, 0, dec!(10), &wide, &rules()).is_err());
        let bad = TradePreset {
            horizon_ms: 0,
            ..preset()
        };
        assert!(label_long(&tape, 0, dec!(10), &bad, &rules()).is_err());
    }
}
