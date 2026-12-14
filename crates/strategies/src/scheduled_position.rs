//! Scheduled position: holds the position a precomputed calendar asks for.
//!
//! A trained model (see the `hrl` crate) cannot live in this crate, so it hands its decisions
//! over as plain data: a calendar of `(timestamp, long)` steps. From the first trade at or after
//! a step the strategy wants to be long or flat as the step says. It enters with a market order
//! and leaves on a signal exit, so the simulator charges the real fees, spread, latency and
//! funding on every change of position. It never decides anything itself.
//!
//! Sizing: the entry carries a wide catastrophic stop at `stop_fraction` of the price and a risk
//! fraction of the same size. The gate then sizes `equity * risk / stop distance = equity / price`
//! units, a full-notional long at one-times leverage (the 0/1 position of the paper).

use domain::{DomainError, OrderIntent, Side};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

use crate::strategy::{
    Decision, FeatureExtractor, HyperparameterSpace, MarketEvent, MarketType, OptimizableStrategy,
    Strategy, StrategyView,
};

const HOUR_MS: i64 = 3_600_000;

/// One step of the calendar: from `at_ms` on, the target is long or flat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleStep {
    /// First instant (Unix ms) the step holds.
    pub at_ms: i64,
    /// `true` to hold a long position, `false` to be flat.
    pub long: bool,
}

/// The calendar the strategy follows. It is data, not a rule, so it is frozen across candidates.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScheduleShared {
    /// Steps in strictly increasing time order; before the first one the target is flat.
    pub steps: Vec<ScheduleStep>,
}

impl ScheduleShared {
    fn validate(&self) -> Result<(), DomainError> {
        match self.steps.windows(2).find(|w| w[1].at_ms <= w[0].at_ms) {
            Some(pair) => Err(DomainError::InvalidThreshold(format!(
                "calendar steps must be strictly increasing, got {} then {}",
                pair[0].at_ms, pair[1].at_ms
            ))),
            None => Ok(()),
        }
    }
}

/// What the strategy searches: only the safety barriers; the calendar decides everything else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScheduleConfig {
    /// Distance of the catastrophic stop as a fraction of the entry price, in `(0, 1)`.
    pub stop_fraction: Decimal,
    /// Longest a position is held before the time barrier closes it, in hours. The strategy
    /// enters again if the calendar still asks for a long position.
    pub max_hold_hours: i64,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            stop_fraction: dec!(0.5),
            max_hold_hours: 24 * 30,
        }
    }
}

impl std::fmt::Display for ScheduleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stop {} of price, hold at most {} h",
            self.stop_fraction, self.max_hold_hours
        )
    }
}

/// Search space of [`ScheduleConfig`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleSpace {
    /// Catastrophic stop fractions.
    pub stop_fractions: Vec<Decimal>,
    /// Time barriers in hours.
    pub max_hold_hours: Vec<i64>,
}

impl Default for ScheduleSpace {
    fn default() -> Self {
        Self {
            stop_fractions: vec![dec!(0.3), dec!(0.5)],
            max_hold_hours: vec![24 * 30],
        }
    }
}

impl HyperparameterSpace for ScheduleSpace {
    type Config = ScheduleConfig;

    fn generate_candidates(&self, max_candidates: usize) -> Vec<ScheduleConfig> {
        let mut out = Vec::new();
        for stop in &self.stop_fractions {
            for hold in &self.max_hold_hours {
                out.push(ScheduleConfig {
                    stop_fraction: *stop,
                    max_hold_hours: *hold,
                });
            }
        }
        out.truncate(max_candidates);
        out
    }

    fn perturb_neighbors(&self, base: &ScheduleConfig) -> Vec<ScheduleConfig> {
        vec![
            ScheduleConfig {
                stop_fraction: (base.stop_fraction - dec!(0.1)).max(dec!(0.1)),
                ..base.clone()
            },
            ScheduleConfig {
                stop_fraction: (base.stop_fraction + dec!(0.1)).min(dec!(0.9)),
                ..base.clone()
            },
        ]
    }
}

