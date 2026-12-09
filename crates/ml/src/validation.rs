//! Time-ordered splits with purge and embargo.
//!
//! A row's label looks ahead until its trade closes (`exit_ms`), so a training row whose window
//! touches the test period would teach the model the answer. Every split here drops from the
//! training side each row whose window, widened by the embargo on both sides, meets a test
//! interval. A candle's presets share one decision time, so they always fall on the same side.

use crate::dataset::TrainingSet;
use crate::error::MlError;

/// Milliseconds in an hour.
const HOUR_MS: i64 = 3_600_000;

/// One train/test division, as row indices into the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    /// Rows to train on, in set order.
    pub train: Vec<usize>,
    /// Rows to test on, in set order.
    pub test: Vec<usize>,
    /// The test groups (CPCV) or the block number (walk-forward), as one-element list.
    pub groups: Vec<usize>,
    /// The test intervals `[from, to)` in decision time.
    pub intervals: Vec<(i64, i64)>,
}

/// Whether the row's look-ahead window, widened by `embargo_ms`, meets one of the intervals.
fn is_purged(set: &TrainingSet, row: usize, intervals: &[(i64, i64)], embargo_ms: i64) -> bool {
    let low = set.decision_ms[row] - embargo_ms;
    let high = set.exit_ms[row] + embargo_ms;
    intervals
        .iter()
        .any(|(from, to)| low < *to && high >= *from)
}

fn in_any(ms: i64, intervals: &[(i64, i64)]) -> bool {
    intervals.iter().any(|(from, to)| ms >= *from && ms < *to)
}

fn time_range(set: &TrainingSet) -> Result<(i64, i64), MlError> {
    let first = set.decision_ms.iter().copied().min();
    let last = set.decision_ms.iter().copied().max();
    match (first, last) {
        (Some(first), Some(last)) => Ok((first, last)),
        _ => Err(MlError::Dataset("no rows to split".into())),
    }
}

fn build(
    set: &TrainingSet,
    intervals: Vec<(i64, i64)>,
    groups: Vec<usize>,
    embargo_ms: i64,
    only_before: Option<i64>,
) -> Result<Split, MlError> {
    let test: Vec<usize> = (0..set.rows)
        .filter(|i| in_any(set.decision_ms[*i], &intervals))
        .collect();
    let train: Vec<usize> = (0..set.rows)
        .filter(|i| !in_any(set.decision_ms[*i], &intervals))
        .filter(|i| only_before.map_or(true, |limit| set.decision_ms[*i] < limit))
        .filter(|i| !is_purged(set, *i, &intervals, embargo_ms))
        .collect();
    if test.is_empty() || train.is_empty() {
        return Err(MlError::Dataset(format!(
            "split {groups:?} has {} train and {} test rows",
            train.len(),
            test.len()
        )));
    }
    Ok(Split {
        train,
        test,
        groups,
        intervals,
    })
}

/// Expanding walk-forward: after `initial_ms` of history the rest of the period is cut into
/// `blocks` equal test blocks; each block trains on everything earlier that the purge leaves.
pub fn walk_forward(
    set: &TrainingSet,
    initial_ms: i64,
    blocks: usize,
    embargo_hours: i64,
) -> Result<Vec<Split>, MlError> {
    let (first, last) = time_range(set)?;
    let start = first + initial_ms;
    let span = last + 1 - start;
    if blocks == 0 || span <= 0 {
        return Err(MlError::Dataset("the period is too short to split".into()));
    }
    let edge = |k: usize| start + span * k as i64 / blocks as i64;
    (0..blocks)
        .map(|k| {
            build(
                set,
                vec![(edge(k), edge(k + 1))],
                vec![k],
                embargo_hours * HOUR_MS,
                Some(edge(k)),
            )
        })
        .collect()
}

/// Combinatorial purged cross-validation: the period is cut into `groups` equal blocks and every
/// choice of `k` of them is a test set, trained on the other blocks after purge and embargo.
pub fn cpcv(
    set: &TrainingSet,
    groups: usize,
    k: usize,
    embargo_hours: i64,
) -> Result<Vec<Split>, MlError> {
    let (first, last) = time_range(set)?;
    let span = last + 1 - first;
    if groups < 2 || k == 0 || k >= groups || span <= 0 {
        return Err(MlError::Dataset("bad CPCV shape".into()));
    }
    let edge = |g: usize| first + span * g as i64 / groups as i64;
    let mut splits = Vec::new();
    let mut chosen = Vec::new();
    combinations(groups, k, 0, &mut chosen, &mut |picked: &[usize]| {
        let intervals = picked.iter().map(|g| (edge(*g), edge(*g + 1))).collect();
        splits.push(build(
            set,
            intervals,
            picked.to_vec(),
            embargo_hours * HOUR_MS,
            None,
        ));
    });
    splits.into_iter().collect()
}

