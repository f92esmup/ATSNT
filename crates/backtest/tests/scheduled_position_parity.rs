//! A calendar of target positions runs on the tick simulation as it says: each long step enters
//! on the first trade after the step plus the order latency, each flat step leaves on a signal
//! exit, and every change of position pays the taker fee.

use backtest::{BacktestConfig, ClosedTrade, TickSimulationConfig};
use domain::futures::FundingSchedule;
use domain::{Side, Trade};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use strategies::{
    OptimizableStrategy, ScheduleConfig, ScheduleShared, ScheduleStep, ScheduledPosition,
};

/// 2026-01-01T00:00:00Z.
const START_MS: i64 = 1_767_225_600_000;
const HOUR_MS: i64 = 3_600_000;
const LATENCY_MS: i64 = 1_000;
const TICK_MS: i64 = 10_000;

// The strategy decides on the first trade after a step, the order reaches the market one
// latency later and fills on the next trade; a signal exit is sent one trade after the decision.

/// Six hours of flat trades ten seconds apart, deep enough that a fill never walks the tape.
fn tape() -> Vec<Trade> {
    (0..6 * 360)
        .map(|i| {
            let side = if i % 2 == 0 { Side::Buy } else { Side::Sell };
            Trade::new(START_MS + i * TICK_MS, dec!(100), dec!(1_000_000), side).expect("valid")
        })
        .collect()
}

fn calendar() -> ScheduleShared {
    let step = |hours: i64, minutes: i64, long: bool| ScheduleStep {
        at_ms: START_MS + hours * HOUR_MS + minutes * 60_000 + 3_000,
        long,
    };
    ScheduleShared {
        steps: vec![
            step(1, 0, true),
            step(2, 0, false),
            step(3, 0, true),
            step(3, 30, false),
        ],
    }
}

async fn run(fee: Decimal) -> Vec<ClosedTrade> {
    let backtest = BacktestConfig {
        taker_fee_pct: fee,
        funding_rate_pct: Decimal::ZERO,
        ..BacktestConfig::default()
    };
    let config = TickSimulationConfig {
        backtest,
        symbol: "BTCUSDT".to_string(),
        latency_ms: LATENCY_MS,
        funding: FundingSchedule::constant(Decimal::ZERO),
    };
    let strategy =
        ScheduledPosition::from_config(&calendar(), ScheduleConfig::default()).expect("valid");
    let mut simulation =
        backtest::wiring::tick_simulation(config, strategy).expect("tick simulation builds");
    for trade in tape() {
        simulation.on_trade(&trade).await;
    }
    simulation.finish().1
}

#[tokio::test]
async fn every_step_trades_once_after_its_time_plus_the_latency() {
    let trades = run(dec!(0.0005)).await;
    assert_eq!(trades.len(), 2, "{trades:?}");
    for (trade, (step_at, leaves_at)) in trades.iter().zip([
        (START_MS + HOUR_MS + 3_000, START_MS + 2 * HOUR_MS + 3_000),
        (
            START_MS + 3 * HOUR_MS + 3_000,
            START_MS + 3 * HOUR_MS + 30 * 60_000 + 3_000,
        ),
    ]) {
        assert_eq!(trade.exit_reason, "SignalExit");
        assert!(
            (step_at + LATENCY_MS..step_at + LATENCY_MS + 3 * TICK_MS).contains(&trade.entry_time),
            "entered at {} for a step at {step_at}",
            trade.entry_time
        );
        assert!(
            (leaves_at + LATENCY_MS..leaves_at + LATENCY_MS + 4 * TICK_MS)
                .contains(&trade.exit_time),
            "left at {} for a step at {leaves_at}",
            trade.exit_time
        );
    }
}

#[tokio::test]
async fn a_round_trip_on_a_flat_tape_costs_exactly_its_fees() {
    let free = run(Decimal::ZERO).await;
    let paid = run(dec!(0.0005)).await;
    for (free, paid) in free.iter().zip(&paid) {
        assert!(free.pnl_net.abs() <= free.slippage_paid.abs() + dec!(0.0001));
        let expected = paid.quantity * paid.entry_price * dec!(0.0005)
            + paid.quantity * paid.exit_price * dec!(0.0005);
        assert_eq!(paid.fees_paid, expected);
        // A full-notional long at one-times leverage: about the whole balance in the asset.
        let notional = paid.quantity * paid.entry_price;
        assert!(
            notional > dec!(9_000) && notional <= dec!(10_000),
            "{notional}"
        );
    }
}
