//! A label and the tick simulation agree on the same trade.
//!
//! `domain::label_long` replays a candidate long on the tape to say whether it was viable. That
//! is only worth anything if the simulator that backtests the strategy ends up with the same
//! entry, the same exit and the same net result. Here a one-shot strategy enters at a chosen
//! trade with barriers at ATR multiples of the real fill, the tick simulation runs it, and the
//! labeler is asked about the same trade.

use backtest::{BacktestConfig, ClosedTrade, TickSimulationConfig};
use domain::futures::FundingSchedule;
use domain::{
    label_long, Decision, ExitKind, LabelOutcome, LabelRules, MarketEvent, MarketType, OrderIntent,
    Side, StrategyView, Trade, TradePreset,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use strategies::Strategy;

const START_MS: i64 = 1_767_225_600_000;
const HOUR_MS: i64 = 3_600_000;
const LATENCY_MS: i64 = 1_000;
const ATR: Decimal = dec!(2);

/// Signals one long at the first trade at or after `decide_ms`, barriers from the fill.
struct OneShot {
    decide_ms: i64,
    preset: TradePreset,
    signalled: bool,
}

impl Strategy for OneShot {
    fn name(&self) -> &str {
        "one_shot"
    }

    fn compatible_market_types(&self) -> &'static [MarketType] {
        &[MarketType::UsdMPerpetual]
    }

    fn on_event(&mut self, event: &MarketEvent<'_>, _view: &StrategyView, out: &mut Vec<Decision>) {
        let MarketEvent::Trade { trade, .. } = event else {
            return;
        };
        if self.signalled || trade.timestamp < self.decide_ms {
            return;
        }
        self.signalled = true;
        let price = trade.price;
        let intent = OrderIntent::new(
            trade.timestamp,
            Side::Buy,
            price,
            price - ATR * self.preset.stop_atr,
            price + ATR * self.preset.take_profit_atr,
            self.preset.horizon_ms,
        )
        .map(OrderIntent::with_barriers_from_fill);
        out.extend(intent.ok().map(Decision::Enter));
    }

    fn reset(&mut self) {
        self.signalled = false;
    }
}

/// A seeded random walk around 100: a print every 100 to 400 ms, either aggressor, large enough
/// for one print to fill any order the account sizes.
fn tape(seed: u64, hours: i64) -> Vec<Trade> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut price = dec!(100);
    let mut now = START_MS;
    let mut trades = Vec::new();
    while now < START_MS + hours * HOUR_MS {
        now += rng.gen_range(100..400);
        price = (price + Decimal::new(rng.gen_range(-6..=6), 2)).max(dec!(10));
        let side = if rng.gen_bool(0.5) {
            Side::Buy
        } else {
            Side::Sell
        };
        trades.push(Trade::new(now, price, dec!(5000), side).expect("valid trade"));
    }
    trades
}

fn account() -> BacktestConfig {
    BacktestConfig {
        taker_fee_pct: dec!(0.008),
        maker_fee_pct: dec!(0.004),
        funding_rate_pct: Decimal::ZERO,
        resting_maker_exits: true,
        ..BacktestConfig::default()
    }
}

async fn simulate(tape: &[Trade], strategy: OneShot) -> Vec<ClosedTrade> {
    let backtest = account();
    let config = TickSimulationConfig {
        backtest,
        symbol: "BTCUSDT".to_string(),
        latency_ms: LATENCY_MS,
        funding: FundingSchedule::constant(backtest.funding_rate_pct),
    };
    let mut simulation =
        backtest::wiring::tick_simulation(config, strategy).expect("tick simulation builds");
    for trade in tape {
        let step = simulation.on_trade(trade).await;
        for event in step.events.iter() {
            if std::env::var_os("PARITY_DEBUG").is_some() {
                eprintln!("{} {event:?}", trade.timestamp);
            }
        }
    }
    simulation.finish().1
}

fn reason(kind: ExitKind) -> &'static str {
    match kind {
        ExitKind::StopLoss => "StopLoss",
        ExitKind::TakeProfit => "TakeProfit",
        ExitKind::TimeBarrier => "TimeBarrier",
    }
}

#[tokio::test]
async fn the_label_and_the_simulated_trade_agree() {
    let rules = LabelRules {
        latency_ms: LATENCY_MS,
        taker_fee: account().taker_fee_pct,
        maker_fee: Some(account().maker_fee_pct),
    };
    // Short horizons so every trade closes inside the tape.
    let presets = [
        TradePreset {
            name: "tight",
            stop_atr: dec!(1),
            take_profit_atr: dec!(1.5),
            horizon_ms: HOUR_MS,
        },
        TradePreset {
            name: "wide",
            stop_atr: dec!(2),
            take_profit_atr: dec!(5),
            horizon_ms: HOUR_MS / 2,
        },
    ];
    let mut compared = 0;
    let mut kinds = std::collections::BTreeSet::new();
    let mut counts = std::collections::BTreeMap::new();
    for seed in 0..12 {
        let tape = tape(seed, 4);
        for preset in &presets {
            let decide_ms = START_MS + HOUR_MS;
            let decision = tape
                .iter()
                .find(|trade| trade.timestamp >= decide_ms)
                .expect("a decision trade");
            let label = label_long(&tape, decision.timestamp, ATR, preset, &rules).unwrap();
            let strategy = OneShot {
                decide_ms,
                preset: preset.clone(),
                signalled: false,
            };
            let trades = simulate(&tape, strategy).await;
            let LabelOutcome::Resolved(label) = label else {
                assert!(trades.is_empty(), "seed {seed} {}: {trades:?}", preset.name);
                continue;
            };
            assert_eq!(trades.len(), 1, "seed {seed} {}: {trades:?}", preset.name);
            let sim = &trades[0];
            let context = format!("seed {seed} preset {}", preset.name);
            assert_eq!(sim.entry_time, label.entry_ms, "{context}: entry time");
            assert_eq!(sim.entry_price, label.entry_price, "{context}: entry price");
            assert_eq!(sim.exit_time, label.exit_ms, "{context}: exit time");
            assert_eq!(sim.exit_price, label.exit_price, "{context}: exit price");
            assert_eq!(sim.exit_reason, reason(label.exit_kind), "{context}");
            let notional = sim.entry_price * sim.quantity;
            let simulated_return = sim.pnl_net / notional;
            assert!(
                (simulated_return - label.net_return).abs() < dec!(0.000001),
                "{context}: simulated {simulated_return} vs label {}",
                label.net_return
            );
            assert_eq!(sim.pnl_net > Decimal::ZERO, label.viable, "{context}");
            kinds.insert(label.exit_kind as u8);
            *counts.entry(reason(label.exit_kind)).or_insert(0usize) += 1;
            compared += 1;
        }
    }
    println!("compared {compared} trades: {counts:?}");
    assert!(compared >= 12, "only {compared} trades were compared");
    assert!(
        kinds.len() >= 2,
        "the tapes exercised {} exit kinds, so the comparison is too narrow",
        kinds.len()
    );
}
