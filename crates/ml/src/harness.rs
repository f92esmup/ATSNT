//! The validation run: purged walk-forward and CPCV over a grid of configurations, baselines,
//! calibration, PBO and the pre-registered acceptance checks.
//!
//! Everything here reads the training period only. The primary configuration is fixed in advance
//! (the test never selects it); the rest of the grid exists to count the trials honestly for the
//! deflated Sharpe ratio and the probability of backtest overfitting.

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::dataset::{TrainingSet, MODEL_FEATURE_COUNT};
use crate::error::MlError;
use crate::metrics::{auc, brier, logloss, reliability, ReliabilityBin};
use crate::model::{train, GbdtParams};
use crate::pbo::probability_of_backtest_overfitting;
use crate::rng::SplitMix64;
use crate::selection::{choose_threshold, inner_oof, mean_return, simulate_trades};
use crate::validation::{cpcv, walk_forward, Split};
use domain::analytics::FEATURE_COUNT;

const HOUR_MS: i64 = 3_600_000;

/// Shuffles behind the diagnostic spread of the shuffled-label baseline.
pub const NULL_SHUFFLES: u64 = 20;

/// Everything the run depends on; it is written into the report.
#[derive(Debug, Clone, Serialize)]
pub struct ValidationConfig {
    /// History before the first walk-forward test block, in hours.
    pub initial_hours: i64,
    /// Walk-forward test blocks.
    pub wf_blocks: usize,
    /// CPCV groups.
    pub cpcv_groups: usize,
    /// CPCV groups held out per split.
    pub cpcv_k: usize,
    /// Purge and embargo around every test interval, in hours.
    pub embargo_hours: i64,
    /// Blocks of the inner walk-forward that picks the threshold.
    pub inner_blocks: usize,
    /// Fewest trades a threshold needs on the inner out-of-fold set.
    pub min_threshold_trades: usize,
    /// The configurations tried; all of them count as trials.
    pub grid: Vec<GbdtParams>,
    /// Index in `grid` of the configuration that is judged. Fixed before any result.
    pub primary: usize,
    /// Seed of the baselines' shuffles and random picks.
    pub seed: u64,
}

impl Default for ValidationConfig {
    fn default() -> Self {
        let mut grid = Vec::new();
        for depth in [2, 3, 4] {
            for learning_rate in [0.03, 0.05, 0.1] {
                grid.push(GbdtParams {
                    iterations: 100,
                    max_depth: depth,
                    learning_rate,
                    early_stopping_rounds: None,
                    ..GbdtParams::default()
                });
            }
        }
        Self {
            initial_hours: 21 * 24,
            wf_blocks: 5,
            cpcv_groups: 6,
            cpcv_k: 2,
            embargo_hours: 96,
            inner_blocks: 3,
            min_threshold_trades: 10,
            grid,
            primary: 4, // depth 3, learning rate 0.05
            seed: 7,
        }
    }
}

/// One walk-forward test block of the primary configuration.
#[derive(Debug, Clone, Serialize)]
pub struct FoldReport {
    /// Block number.
    pub block: usize,
    /// Rows trained on after the purge.
    pub train_rows: usize,
    /// Rows tested.
    pub test_rows: usize,
    /// Threshold chosen without the test; `None` means the policy did not trade.
    pub threshold: Option<f64>,
    /// Out-of-sample AUC.
    pub auc: f64,
    /// Out-of-sample logloss.
    pub logloss: f64,
    /// Out-of-sample Brier score.
    pub brier: f64,
    /// Logloss of a constant at the training base rate, the bar a model must clear.
    pub base_rate_logloss: f64,
    /// Brier score of that constant.
    pub base_rate_brier: f64,
    /// Trades taken at the threshold, one position at a time.
    pub trades: usize,
    /// Mean net return per trade, if any.
    pub mean_return: Option<f64>,
}

