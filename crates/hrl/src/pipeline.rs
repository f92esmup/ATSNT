//! One experiment end to end: regimes, experts, manager, evaluation.
//!
//! The binary hands over a dataset and the row ranges of the three windows; the pipeline trains
//! every requested variant and returns the greedy policy of each as plain data: the position held
//! after every decision, the paper-accounting metrics and the action calendar the tick simulation
//! replays. No burn type crosses this boundary.

use std::ops::Range;

use burn::prelude::*;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use rand_chacha::ChaCha12Rng;

use crate::config::HrlConfig;
use crate::data::{Dataset, Features, Standardizer};
use crate::demo::demo_q;
use crate::error::HrlError;
use crate::nets::Expert;
use crate::nets::Manager;
use crate::policy::{
    expert_q, manager_q, paper_metrics, rollout, ExpertTable, PaperMetrics, Q_PER_ROW,
};
use crate::regimes::{decompose_regimes, RegimeConfig, EXPERTS};
use crate::train::{fit_expert, init_expert, train_manager, Hooks, Material, Monitor};

/// Row ranges of the three windows of a dataset.
#[derive(Debug, Clone)]
pub struct Split {
    /// Rows the agents learn from.
    pub train: Range<usize>,
    /// Rows the settings are chosen on.
    pub validation: Range<usize>,
    /// Rows read once, with everything frozen; `None` while the settings are still being chosen.
    pub test: Option<Range<usize>>,
}

/// The agents compared in the experiments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Variant {
    /// MAD regimes, observer and memory.
    Full,
    /// Experts trained on random subsets of the same sizes instead of MAD regimes.
    NoMad,
    /// The agents read no frequency-domain observer.
    NoObserver,
    /// The manager trains without the memory and coordination losses.
    NoMemory,
    /// One expert on the whole training window with the budget of the six.
    SingleAgent,
    /// Long from the first decision to the last.
    BuyAndHold,
}

impl Variant {
    /// Every variant, in the order they are reported.
    pub const ALL: [Variant; 6] = [
        Variant::Full,
        Variant::NoMad,
        Variant::NoObserver,
        Variant::NoMemory,
        Variant::SingleAgent,
        Variant::BuyAndHold,
    ];

    /// The name used in reports and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Variant::Full => "full",
            Variant::NoMad => "no_mad",
            Variant::NoObserver => "no_observer",
            Variant::NoMemory => "no_memory",
            Variant::SingleAgent => "single_agent",
            Variant::BuyAndHold => "buy_and_hold",
        }
    }

    /// The variant called `name`, if there is one.
    pub fn parse(name: &str) -> Option<Variant> {
        Self::ALL.into_iter().find(|v| v.name() == name)
    }
}

/// What one variant did on one window.
#[derive(Debug, Clone)]
pub struct Evaluation {
    /// Decision rows, in time order.
    pub rows: Vec<usize>,
    /// Position held after each decision (1 long, 0 flat).
    pub held: Vec<u8>,
    /// Metrics under the paper's accounting.
    pub metrics: PaperMetrics,
}

impl Evaluation {
    /// The calendar of target positions: `(decision time, long)` wherever the target changes, and
    /// a flat step wherever consecutive decisions are not consecutive minutes.
    pub fn calendar(&self, ts: &[i64]) -> Vec<(i64, bool)> {
        let mut steps: Vec<(i64, bool)> = Vec::new();
        let mut target = false;
        let mut previous: Option<usize> = None;
        for (&row, &held) in self.rows.iter().zip(&self.held) {
            if previous.is_some_and(|p| p + 1 != row) {
                target = false;
            }
            previous = Some(row);
            let wants = held == 1;
            if steps.is_empty() && !wants {
                target = false;
                continue;
            }
            if wants != target || steps.is_empty() {
                steps.push((ts[row], wants));
                target = wants;
            }
        }
        steps
    }
}

/// The results of one variant.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// Which variant.
    pub variant: Variant,
    /// Validation window.
    pub validation: Evaluation,
    /// Test window, when it was asked for.
    pub test: Option<Evaluation>,
}

