//! Scores of a probabilistic classifier, on plain slices.

/// Probabilities are kept this far from 0 and 1 so the logarithm stays finite.
const EPS: f64 = 1e-15;

/// Mean cross-entropy; lower is better, `ln 2` is a coin.
pub fn logloss(y: &[f64], p: &[f64]) -> f64 {
    if y.is_empty() {
        return f64::NAN;
    }
    let total: f64 = y
        .iter()
        .zip(p)
        .map(|(y, p)| {
            let p = p.clamp(EPS, 1.0 - EPS);
            -(y * p.ln() + (1.0 - y) * (1.0 - p).ln())
        })
        .sum();
    total / y.len() as f64
}

/// Mean squared error of the probability; a constant at the base rate scores `r(1-r)`.
pub fn brier(y: &[f64], p: &[f64]) -> f64 {
    if y.is_empty() {
        return f64::NAN;
    }
    y.iter().zip(p).map(|(y, p)| (y - p).powi(2)).sum::<f64>() / y.len() as f64
}

/// Area under the ROC curve: the chance a random positive outranks a random negative, ties
/// counting half. `NaN` when a class is missing.
pub fn auc(y: &[f64], p: &[f64]) -> f64 {
    let mut order: Vec<usize> = (0..y.len()).collect();
    order.sort_by(|a, b| p[*a].total_cmp(&p[*b]));
    let positives = y.iter().filter(|v| **v > 0.5).count();
    let negatives = y.len() - positives;
    if positives == 0 || negatives == 0 {
        return f64::NAN;
    }
    // Sum of the average ranks of the positives (Mann-Whitney U).
    let mut rank_sum = 0.0;
    let mut i = 0;
    while i < order.len() {
        let mut j = i;
        while j + 1 < order.len() && p[order[j + 1]] == p[order[i]] {
            j += 1;
        }
        let average_rank = (i + j) as f64 / 2.0 + 1.0;
        for k in i..=j {
            if y[order[k]] > 0.5 {
                rank_sum += average_rank;
            }
        }
        i = j + 1;
    }
    let (pos, neg) = (positives as f64, negatives as f64);
    (rank_sum - pos * (pos + 1.0) / 2.0) / (pos * neg)
}

/// One bin of a reliability table: what the model said against what happened.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ReliabilityBin {
    /// Rows in the bin.
    pub count: usize,
    /// Mean predicted probability.
    pub mean_predicted: f64,
    /// Share of the bin that was viable.
    pub observed_rate: f64,
}

/// Rows sorted by probability and cut into `bins` groups of equal size; the table of a
/// well-calibrated model has `mean_predicted` close to `observed_rate` on every row.
pub fn reliability(y: &[f64], p: &[f64], bins: usize) -> Vec<ReliabilityBin> {
    let n = y.len();
    if n == 0 || bins == 0 {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|a, b| p[*a].total_cmp(&p[*b]));
    (0..bins)
        .filter_map(|b| {
            let (from, to) = (b * n / bins, (b + 1) * n / bins);
            let members = order.get(from..to)?;
            if members.is_empty() {
                return None;
            }
            let count = members.len();
            Some(ReliabilityBin {
                count,
                mean_predicted: members.iter().map(|i| p[*i]).sum::<f64>() / count as f64,
                observed_rate: members.iter().map(|i| y[*i]).sum::<f64>() / count as f64,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn logloss_and_brier_match_hand_values() {
        let y = [1.0, 0.0];
        let p = [0.8, 0.3];
        let expected = -(0.8_f64.ln() + 0.7_f64.ln()) / 2.0;
        assert!(close(logloss(&y, &p), expected));
        assert!(close(brier(&y, &p), (0.04 + 0.09) / 2.0));
        assert!(close(logloss(&y, &[0.5, 0.5]), std::f64::consts::LN_2));
        // A certain wrong answer is large but finite.
        assert!(logloss(&[1.0], &[0.0]).is_finite());
        assert!(logloss(&[], &[]).is_nan());
    }

    #[test]
    fn auc_matches_hand_values() {
        assert!(close(
            auc(&[0.0, 0.0, 1.0, 1.0], &[0.1, 0.2, 0.3, 0.4]),
            1.0
        ));
        assert!(close(
            auc(&[1.0, 1.0, 0.0, 0.0], &[0.1, 0.2, 0.3, 0.4]),
            0.0
        ));
        // Four pairs: three won, one lost.
        assert!(close(
            auc(&[0.0, 1.0, 0.0, 1.0], &[0.1, 0.4, 0.5, 0.8]),
            0.75
        ));
        // All tied: a coin.
        assert!(close(auc(&[0.0, 1.0, 0.0, 1.0], &[0.5; 4]), 0.5));
        assert!(auc(&[1.0, 1.0], &[0.2, 0.9]).is_nan());
    }

    #[test]
    fn reliability_groups_by_probability() {
        let y = [0.0, 0.0, 1.0, 1.0];
        let p = [0.1, 0.2, 0.7, 0.9];
        let table = reliability(&y, &p, 2);
        assert_eq!(table.len(), 2);
        assert_eq!(table[0].count, 2);
        assert!(close(table[0].mean_predicted, 0.15));
        assert!(close(table[0].observed_rate, 0.0));
        assert!(close(table[1].mean_predicted, 0.8));
        assert!(close(table[1].observed_rate, 1.0));
        assert!(reliability(&[], &[], 5).is_empty());
    }
}