/// What each baseline did in one walk-forward block.
#[derive(Debug, Clone, Serialize)]
pub struct BaselineFold {
    /// Block number.
    pub block: usize,
    /// AUC of a booster that sees only the preset columns.
    pub presets_only_auc: f64,
    /// Logloss of that booster.
    pub presets_only_logloss: f64,
    /// AUC of a booster trained on shuffled labels (the first shuffle; the one the check uses).
    pub permuted_auc: f64,
    /// Mean and standard deviation of that AUC over [`NULL_SHUFFLES`] shuffles: how far from 0.5
    /// pure chance wanders on this block. A diagnostic; no check reads it.
    pub permuted_auc_spread: (f64, f64),
    /// Trades of a random pick as frequent as the model's, if the model traded.
    pub random_trades: Option<usize>,
    /// Mean net return of that random pick.
    pub random_mean_return: Option<f64>,
    /// Buying every candle with one preset: `(preset, trades, mean net return)`.
    pub buy_all: Vec<(String, usize, Option<f64>)>,
}

/// One CPCV split of the primary configuration.
#[derive(Debug, Clone, Serialize)]
pub struct CpcvFold {
    /// The held-out groups.
    pub groups: Vec<usize>,
    /// Out-of-sample AUC.
    pub auc: f64,
    /// Trades taken.
    pub trades: usize,
    /// Mean net return per trade, if any.
    pub mean_return: Option<f64>,
}

/// One configuration of the grid, summarised over the walk-forward blocks.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigSummary {
    /// Its parameters.
    pub params: GbdtParams,
    /// Walk-forward trades.
    pub wf_trades: usize,
    /// Mean net return per walk-forward trade.
    pub wf_mean_return: Option<f64>,
    /// Per-trade Sharpe ratio of the walk-forward trades.
    pub wf_sharpe: Option<f64>,
}

/// One acceptance check and whether it held.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    /// What is required.
    pub name: String,
    /// Whether it held.
    pub passed: bool,
    /// The numbers behind the verdict.
    pub detail: String,
}

/// The result of a validation run.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// The settings.
    pub config: ValidationConfig,
    /// Primary configuration, walk-forward blocks.
    pub folds: Vec<FoldReport>,
    /// Baselines, same blocks.
    pub baselines: Vec<BaselineFold>,
    /// Primary configuration, CPCV splits.
    pub cpcv: Vec<CpcvFold>,
    /// Reliability of the pooled out-of-sample predictions of the primary configuration.
    pub calibration: Vec<ReliabilityBin>,
    /// Every configuration of the grid.
    pub configs: Vec<ConfigSummary>,
    /// Net return of every out-of-sample trade of the primary configuration, in time order.
    pub primary_returns: Vec<Decimal>,
    /// Trials counted for the deflated Sharpe ratio: configurations times thresholds.
    pub trials: usize,
    /// Probability of backtest overfitting over the grid, from the CPCV groups.
    pub pbo: Option<f64>,
}

struct SplitEval {
    threshold: Option<f64>,
    probs: Vec<f64>,
    trades: Vec<(usize, Decimal)>,
}

fn evaluate_split(
    set: &TrainingSet,
    split: &Split,
    params: &GbdtParams,
    cfg: &ValidationConfig,
) -> Result<SplitEval, MlError> {
    let oof = inner_oof(
        set,
        &split.train,
        params,
        cfg.inner_blocks,
        cfg.embargo_hours,
    )?;
    let threshold = choose_threshold(set, &oof, cfg.min_threshold_trades);
    let model = train(&set.subset(&split.train)?, params, None)?;
    let probs = model.predict_probabilities(&set.subset(&split.test)?);
    let trades = threshold
        .map(|t| simulate_trades(set, &split.test, &probs, t))
        .unwrap_or_default();
    Ok(SplitEval {
        threshold,
        probs,
        trades,
    })
}

fn labels(set: &TrainingSet, rows: &[usize]) -> Vec<f64> {
    rows.iter().map(|i| set.y[*i]).collect()
}