/// Everything a run needs.
pub struct Experiment<'a> {
    /// The parsed dataset.
    pub data: &'a Dataset,
    /// Window row ranges.
    pub split: Split,
    /// Agent settings.
    pub config: HrlConfig,
    /// Regime decomposition settings.
    pub regimes: RegimeConfig,
}

fn buy_and_hold(features: &Features, rows: &[usize], fee: f64) -> Evaluation {
    let held = vec![1u8; rows.len()];
    Evaluation {
        rows: rows.to_vec(),
        metrics: paper_metrics(features, rows, &held, fee),
        held,
    }
}

fn score(features: &Features, rows: Vec<usize>, q: &[f32], fee: f64) -> Evaluation {
    let held = rollout(q, &rows, features);
    Evaluation {
        metrics: paper_metrics(features, &rows, &held, fee),
        held,
        rows,
    }
}

/// Minutes in the blocks that score a checkpoint.
const BLOCK_MINUTES: usize = 1440;

/// Rows that score a checkpoint: `blocks` runs of one day, evenly spread over the validation rows.
fn validation_sample(rows: &[usize], blocks: usize) -> Vec<usize> {
    if blocks == 0 || rows.len() <= BLOCK_MINUTES {
        return rows.to_vec();
    }
    let stride = (rows.len() - BLOCK_MINUTES) / blocks.saturating_sub(1).max(1);
    let mut sample: Vec<usize> = (0..blocks)
        .flat_map(|b| {
            let start = (b * stride).min(rows.len() - BLOCK_MINUTES);
            rows[start..start + BLOCK_MINUTES].iter().copied()
        })
        .collect();
    sample.sort_unstable();
    sample.dedup();
    sample
}

/// Total return of an expert's greedy policy on `sample`, the score of a checkpoint.
fn expert_score(
    expert: &Expert,
    features: &Features,
    sample: &[usize],
    config: &HrlConfig,
    device: &Device,
) -> Result<f64, HrlError> {
    let q = expert_q(expert, features, sample, config, device)?;
    let held = rollout(&q, sample, features);
    Ok(paper_metrics(features, sample, &held, config.fee).trr)
}

