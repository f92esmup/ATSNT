//! Reference strategy: an hourly channel breakout with ATR barriers.
//!
//! It is deliberately plain. It exists so the engine, the runners, the registry and the golden
//! tests have a small, fully understood strategy to run, and so a new strategy has a worked
//! example of the two-stage contract ([`FeatureExtractor`] then [`OptimizableStrategy`]). It
//! makes no claim of edge.
//!
//! One hourly bar closes: if its close is above the highest high of the previous `lookback` bars
//! the strategy buys (and, when `allow_short` is set, sells on a close below the lowest low), with
//! a stop and a take profit at multiples of the Wilder ATR and a time barrier.

use std::collections::VecDeque;

use domain::{
    BarAggregator, BarInput, DomainError, OrderIntent, Side, TimeBarAggregator, WilderAtr,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

use crate::strategy::{
    Decision, FeatureExtractor, HyperparameterSpace, MarketEvent, MarketType, OptimizableStrategy,
    Strategy, StrategyView,
};

const HOUR_MS: i64 = 3_600_000;

/// Structure shared by every candidate of a run: what the frozen first stage reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BreakoutShared {
    /// Closed bars of the channel the close must break.
    pub lookback: usize,
    /// Period of the Wilder ATR the barriers are sized in.
    pub atr_period: usize,
    /// Whether a break below the channel sells short (perpetuals only).
    pub allow_short: bool,
    /// Last timestamp (Unix ms) of the data the channel and ATR periods were chosen on. The
    /// reference declares it, as a fitted strategy would, so the runners' guard against
    /// evaluating on calibration data stays exercised.
    pub calibration_end_ms: i64,
}

impl Default for BreakoutShared {
    fn default() -> Self {
        Self {
            lookback: 20,
            atr_period: 14,
            allow_short: false,
            calibration_end_ms: 0,
        }
    }
}

/// What the decision stage searches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BreakoutConfig {
    /// Stop distance in ATR.
    pub stop_atr: Decimal,
    /// Take-profit distance in ATR.
    pub take_profit_atr: Decimal,
    /// Time barrier in hours.
    pub hold_hours: i64,
}

impl Default for BreakoutConfig {
    fn default() -> Self {
        Self {
            stop_atr: dec!(1.5),
            take_profit_atr: dec!(3),
            hold_hours: 48,
        }
    }
}

impl std::fmt::Display for BreakoutConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stop {} ATR, take profit {} ATR, hold {} h",
            self.stop_atr, self.take_profit_atr, self.hold_hours
        )
    }
}

/// Search space of [`BreakoutConfig`]: the grid of its three parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BreakoutSpace {
    /// Stop distances in ATR.
    pub stop_atrs: Vec<Decimal>,
    /// Take-profit distances in ATR.
    pub take_profit_atrs: Vec<Decimal>,
    /// Time barriers in hours.
    pub hold_hours: Vec<i64>,
}

impl Default for BreakoutSpace {
    fn default() -> Self {
        Self {
            stop_atrs: vec![dec!(1), dec!(1.5), dec!(2)],
            take_profit_atrs: vec![dec!(1.5), dec!(3), dec!(4.5)],
            hold_hours: vec![24, 48, 96],
        }
    }
}

impl HyperparameterSpace for BreakoutSpace {
    type Config = BreakoutConfig;

    fn generate_candidates(&self, max_candidates: usize) -> Vec<BreakoutConfig> {
        let mut out = Vec::new();
        for stop in &self.stop_atrs {
            for take in &self.take_profit_atrs {
                for hold in &self.hold_hours {
                    out.push(BreakoutConfig {
                        stop_atr: *stop,
                        take_profit_atr: *take,
                        hold_hours: *hold,
                    });
                }
            }
        }
        out.truncate(max_candidates);
        out
    }

    fn perturb_neighbors(&self, base: &BreakoutConfig) -> Vec<BreakoutConfig> {
        let step = dec!(0.25);
        vec![
            BreakoutConfig {
                stop_atr: (base.stop_atr - step).max(step),
                ..base.clone()
            },
            BreakoutConfig {
                stop_atr: base.stop_atr + step,
                ..base.clone()
            },
            BreakoutConfig {
                take_profit_atr: (base.take_profit_atr - step).max(step),
                ..base.clone()
            },
            BreakoutConfig {
                take_profit_atr: base.take_profit_atr + step,
                ..base.clone()
            },
        ]
    }
}