/// What the calendar asks for at one trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleSample {
    /// Timestamp of the trade (Unix ms).
    pub time_ms: i64,
    /// Price of the trade.
    pub price: Decimal,
    /// Whether the calendar wants a long position now.
    pub long: bool,
}

/// The frozen first stage: walks the calendar alongside the tape.
#[derive(Debug, Clone)]
pub struct ScheduleExtractor {
    steps: Vec<ScheduleStep>,
    next: usize,
    target: Option<bool>,
}

impl ScheduleExtractor {
    fn new(shared: &ScheduleShared) -> Result<Self, DomainError> {
        shared.validate()?;
        Ok(Self {
            steps: shared.steps.clone(),
            next: 0,
            target: None,
        })
    }
}

impl FeatureExtractor for ScheduleExtractor {
    type Features = ScheduleSample;

    fn on_event(&mut self, event: &MarketEvent<'_>) -> Option<ScheduleSample> {
        let MarketEvent::Trade { trade, .. } = event else {
            return None;
        };
        while let Some(step) = self.steps.get(self.next) {
            if step.at_ms > trade.timestamp {
                break;
            }
            self.target = Some(step.long);
            self.next += 1;
        }
        self.target.map(|long| ScheduleSample {
            time_ms: trade.timestamp,
            price: trade.price,
            long,
        })
    }

    fn reset(&mut self) {
        self.next = 0;
        self.target = None;
    }
}

/// Follows a calendar of target positions.
#[derive(Debug, Clone)]
pub struct ScheduledPosition {
    extractor: ScheduleExtractor,
    config: ScheduleConfig,
    entries: u64,
    exits: u64,
}

impl Strategy for ScheduledPosition {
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
        self.entries = 0;
        self.exits = 0;
    }

    fn audit(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "entries_requested": self.entries,
            "exits_requested": self.exits,
        }))
    }
}

impl OptimizableStrategy for ScheduledPosition {
    type SharedConfig = ScheduleShared;
    type Config = ScheduleConfig;
    type Space = ScheduleSpace;
    type Extractor = ScheduleExtractor;

