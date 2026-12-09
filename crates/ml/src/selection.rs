//! Turning probabilities into trades, and choosing the probability threshold without the test.

use rust_decimal::Decimal;

use crate::dataset::TrainingSet;
use crate::error::MlError;
use crate::model::{train, GbdtParams};
use crate::validation::walk_forward;

/// Candidate thresholds, fixed in advance: 0.20, 0.25, ... 0.70.
pub fn threshold_grid() -> Vec<f64> {
    (0..=10).map(|i| f64::from(20 + 5 * i) / 100.0).collect()
}

/// The trades a policy would take: every row with `p >= threshold`, one position at a time.
///
/// Rows are taken in decision order; among the presets of one candle the likeliest goes first. A
/// row is skipped when its entry fills before the open position has closed. `rows` are indices
/// into `set` and `probs` is aligned with them. Returns each taken row and its net return.
pub fn simulate_trades(
    set: &TrainingSet,
    rows: &[usize],
    probs: &[f64],
    threshold: f64,
) -> Vec<(usize, Decimal)> {
    let mut candidates: Vec<(usize, f64)> = rows
        .iter()
        .copied()
        .zip(probs.iter().copied())
        .filter(|(_, p)| *p >= threshold)
        .collect();
    candidates.sort_by(|a, b| {
        set.decision_ms[a.0]
            .cmp(&set.decision_ms[b.0])
            .then(b.1.total_cmp(&a.1))
            .then(a.0.cmp(&b.0))
    });
    let mut busy_until = i64::MIN;
    let mut taken = Vec::new();
    for (row, _) in candidates {
        if set.entry_ms[row] >= busy_until {
            busy_until = set.exit_ms[row];
            taken.push((row, set.net_return[row]));
        }
    }
    taken
}

/// Mean of the returns, or `None` when there are none.
pub fn mean_return(trades: &[(usize, Decimal)]) -> Option<f64> {
    if trades.is_empty() {
        return None;
    }
    let total: Decimal = trades.iter().map(|(_, r)| *r).sum();
    let mean = total / Decimal::from(trades.len());
    rust_decimal::prelude::ToPrimitive::to_f64(&mean)
}

/// The threshold whose simulated trades earned the most per trade on out-of-fold predictions.
///
/// `oof` pairs a row of `set` with its probability from a model that never saw it. A threshold
/// needs at least `min_trades` trades to count, and the best must earn above zero; otherwise
/// there is no threshold and the policy does not trade. Ties go to the higher threshold.
pub fn choose_threshold(set: &TrainingSet, oof: &[(usize, f64)], min_trades: usize) -> Option<f64> {
    let rows: Vec<usize> = oof.iter().map(|(r, _)| *r).collect();
    let probs: Vec<f64> = oof.iter().map(|(_, p)| *p).collect();
    let mut best: Option<(f64, f64)> = None;
    for threshold in threshold_grid() {
        let trades = simulate_trades(set, &rows, &probs, threshold);
        if trades.len() < min_trades {
            continue;
        }
        if let Some(mean) = mean_return(&trades) {
            if best.map_or(true, |(_, b)| mean >= b) {
                best = Some((threshold, mean));
            }
        }
    }
    best.filter(|(_, mean)| *mean > 0.0).map(|(t, _)| t)
}