/// One closed hourly bar read against its channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakoutSample {
    /// Timestamp of the trade that closed the bar (Unix ms).
    pub time_ms: i64,
    /// Close of the bar.
    pub close: Decimal,
    /// Wilder ATR after the bar.
    pub atr: Decimal,
    /// Highest high of the previous `lookback` bars.
    pub channel_high: Decimal,
    /// Lowest low of the previous `lookback` bars.
    pub channel_low: Decimal,
}

/// The frozen first stage: hourly bars, their ATR and their channel.
#[derive(Debug, Clone)]
pub struct BreakoutExtractor {
    lookback: usize,
    bars: TimeBarAggregator,
    atr: WilderAtr,
    window: VecDeque<(Decimal, Decimal)>,
}

impl BreakoutExtractor {
    fn new(shared: &BreakoutShared) -> Result<Self, DomainError> {
        if shared.lookback < 2 {
            return Err(DomainError::InvalidWindowSize(shared.lookback));
        }
        Ok(Self {
            lookback: shared.lookback,
            bars: TimeBarAggregator::new(HOUR_MS)?,
            atr: WilderAtr::new(shared.atr_period)?,
            window: VecDeque::with_capacity(shared.lookback + 1),
        })
    }
}

impl FeatureExtractor for BreakoutExtractor {
    type Features = BreakoutSample;

    fn on_event(&mut self, event: &MarketEvent<'_>) -> Option<BreakoutSample> {
        let MarketEvent::Trade { trade, .. } = event else {
            return None;
        };
        let bar = self.bars.process_trade(trade)?;
        let atr = self.atr.update(&BarInput {
            high: bar.high,
            low: bar.low,
            close: bar.close,
            volume: bar.volume,
        });
        let sample = match (atr, self.window.len() >= self.lookback) {
            (Some(atr), true) => Some(BreakoutSample {
                time_ms: trade.timestamp,
                close: bar.close,
                atr,
                channel_high: self.window.iter().map(|(high, _)| *high).max()?,
                channel_low: self.window.iter().map(|(_, low)| *low).min()?,
            }),
            _ => None,
        };
        self.window.push_back((bar.high, bar.low));
        if self.window.len() > self.lookback {
            self.window.pop_front();
        }
        sample
    }

    fn reset(&mut self) {
        self.bars.reset();
        self.atr.reset();
        self.window.clear();
    }
}

/// The reference breakout strategy.
#[derive(Debug, Clone)]
pub struct ReferenceBreakout {
    extractor: BreakoutExtractor,
    config: BreakoutConfig,
    allow_short: bool,
    breakouts: u64,
}

impl Strategy for ReferenceBreakout {
    fn name(&self) -> &str {
        Self::id()
    }

    fn compatible_market_types(&self) -> &'static [MarketType] {
        &[MarketType::Spot, MarketType::UsdMPerpetual]
    }

    fn on_event(&mut self, event: &MarketEvent<'_>, view: &StrategyView, out: &mut Vec<Decision>) {
        if let Some(sample) = self.extractor.on_event(event) {
            self.on_features(&sample, view, out);
        }
    }

    fn reset(&mut self) {
        self.extractor.reset();
        self.breakouts = 0;
    }

    fn audit(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "breakouts": self.breakouts }))
    }
}

impl OptimizableStrategy for ReferenceBreakout {
    type SharedConfig = BreakoutShared;
    type Config = BreakoutConfig;
    type Space = BreakoutSpace;
    type Extractor = BreakoutExtractor;