fn combinations(
    n: usize,
    k: usize,
    from: usize,
    chosen: &mut Vec<usize>,
    visit: &mut dyn FnMut(&[usize]),
) {
    if chosen.len() == k {
        visit(chosen);
        return;
    }
    for next in from..n {
        chosen.push(next);
        combinations(n, k, next + 1, chosen, visit);
        chosen.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `candles` hourly candles with three presets each; every trade lasts `hold_hours`.
    fn set(candles: i64, hold_hours: i64) -> TrainingSet {
        let mut decision = Vec::new();
        for c in 0..candles {
            for _ in 0..3 {
                decision.push(c * HOUR_MS);
            }
        }
        let n = decision.len();
        let rows = vec![vec![rust_decimal::Decimal::ZERO; crate::MODEL_FEATURE_COUNT]; n];
        let mut set = TrainingSet::from_rows(rows, vec![0.0; n], decision.clone()).unwrap();
        set.exit_ms = decision.iter().map(|d| d + hold_hours * HOUR_MS).collect();
        set
    }

    fn assert_no_leak(set: &TrainingSet, split: &Split, embargo_hours: i64) {
        for tr in &split.train {
            for te in &split.test {
                let train_window = (
                    set.decision_ms[*tr] - embargo_hours * HOUR_MS,
                    set.exit_ms[*tr] + embargo_hours * HOUR_MS,
                );
                let test_ms = set.decision_ms[*te];
                assert!(
                    !(test_ms >= train_window.0 && test_ms <= train_window.1),
                    "train row {tr} reaches test row {te}"
                );
            }
        }
        assert!(split.train.iter().all(|i| !split.test.contains(i)));
    }

    #[test]
    fn walk_forward_never_trains_near_the_test_block() {
        let set = set(600, 10);
        let splits = walk_forward(&set, 200 * HOUR_MS, 5, 24).unwrap();
        assert_eq!(splits.len(), 5);
        for split in &splits {
            assert_no_leak(&set, split, 24);
            let first_test = set.decision_ms[split.test[0]];
            assert!(split.train.iter().all(|i| set.decision_ms[*i] < first_test));
        }
        // Expanding: each fold trains on at least as many rows as the one before.
        assert!(splits
            .windows(2)
            .all(|w| w[0].train.len() <= w[1].train.len()));
        // Tests tile the period after the initial history without gaps or overlap.
        let covered: usize = splits.iter().map(|s| s.test.len()).sum();
        assert_eq!(covered, 3 * 400);
    }

    #[test]
    fn candles_keep_their_presets_together() {
        let set = set(300, 5);
        for split in cpcv(&set, 6, 2, 12).unwrap() {
            for candle in 0..300 {
                let rows: Vec<usize> = (candle * 3..candle * 3 + 3).collect();
                let in_test = rows.iter().filter(|r| split.test.contains(r)).count();
                let in_train = rows.iter().filter(|r| split.train.contains(r)).count();
                assert!(in_test == 0 || in_test == 3);
                assert!(in_train == 0 || in_train == 3);
            }
        }
    }

    #[test]
    fn cpcv_has_every_combination_and_no_leak() {
        let set = set(360, 8);
        let splits = cpcv(&set, 6, 2, 12).unwrap();
        assert_eq!(splits.len(), 15);
        for g in 0..6 {
            assert_eq!(splits.iter().filter(|s| s.groups.contains(&g)).count(), 5);
        }
        for split in &splits {
            assert_no_leak(&set, split, 12);
        }
    }

    #[test]
    fn a_longer_embargo_removes_more_training_rows() {
        let set = set(400, 6);
        let short = walk_forward(&set, 100 * HOUR_MS, 3, 0).unwrap();
        let long = walk_forward(&set, 100 * HOUR_MS, 3, 48).unwrap();
        assert!(long[1].train.len() < short[1].train.len());
    }

    #[test]
    fn impossible_shapes_are_errors() {
        let set = set(50, 5);
        assert!(walk_forward(&set, 100 * HOUR_MS, 3, 0).is_err());
        assert!(cpcv(&set, 1, 1, 0).is_err());
        assert!(cpcv(&set, 4, 4, 0).is_err());
    }
}