impl Experiment<'_> {
    /// Trains and evaluates `variants` (each once), reporting progress through `log`.
    pub fn run(
        &self,
        variants: &[Variant],
        log: &mut dyn FnMut(String),
    ) -> Result<Vec<Outcome>, HrlError> {
        self.config.validate()?;
        let config = &self.config;
        let device = Device::flex().autodiff();
        let standardizer = Standardizer::fit(self.data, self.split.train.clone())?;
        let features = Features::new(self.data, &standardizer, config);
        let demo = demo_q(&features, config);
        let material = Material {
            features: &features,
            demo: &demo,
        };
        let train_rows = features.valid_rows(self.split.train.clone());
        let validation_rows = features.valid_rows(self.split.validation.clone());
        let sample = validation_sample(&validation_rows, config.validation_blocks);
        let test_rows = self
            .split
            .test
            .clone()
            .map(|range| features.valid_rows(range));
        log(format!(
            "rows: train {} validation {} test {}",
            train_rows.len(),
            validation_rows.len(),
            test_rows.as_ref().map_or(0, Vec::len)
        ));

        let wants = |variant: Variant| variants.contains(&variant);
        let needs_mad = [
            Variant::Full,
            Variant::NoMemory,
            Variant::NoMad,
            Variant::NoObserver,
        ]
        .into_iter()
        .any(wants);
        let regimes = needs_mad.then(|| {
            let started = std::time::Instant::now();
            let regimes = decompose_regimes(
                self.data,
                self.split.train.clone(),
                &self.regimes,
                config.seed,
            );
            log(format!(
                "MAD segments (trend, volatility, liquidity): {:?}, {:.1}s",
                regimes.segments,
                started.elapsed().as_secs_f64()
            ));
            regimes
        });

        let mut outcomes = Vec::new();
        let mut full_experts: Option<Vec<Expert>> = None;
        for &variant in variants {
            let started = std::time::Instant::now();
            log(format!("== {} ==", variant.name()));
            let outcome = match variant {
                Variant::BuyAndHold => Outcome {
                    variant,
                    validation: buy_and_hold(&features, &validation_rows, config.fee),
                    test: test_rows
                        .as_ref()
                        .map(|rows| buy_and_hold(&features, rows, config.fee)),
                },
                Variant::SingleAgent => {
                    let single = HrlConfig {
                        expert_steps: config.expert_steps * EXPERTS / 2,
                        ..config.clone()
                    };
                    let seed = config.seed + 500;
                    let mut score_it =
                        |e: &Expert| expert_score(e, &features, &sample, &single, &device);
                    let monitor = (config.checkpoint_every > 0).then_some(Monitor {
                        every: config.checkpoint_every,
                        score: &mut score_it,
                    });
                    let initial = init_expert(&single, seed, &device);
                    let expert = fit_expert(
                        material,
                        &train_rows,
                        &single,
                        seed,
                        &device,
                        initial,
                        Hooks {
                            log: &mut *log,
                            monitor,
                        },
                    )?;
                    let evaluate = |rows: &[usize]| -> Result<Evaluation, HrlError> {
                        let q = expert_q(&expert, &features, rows, config, &device)?;
                        Ok(score(&features, rows.to_vec(), &q, config.fee))
                    };
                    Outcome {
                        variant,
                        validation: evaluate(&validation_rows)?,
                        test: test_rows.as_deref().map(evaluate).transpose()?,
                    }
                }
                _ => {
                    let agent_config = HrlConfig {
                        use_observer: variant != Variant::NoObserver,
                        memory_weight: if variant == Variant::NoMemory {
                            0.0
                        } else {
                            config.memory_weight
                        },
                        coordination_weight: if variant == Variant::NoMemory {
                            0.0
                        } else {
                            config.coordination_weight
                        },
                        ..config.clone()
                    };
                    let experts_owned;
                    let experts: &[Expert] = match variant {
                        Variant::NoMemory if full_experts.is_some() => {
                            full_experts.as_deref().unwrap_or_default()
                        }
                        _ => {
                            experts_owned = self.train_experts(
                                variant,
                                regimes.as_ref(),
                                &train_rows,
                                &agent_config,
                                material,
                                &sample,
                                &device,
                                log,
                            )?;
                            if variant == Variant::Full {
                                full_experts = Some(experts_owned.clone());
                            }
                            &experts_owned
                        }
                    };
                    let pool = pool_rows(&train_rows, config.manager_pool);
                    let mut table_rows: Vec<usize> =
                        pool.iter().flat_map(|&r| [r, r + 1]).collect();
                    table_rows.sort_unstable();
                    table_rows.dedup();
                    let table =
                        ExpertTable::build(experts, &features, table_rows, &agent_config, &device)?;
                    let sample_table = ExpertTable::build(
                        experts,
                        &features,
                        sample.clone(),
                        &agent_config,
                        &device,
                    )?;
                    let mut score_it = |m: &Manager| -> Result<f64, HrlError> {
                        let q = manager_q(m, &sample_table, &features, &agent_config, &device)?;
                        let held = rollout(&q, &sample, &features);
                        Ok(paper_metrics(&features, &sample, &held, config.fee).trr)
                    };
                    let monitor = (config.checkpoint_every > 0).then_some(Monitor {
                        every: config.checkpoint_every,
                        score: &mut score_it,
                    });
                    let manager = train_manager(
                        material,
                        &pool,
                        &table,
                        &agent_config,
                        config.seed + 100,
                        &device,
                        Hooks {
                            log: &mut *log,
                            monitor,
                        },
                    )?;
                    let evaluate = |rows: &[usize]| -> Result<Evaluation, HrlError> {
                        let table = ExpertTable::build(
                            experts,
                            &features,
                            rows.to_vec(),
                            &agent_config,
                            &device,
                        )?;
                        let q = manager_q(&manager, &table, &features, &agent_config, &device)?;
                        debug_assert_eq!(q.len(), rows.len() * Q_PER_ROW);
                        Ok(score(&features, rows.to_vec(), &q, config.fee))
                    };
                    Outcome {
                        variant,
                        validation: evaluate(&validation_rows)?,
                        test: test_rows.as_deref().map(evaluate).transpose()?,
                    }
                }
            };
            log(format!(
                "{}: validation TRR {:+.4} ASR {:.2} trades {} ({:.0}s)",
                variant.name(),
                outcome.validation.metrics.trr,
                outcome.validation.metrics.asr,
                outcome.validation.metrics.trades,
                started.elapsed().as_secs_f64()
            ));
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    /// Trains the six experts, one thread each. Their weights are initialised one after another
    /// (the generator is process-wide), so a seed still gives the same experts.
    #[allow(clippy::too_many_arguments)]
    fn train_experts(
        &self,
        variant: Variant,
        regimes: Option<&crate::regimes::Regimes>,
        train_rows: &[usize],
        config: &HrlConfig,
        material: Material<'_>,
        sample: &[usize],
        device: &Device,
        log: &mut dyn FnMut(String),
    ) -> Result<Vec<Expert>, HrlError> {
        let mut rng = ChaCha12Rng::seed_from_u64(self.config.seed + 900);
        let mut subsets = Vec::with_capacity(EXPERTS);
        for e in 0..EXPERTS {
            let subset = match (variant, regimes) {
                (Variant::NoMad, Some(regimes)) => {
                    let size = regimes.subset(e, train_rows).len();
                    let mut shuffled = train_rows.to_vec();
                    shuffled.shuffle(&mut rng);
                    shuffled.truncate(size);
                    shuffled.sort_unstable();
                    shuffled
                }
                (Variant::NoObserver, _) => {
                    // The ablation keeps MAD's subsets: only the observer changes.
                    let regimes = regimes.ok_or_else(|| {
                        HrlError::Config("the no_observer variant needs the regimes".to_string())
                    })?;
                    regimes.subset(e, train_rows)
                }
                (_, Some(regimes)) => regimes.subset(e, train_rows),
                (_, None) => train_rows.to_vec(),
            };
            log(format!("expert {e}: {} training rows", subset.len()));
            subsets.push(subset);
        }
        let initial: Vec<Expert> = (0..EXPERTS)
            .map(|e| init_expert(config, config.seed + e as u64, device))
            .collect();
        let Material { features, demo } = material;
        let results: Vec<Result<(Expert, Vec<String>), HrlError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = initial
                .into_iter()
                .zip(&subsets)
                .enumerate()
                .map(|(e, (expert, subset))| {
                    let device = device.clone();
                    scope.spawn(move || {
                        let mut lines = Vec::new();
                        let mut push = |line: String| lines.push(format!("expert {e}:{line}"));
                        let mut score_it =
                            |m: &Expert| expert_score(m, features, sample, config, &device);
                        let monitor = (config.checkpoint_every > 0).then_some(Monitor {
                            every: config.checkpoint_every,
                            score: &mut score_it,
                        });
                        let trained = fit_expert(
                            Material { features, demo },
                            subset,
                            config,
                            config.seed + e as u64,
                            &device,
                            expert,
                            Hooks {
                                log: &mut push,
                                monitor,
                            },
                        )?;
                        Ok((trained, lines))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(HrlError::Model("an expert thread panicked".to_string()))
                    })
                })
                .collect()
        });
        let mut experts = Vec::with_capacity(EXPERTS);
        for result in results {
            let (expert, lines) = result?;
            for line in lines {
                log(line);
            }
            experts.push(expert);
        }
        Ok(experts)
    }
}

/// At most `limit` rows spread evenly over `rows`.
fn pool_rows(rows: &[usize], limit: usize) -> Vec<usize> {
    let step = rows.len().div_ceil(limit.max(1)).max(1);
    rows.iter().step_by(step).copied().collect()
}