    fn id() -> &'static str {
        "reference_breakout"
    }

    fn from_config(shared: &BreakoutShared, config: BreakoutConfig) -> Result<Self, DomainError> {
        if config.stop_atr <= Decimal::ZERO
            || config.take_profit_atr <= Decimal::ZERO
            || config.hold_hours <= 0
        {
            return Err(DomainError::InvalidThreshold(config.to_string()));
        }
        Ok(Self {
            extractor: BreakoutExtractor::new(shared)?,
            config,
            allow_short: shared.allow_short,
            breakouts: 0,
        })
    }

    fn extractor(shared: &BreakoutShared) -> Result<BreakoutExtractor, DomainError> {
        BreakoutExtractor::new(shared)
    }

    fn on_features(
        &mut self,
        sample: &BreakoutSample,
        _view: &StrategyView,
        out: &mut Vec<Decision>,
    ) {
        let side = if sample.close > sample.channel_high {
            Side::Buy
        } else if self.allow_short && sample.close < sample.channel_low {
            Side::Sell
        } else {
            return;
        };
        self.breakouts += 1;
        let stop = sample.atr * self.config.stop_atr;
        let take = sample.atr * self.config.take_profit_atr;
        let (stop_loss, take_profit) = match side {
            Side::Buy => (sample.close - stop, sample.close + take),
            Side::Sell => (sample.close + stop, sample.close - take),
        };
        if let Ok(intent) = OrderIntent::new(
            sample.time_ms,
            side,
            sample.close,
            stop_loss,
            take_profit,
            self.config.hold_hours * HOUR_MS,
        ) {
            out.push(Decision::Enter(intent));
        }
    }

    fn default_space() -> BreakoutSpace {
        BreakoutSpace::default()
    }

    /// The ATR and the channel are warm after `lookback + atr_period + 1` closed hours.
    fn warm_up_ms(shared: &BreakoutShared) -> i64 {
        (shared.lookback + shared.atr_period + 1) as i64 * HOUR_MS
    }

    fn calibration_end_ms(shared: &BreakoutShared) -> Option<i64> {
        Some(shared.calibration_end_ms)
    }

    /// The channel and ATR periods are market-specific, so a run must state them.
    fn requires_shared_config() -> bool {
        true
    }

    /// The contract's synthetic input spans a few hours after the warm-up, so a two-bar channel
    /// is what lets the strategy decide on it.
    fn contract_fixture() -> Option<(BreakoutShared, BreakoutConfig)> {
        Some((
            BreakoutShared {
                lookback: 2,
                atr_period: 2,
                allow_short: true,
                calibration_end_ms: 0,
            },
            BreakoutConfig::default(),
        ))
    }

    /// A spot account cannot sell what it does not hold.
    fn shared_for_market(shared: BreakoutShared, market: MarketType) -> BreakoutShared {
        match market {
            MarketType::Spot => BreakoutShared {
                allow_short: false,
                ..shared
            },
            MarketType::UsdMPerpetual => shared,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::{InstrumentId, Trade};

    fn trade(ts: i64, price: Decimal) -> Trade {
        Trade::new(ts, price, dec!(1), Side::Buy).unwrap()
    }

    #[test]
    fn it_buys_a_close_above_the_channel_and_sets_atr_barriers() {
        let shared = BreakoutShared {
            lookback: 3,
            atr_period: 14,
            allow_short: false,
            calibration_end_ms: 0,
        };
        let mut strategy =
            ReferenceBreakout::from_config(&shared, BreakoutConfig::default()).unwrap();
        let id = InstrumentId::from_static("TEST");
        let mut out = Vec::new();
        // Twenty flat hours warm the ATR and the channel, then a spike closes above it.
        for hour in 0..20 {
            let t = hour * HOUR_MS;
            for (k, p) in [dec!(100), dec!(101), dec!(99), dec!(100)]
                .iter()
                .enumerate()
            {
                let tr = trade(t + k as i64 * 1000, *p);
                strategy.on_event(&MarketEvent::trade(&id, &tr), &StrategyView::FLAT, &mut out);
            }
        }
        assert!(out.is_empty());
        let spike = trade(20 * HOUR_MS, dec!(110));
        strategy.on_event(
            &MarketEvent::trade(&id, &spike),
            &StrategyView::FLAT,
            &mut out,
        );
        let spike_close = trade(21 * HOUR_MS, dec!(110));
        strategy.on_event(
            &MarketEvent::trade(&id, &spike_close),
            &StrategyView::FLAT,
            &mut out,
        );
        let Some(Decision::Enter(intent)) = out.first() else {
            panic!("expected an entry, got {out:?}");
        };
        assert_eq!(intent.side, Side::Buy);
        assert!(intent.stop_loss < intent.price && intent.price < intent.take_profit);
        assert_eq!(intent.deadline_ms - intent.timestamp, 48 * HOUR_MS);
    }

    #[test]
    fn a_non_positive_barrier_is_rejected() {
        let config = BreakoutConfig {
            stop_atr: Decimal::ZERO,
            ..BreakoutConfig::default()
        };
        assert!(ReferenceBreakout::from_config(&BreakoutShared::default(), config).is_err());
    }

    #[test]
    fn the_space_is_bounded_and_perturbs_around_the_base() {
        let space = BreakoutSpace::default();
        assert_eq!(space.generate_candidates(5).len(), 5);
        assert_eq!(space.perturb_neighbors(&BreakoutConfig::default()).len(), 4);
    }
}