fn mean_of(values: impl Iterator<Item = f64>) -> Option<f64> {
    let kept: Vec<f64> = values.filter(|v| v.is_finite()).collect();
    (!kept.is_empty()).then(|| kept.iter().sum::<f64>() / kept.len() as f64)
}

/// Per-trade Sharpe ratio (mean over sample standard deviation); `None` without variance.
fn sharpe(returns: &[Decimal]) -> Option<f64> {
    let values: Vec<f64> = returns.iter().filter_map(ToPrimitive::to_f64).collect();
    if values.len() < 2 {
        return None;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (variance > 0.0).then(|| mean / variance.sqrt())
}

/// Runs the whole validation on `set`.
pub fn run(set: &TrainingSet, cfg: &ValidationConfig) -> Result<Report, MlError> {
    if cfg.primary >= cfg.grid.len() {
        return Err(MlError::Training(
            "the primary configuration is not in the grid".into(),
        ));
    }
    let wf = walk_forward(
        set,
        cfg.initial_hours * HOUR_MS,
        cfg.wf_blocks,
        cfg.embargo_hours,
    )?;
    let cv = cpcv(set, cfg.cpcv_groups, cfg.cpcv_k, cfg.embargo_hours)?;

    let mut report = Report {
        config: cfg.clone(),
        folds: Vec::new(),
        baselines: Vec::new(),
        cpcv: Vec::new(),
        calibration: Vec::new(),
        configs: Vec::new(),
        primary_returns: Vec::new(),
        trials: cfg.grid.len() * crate::selection::threshold_grid().len(),
        pbo: None,
    };
    // group_scores[g][c]: mean over the splits that held group g out of that split's mean return
    // in g, with 0 for a split that took no trade there.
    let mut group_scores = vec![vec![0.0; cfg.grid.len()]; cfg.cpcv_groups];

    for (c, params) in cfg.grid.iter().enumerate() {
        let wf_evals: Vec<SplitEval> = wf
            .iter()
            .map(|s| evaluate_split(set, s, params, cfg))
            .collect::<Result<_, _>>()?;
        let mut wf_returns: Vec<(i64, Decimal)> = wf_evals
            .iter()
            .flat_map(|e| e.trades.iter().map(|(row, r)| (set.entry_ms[*row], *r)))
            .collect();
        wf_returns.sort_by_key(|(ms, _)| *ms);
        let returns: Vec<Decimal> = wf_returns.iter().map(|(_, r)| *r).collect();
        let all_trades: Vec<(usize, Decimal)> =
            wf_evals.iter().flat_map(|e| e.trades.clone()).collect();
        report.configs.push(ConfigSummary {
            params: params.clone(),
            wf_trades: returns.len(),
            wf_mean_return: mean_return(&all_trades),
            wf_sharpe: sharpe(&returns),
        });

        let cv_evals: Vec<SplitEval> = cv
            .iter()
            .map(|s| evaluate_split(set, s, params, cfg))
            .collect::<Result<_, _>>()?;
        let mut counts = vec![0_usize; cfg.cpcv_groups];
        for (split, eval) in cv.iter().zip(&cv_evals) {
            for (j, g) in split.groups.iter().enumerate() {
                let (from, to) = split.intervals[j];
                let in_group: Vec<(usize, Decimal)> = eval
                    .trades
                    .iter()
                    .filter(|(row, _)| (from..to).contains(&set.decision_ms[*row]))
                    .copied()
                    .collect();
                group_scores[*g][c] += mean_return(&in_group).unwrap_or(0.0);
                counts[*g] += 1;
            }
        }
        for g in 0..cfg.cpcv_groups {
            if counts[g] > 0 {
                group_scores[g][c] /= counts[g] as f64;
            }
        }

        if c == cfg.primary {
            report.primary_returns = returns;
            primary_details(set, cfg, &wf, &wf_evals, &cv, &cv_evals, &mut report)?;
        }
    }
    // With no trade anywhere every configuration ties at zero and the statistic says nothing.
    let traded = group_scores.iter().flatten().any(|v| *v != 0.0);
    report.pbo = traded
        .then(|| probability_of_backtest_overfitting(&group_scores))
        .flatten();
    Ok(report)
}

fn primary_details(
    set: &TrainingSet,
    cfg: &ValidationConfig,
    wf: &[Split],
    wf_evals: &[SplitEval],
    cv: &[Split],
    cv_evals: &[SplitEval],
    report: &mut Report,
) -> Result<(), MlError> {
    let params = &cfg.grid[cfg.primary];
    let preset_columns: Vec<usize> = (FEATURE_COUNT..MODEL_FEATURE_COUNT).collect();
    let mut pooled_y = Vec::new();
    let mut pooled_p = Vec::new();
    let mut preset_names: Vec<String> = set.preset.clone();
    preset_names.sort();
    preset_names.dedup();

    for (block, (split, eval)) in wf.iter().zip(wf_evals).enumerate() {
        let train_set = set.subset(&split.train)?;
        let test_set = set.subset(&split.test)?;
        let base = train_set.y.iter().sum::<f64>() / train_set.rows as f64;
        let constant = vec![base; test_set.rows];
        report.folds.push(FoldReport {
            block,
            train_rows: split.train.len(),
            test_rows: split.test.len(),
            threshold: eval.threshold,
            auc: auc(&test_set.y, &eval.probs),
            logloss: logloss(&test_set.y, &eval.probs),
            brier: brier(&test_set.y, &eval.probs),
            base_rate_logloss: logloss(&test_set.y, &constant),
            base_rate_brier: brier(&test_set.y, &constant),
            trades: eval.trades.len(),
            mean_return: mean_return(&eval.trades),
        });
        pooled_y.extend(labels(set, &split.test));
        pooled_p.extend(eval.probs.iter().copied());

        // Baselines.
        let only = train(&train_set.keeping_columns(&preset_columns)?, params, None)?;
        let only_probs = only.predict_probabilities(&test_set.keeping_columns(&preset_columns)?);
        let mut null_aucs = Vec::new();
        for k in 0..NULL_SHUFFLES {
            let mut shuffled = train_set.clone();
            SplitMix64::new(cfg.seed + block as u64 + 100 * k).shuffle(&mut shuffled.y);
            let permuted = train(&shuffled, params, None)?;
            null_aucs.push(auc(&test_set.y, &permuted.predict_probabilities(&test_set)));
        }
        let null_mean = null_aucs.iter().sum::<f64>() / null_aucs.len() as f64;
        let null_std = (null_aucs
            .iter()
            .map(|a| (a - null_mean).powi(2))
            .sum::<f64>()
            / (null_aucs.len() as f64 - 1.0))
            .sqrt();

        let (random_trades, random_mean_return) = match eval.threshold {
            Some(threshold) => {
                let selected = eval.probs.iter().filter(|p| **p >= threshold).count();
                let mut rows = split.test.clone();
                SplitMix64::new(cfg.seed + 1000 + block as u64).shuffle(&mut rows);
                rows.truncate(selected);
                let ones = vec![1.0; rows.len()];
                let trades = simulate_trades(set, &rows, &ones, 0.5);
                (Some(trades.len()), mean_return(&trades))
            }
            None => (None, None),
        };
        let buy_all = preset_names
            .iter()
            .map(|name| {
                let rows: Vec<usize> = split
                    .test
                    .iter()
                    .copied()
                    .filter(|i| &set.preset[*i] == name)
                    .collect();
                let trades = simulate_trades(set, &rows, &vec![1.0; rows.len()], 0.5);
                (name.clone(), trades.len(), mean_return(&trades))
            })
            .collect();
        report.baselines.push(BaselineFold {
            block,
            presets_only_auc: auc(&test_set.y, &only_probs),
            presets_only_logloss: logloss(&test_set.y, &only_probs),
            permuted_auc: null_aucs[0],
            permuted_auc_spread: (null_mean, null_std),
            random_trades,
            random_mean_return,
            buy_all,
        });
    }
    report.calibration = reliability(&pooled_y, &pooled_p, 10);
    for (split, eval) in cv.iter().zip(cv_evals) {
        report.cpcv.push(CpcvFold {
            groups: split.groups.clone(),
            auc: auc(&labels(set, &split.test), &eval.probs),
            trades: eval.trades.len(),
            mean_return: mean_return(&eval.trades),
        });
    }
    Ok(())
}

impl Report {
    /// The acceptance checks, fixed before any result was seen. `dsr_p` is the deflated Sharpe
    /// p-value of the primary configuration's out-of-sample trades (computed by the caller, which
    /// owns that statistic); `None` fails the check.
    pub fn checks(&self, dsr_p: Option<f64>) -> Vec<Check> {
        let mean_auc = mean_of(self.folds.iter().map(|f| f.auc));
        let presets_auc = mean_of(self.baselines.iter().map(|b| b.presets_only_auc));
        let permuted_auc = mean_of(self.baselines.iter().map(|b| b.permuted_auc));
        let positive = self
            .folds
            .iter()
            .filter(|f| f.mean_return.is_some_and(|m| m > 0.0))
            .count();
        let needed = (self.folds.len() * 4).div_ceil(5);
        let trades: usize = self.folds.iter().map(|f| f.trades).sum();
        let show = |v: Option<f64>| v.map_or("n/a".to_string(), |v| format!("{v:.4}"));
        vec![
            Check {
                name: "mean out-of-sample AUC above 0.55".into(),
                passed: mean_auc.is_some_and(|a| a > 0.55),
                detail: show(mean_auc),
            },
            Check {
                name: "mean AUC above the presets-only baseline".into(),
                passed: matches!((mean_auc, presets_auc), (Some(a), Some(b)) if a > b),
                detail: format!("{} vs {}", show(mean_auc), show(presets_auc)),
            },
            Check {
                name: format!(
                    "mean net return above zero in at least {needed} of {} blocks",
                    self.folds.len()
                ),
                passed: positive >= needed,
                detail: format!("{positive} blocks"),
            },
            Check {
                name: "at least 30 out-of-sample trades".into(),
                passed: trades >= 30,
                detail: format!("{trades} trades"),
            },
            Check {
                name: "deflated Sharpe ratio p below 0.05".into(),
                passed: dsr_p.is_some_and(|p| p < 0.05),
                detail: show(dsr_p),
            },
            Check {
                name: "probability of backtest overfitting below 0.5".into(),
                passed: self.pbo.is_some_and(|p| p < 0.5),
                detail: show(self.pbo),
            },
            Check {
                name: "shuffled-label model has AUC within 0.5 +/- 0.05".into(),
                passed: permuted_auc.is_some_and(|a| (a - 0.5).abs() <= 0.05),
                detail: show(permuted_auc),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SplitMix64;
    use rust_decimal_macros::dec;

    /// `candles` hourly candles, three presets each. With `signal` the label follows `x0 + x1`
    /// (10 % flipped); without it the label is a coin. A winner pays +3 %, a loser costs 1 %.
    fn synthetic(candles: i64, signal: bool, seed: u64) -> TrainingSet {
        let mut rng = SplitMix64::new(seed);
        let mut rows = Vec::new();
        let mut y = Vec::new();
        let mut decision = Vec::new();
        for c in 0..candles {
            let values: Vec<Decimal> = (0..MODEL_FEATURE_COUNT)
                .map(|_| Decimal::new(rng.below(2000) as i64 - 1000, 3))
                .collect();
            let mut win = if signal {
                values[0] + values[1] > Decimal::ZERO
            } else {
                rng.below(2) == 0
            };
            if signal && rng.below(100) < 10 {
                win = !win;
            }
            for preset in 0..3 {
                let mut row = values.clone();
                for (k, v) in row[FEATURE_COUNT..].iter_mut().enumerate() {
                    *v = Decimal::from(preset + k);
                }
                rows.push(row);
                y.push(if win { 1.0 } else { 0.0 });
                decision.push(c * HOUR_MS);
            }
        }
        let mut set = TrainingSet::from_rows(rows, y.clone(), decision.clone()).unwrap();
        set.entry_ms = decision.iter().map(|d| d + 1_000).collect();
        set.exit_ms = decision.iter().map(|d| d + 2 * HOUR_MS).collect();
        set.net_return = y
            .iter()
            .map(|v| if *v > 0.5 { dec!(0.03) } else { dec!(-0.01) })
            .collect();
        set
    }

    fn small() -> ValidationConfig {
        let grid = [2, 3]
            .into_iter()
            .map(|depth| GbdtParams {
                iterations: 30,
                max_depth: depth,
                early_stopping_rounds: None,
                ..GbdtParams::default()
            })
            .collect();
        ValidationConfig {
            initial_hours: 300,
            wf_blocks: 3,
            embargo_hours: 6,
            min_threshold_trades: 5,
            grid,
            primary: 0,
            ..ValidationConfig::default()
        }
    }

    fn check<'a>(checks: &'a [Check], start: &str) -> &'a Check {
        checks
            .iter()
            .find(|c| c.name.starts_with(start))
            .unwrap_or_else(|| panic!("no check starting {start}"))
    }

    #[test]
    fn real_signal_passes_the_model_checks() {
        let report = run(&synthetic(1000, true, 1), &small()).unwrap();
        let checks = report.checks(Some(0.01));
        for start in [
            "mean out-of-sample AUC",
            "mean AUC above the presets-only",
            "mean net return above zero",
            "at least 30",
            "shuffled-label",
        ] {
            let c = check(&checks, start);
            assert!(c.passed, "{}: {}", c.name, c.detail);
        }
        assert_eq!(report.folds.len(), 3);
        assert_eq!(report.cpcv.len(), 15);
        assert_eq!(report.calibration.len(), 10);
        assert!(report.folds.iter().all(|f| f.threshold.is_some()));
    }

    #[test]
    fn noise_fails_the_skill_check_and_a_missing_dsr_fails() {
        let report = run(&synthetic(1000, false, 2), &small()).unwrap();
        let checks = report.checks(None);
        assert!(!check(&checks, "mean out-of-sample AUC").passed);
        assert!(!check(&checks, "deflated Sharpe").passed);
    }

    #[test]
    fn the_run_is_reproducible_to_the_byte() {
        let set = synthetic(700, true, 3);
        let a = serde_json::to_string(&run(&set, &small()).unwrap()).unwrap();
        let b = serde_json::to_string(&run(&set, &small()).unwrap()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn the_threshold_never_depends_on_the_test_labels() {
        let set = synthetic(800, true, 4);
        let cfg = small();
        let splits = walk_forward(
            &set,
            cfg.initial_hours * HOUR_MS,
            cfg.wf_blocks,
            cfg.embargo_hours,
        )
        .unwrap();
        let params = &cfg.grid[0];
        let before = evaluate_split(&set, &splits[1], params, &cfg).unwrap();
        // Scramble every label and return of the test rows: the choice must not move.
        let mut scrambled = set.clone();
        for row in &splits[1].test {
            scrambled.y[*row] = 1.0 - scrambled.y[*row];
            scrambled.net_return[*row] = dec!(-0.5);
        }
        let after = evaluate_split(&scrambled, &splits[1], params, &cfg).unwrap();
        assert_eq!(before.threshold, after.threshold);
        assert_eq!(before.probs, after.probs);
    }

    #[test]
    fn a_primary_outside_the_grid_is_refused() {
        let cfg = ValidationConfig {
            primary: 99,
            ..small()
        };
        assert!(run(&synthetic(600, true, 5), &cfg).is_err());
    }
}