    fn id() -> &'static str {
        "scheduled_position"
    }

    fn from_config(shared: &ScheduleShared, config: ScheduleConfig) -> Result<Self, DomainError> {
        if config.stop_fraction <= Decimal::ZERO
            || config.stop_fraction >= Decimal::ONE
            || config.max_hold_hours <= 0
        {
            return Err(DomainError::InvalidThreshold(config.to_string()));
        }
        Ok(Self {
            extractor: ScheduleExtractor::new(shared)?,
            config,
            entries: 0,
            exits: 0,
        })
    }

    fn extractor(shared: &ScheduleShared) -> Result<ScheduleExtractor, DomainError> {
        ScheduleExtractor::new(shared)
    }

    fn on_features(
        &mut self,
        sample: &ScheduleSample,
        view: &StrategyView,
        out: &mut Vec<Decision>,
    ) {
        match (sample.long, view.position.is_some(), view.entry_pending) {
            (true, false, false) => {
                let stop = sample.price * self.config.stop_fraction;
                let intent = OrderIntent::with_risk(
                    sample.time_ms,
                    Side::Buy,
                    sample.price,
                    sample.price - stop,
                    sample.price + stop,
                    self.config.max_hold_hours * HOUR_MS,
                    Some(self.config.stop_fraction),
                );
                if let Ok(intent) = intent {
                    self.entries += 1;
                    out.push(Decision::Enter(intent));
                }
            }
            (false, true, _) => {
                self.exits += 1;
                out.push(Decision::exit());
            }
            _ => {}
        }
    }

    fn default_space() -> ScheduleSpace {
        ScheduleSpace::default()
    }

    /// The calendar is read from the first trade.
    fn warm_up_ms(_shared: &ScheduleShared) -> i64 {
        0
    }

    /// A calendar is data produced elsewhere, so a run must supply it.
    fn requires_shared_config() -> bool {
        true
    }

    /// Alternating half-hour steps over the contract's synthetic tape.
    fn contract_fixture() -> Option<(ScheduleShared, ScheduleConfig)> {
        let steps = (0..40)
            .map(|k| ScheduleStep {
                at_ms: 1_700_000_000_000 + k * 1_800_000,
                long: k % 2 == 0,
            })
            .collect();
        Some((ScheduleShared { steps }, ScheduleConfig::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::{InstrumentId, PositionSide, PositionView, Trade};

    fn shared() -> ScheduleShared {
        ScheduleShared {
            steps: vec![
                ScheduleStep {
                    at_ms: 1_000,
                    long: true,
                },
                ScheduleStep {
                    at_ms: 5_000,
                    long: false,
                },
            ],
        }
    }

    fn open_long() -> StrategyView<'static> {
        StrategyView {
            position: Some(PositionView {
                side: PositionSide::Long,
                quantity: dec!(1),
                entry_price: dec!(100),
            }),
            ..StrategyView::FLAT
        }
    }

    fn decide(strategy: &mut ScheduledPosition, ts: i64, view: &StrategyView) -> Vec<Decision> {
        let id = InstrumentId::from_static("TEST");
        let trade = Trade::new(ts, dec!(100), dec!(1), Side::Buy).unwrap();
        let mut out = Vec::new();
        strategy.on_event(&MarketEvent::trade(&id, &trade), view, &mut out);
        out
    }

    #[test]
    fn it_is_flat_until_the_first_step() {
        let mut strategy =
            ScheduledPosition::from_config(&shared(), ScheduleConfig::default()).unwrap();
        assert!(decide(&mut strategy, 999, &StrategyView::FLAT).is_empty());
    }

    #[test]
    fn it_enters_on_the_first_trade_at_or_after_a_long_step_and_never_before() {
        let mut strategy =
            ScheduledPosition::from_config(&shared(), ScheduleConfig::default()).unwrap();
        let out = decide(&mut strategy, 1_000, &StrategyView::FLAT);
        let [Decision::Enter(intent)] = &out[..] else {
            panic!("one entry expected, got {out:?}");
        };
        assert_eq!(intent.side, Side::Buy);
        assert_eq!(intent.price, dec!(100));
        assert_eq!(intent.stop_loss, dec!(50));
        // Risk equal to the stop distance in price terms sizes one full unit of equity.
        assert_eq!(intent.risk_fraction, Some(dec!(0.5)));
    }

    #[test]
    fn it_waits_while_an_entry_is_pending_or_a_position_is_open() {
        let mut strategy =
            ScheduledPosition::from_config(&shared(), ScheduleConfig::default()).unwrap();
        let pending = StrategyView {
            entry_pending: true,
            ..StrategyView::FLAT
        };
        assert!(decide(&mut strategy, 2_000, &pending).is_empty());
        assert!(decide(&mut strategy, 3_000, &open_long()).is_empty());
    }

    #[test]
    fn it_exits_on_a_flat_step_only_while_a_position_is_open() {
        let mut strategy =
            ScheduledPosition::from_config(&shared(), ScheduleConfig::default()).unwrap();
        assert!(decide(&mut strategy, 5_000, &StrategyView::FLAT).is_empty());
        let out = decide(&mut strategy, 6_000, &open_long());
        assert!(matches!(&out[..], [Decision::Exit { instrument: None }]));
    }

    #[test]
    fn an_unordered_calendar_is_rejected() {
        let bad = ScheduleShared {
            steps: vec![
                ScheduleStep {
                    at_ms: 5,
                    long: true,
                },
                ScheduleStep {
                    at_ms: 5,
                    long: false,
                },
            ],
        };
        assert!(ScheduledPosition::from_config(&bad, ScheduleConfig::default()).is_err());
    }

    #[test]
    fn a_stop_outside_the_open_unit_interval_is_rejected() {
        for stop in [dec!(0), dec!(1), dec!(-0.2)] {
            let config = ScheduleConfig {
                stop_fraction: stop,
                ..ScheduleConfig::default()
            };
            assert!(ScheduledPosition::from_config(&shared(), config).is_err());
        }
    }
}