/// Out-of-fold probabilities for `train_rows` of `set`: an inner walk-forward over the training
/// rows only (the first half is history, the second half is cut into `blocks` test blocks), so a
/// threshold can be chosen with no look at the real test. Empty when the rows are too few.
pub fn inner_oof(
    set: &TrainingSet,
    train_rows: &[usize],
    params: &GbdtParams,
    blocks: usize,
    embargo_hours: i64,
) -> Result<Vec<(usize, f64)>, MlError> {
    let sub = set.subset(train_rows)?;
    let (Some(first), Some(last)) = (
        sub.decision_ms.iter().min().copied(),
        sub.decision_ms.iter().max().copied(),
    ) else {
        return Ok(Vec::new());
    };
    let Ok(splits) = walk_forward(&sub, (last - first) / 2, blocks, embargo_hours) else {
        return Ok(Vec::new());
    };
    let mut oof = Vec::new();
    for split in splits {
        let model = train(&sub.subset(&split.train)?, params, None)?;
        let test = sub.subset(&split.test)?;
        let probs = model.predict_probabilities(&test);
        oof.extend(split.test.iter().map(|i| train_rows[*i]).zip(probs));
    }
    Ok(oof)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// Rows with `(decision, entry, exit, return)`.
    fn set(rows: &[(i64, i64, i64, Decimal)]) -> TrainingSet {
        let data = vec![vec![Decimal::ZERO; crate::MODEL_FEATURE_COUNT]; rows.len()];
        let mut set = TrainingSet::from_rows(
            data,
            vec![0.0; rows.len()],
            rows.iter().map(|r| r.0).collect(),
        )
        .unwrap();
        set.entry_ms = rows.iter().map(|r| r.1).collect();
        set.exit_ms = rows.iter().map(|r| r.2).collect();
        set.net_return = rows.iter().map(|r| r.3).collect();
        set
    }

    #[test]
    fn one_position_at_a_time_skips_overlapping_entries() {
        let set = set(&[
            (0, 1, 50, dec!(0.02)),
            (10, 11, 20, dec!(-0.5)), // enters while the first is open: skipped
            (60, 61, 70, dec!(-0.01)),
            (80, 81, 90, dec!(0.03)), // p below the threshold: not selected
        ]);
        let rows = [0, 1, 2, 3];
        let probs = [0.9, 0.9, 0.9, 0.1];
        let trades = simulate_trades(&set, &rows, &probs, 0.5);
        assert_eq!(trades, vec![(0, dec!(0.02)), (2, dec!(-0.01))]);
        assert_eq!(mean_return(&trades), Some(0.005));
        assert_eq!(mean_return(&[]), None);
    }

    #[test]
    fn the_likeliest_preset_of_a_candle_goes_first() {
        let set = set(&[
            (0, 1, 30, dec!(0.01)),
            (0, 1, 30, dec!(0.04)),
            (0, 1, 30, dec!(0.02)),
        ]);
        let trades = simulate_trades(&set, &[0, 1, 2], &[0.6, 0.9, 0.7], 0.5);
        assert_eq!(trades, vec![(1, dec!(0.04))]);
    }

    #[test]
    fn the_threshold_is_the_best_paying_one_and_absent_when_nothing_pays() {
        // Probability 0.8 rows win, 0.4 rows lose: only a high threshold earns.
        let mut rows = Vec::new();
        let mut oof = Vec::new();
        for i in 0..40_i64 {
            let win = i % 2 == 0;
            rows.push((
                i * 100,
                i * 100 + 1,
                i * 100 + 10,
                if win { dec!(0.02) } else { dec!(-0.01) },
            ));
            oof.push((i as usize, if win { 0.8 } else { 0.4 }));
        }
        let data = set(&rows);
        let chosen = choose_threshold(&data, &oof, 10).unwrap();
        assert!((0.45..=0.80).contains(&chosen), "{chosen}");

        let losing: Vec<_> = oof.iter().map(|(r, _)| (*r, 0.8)).collect();
        let all_lose = set(&rows
            .iter()
            .map(|r| (r.0, r.1, r.2, dec!(-0.01)))
            .collect::<Vec<_>>());
        assert_eq!(choose_threshold(&all_lose, &losing, 10), None);
        assert_eq!(choose_threshold(&data, &oof, 1000), None);
    }

    #[test]
    fn the_grid_is_fixed() {
        let grid = threshold_grid();
        assert_eq!(grid.len(), 11);
        assert_eq!(grid[0], 0.20);
        assert_eq!(grid[10], 0.70);
    }
}
