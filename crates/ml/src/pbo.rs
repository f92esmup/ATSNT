//! Probability of backtest overfitting by combinatorially symmetric cross-validation
//! (Bailey, Borwein, Lopez de Prado and Zhu, 2014).

/// `scores[g][c]` is the performance of configuration `c` in period `g`. Every way of putting
/// half the periods in-sample and half out-of-sample is tried: the configuration best in-sample is
/// ranked among all configurations out-of-sample, and PBO is the share of splits where it lands
/// at or below the median. `None` when there are fewer than two configurations or periods, or an
/// odd number of periods.
pub fn probability_of_backtest_overfitting(scores: &[Vec<f64>]) -> Option<f64> {
    let periods = scores.len();
    let configs = scores.first()?.len();
    if periods < 2 || periods % 2 != 0 || configs < 2 || scores.iter().any(|p| p.len() != configs) {
        return None;
    }
    let mut below_median = 0_usize;
    let mut total = 0_usize;
    let mut in_sample = Vec::new();
    choose(
        periods,
        periods / 2,
        0,
        &mut in_sample,
        &mut |picked: &[usize]| {
            let mean = |periods_used: &dyn Fn(usize) -> bool, c: usize| {
                let used: Vec<f64> = (0..periods)
                    .filter(|g| periods_used(*g))
                    .map(|g| scores[g][c])
                    .collect();
                used.iter().sum::<f64>() / used.len() as f64
            };
            let is_in = |g: usize| picked.contains(&g);
            let is_out = |g: usize| !picked.contains(&g);
            // Best in-sample; the lowest index wins a tie.
            let mut best = 0;
            for c in 1..configs {
                if mean(&is_in, c) > mean(&is_in, best) {
                    best = c;
                }
            }
            let out_best = mean(&is_out, best);
            // Relative out-of-sample rank in (0, 1): ties count half.
            let worse = (0..configs)
                .filter(|c| mean(&is_out, *c) < out_best)
                .count();
            let equal = (0..configs)
                .filter(|c| *c != best && mean(&is_out, *c) == out_best)
                .count();
            let rank = (worse as f64 + equal as f64 / 2.0 + 1.0) / (configs as f64 + 1.0);
            if rank <= 0.5 {
                below_median += 1;
            }
            total += 1;
        },
    );
    Some(below_median as f64 / total as f64)
}

fn choose(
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
        choose(n, k, next + 1, chosen, visit);
        chosen.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_that_is_always_best_is_not_overfit() {
        // Config 1 beats the others in every period.
        let scores: Vec<Vec<f64>> = (0..6)
            .map(|g| vec![0.0, 1.0 + g as f64 * 0.01, -0.5])
            .collect();
        assert_eq!(probability_of_backtest_overfitting(&scores), Some(0.0));
    }

    #[test]
    fn pure_noise_gives_a_probability_near_one_half_on_average() {
        // One draw is lumpy (the splits of a draw are strongly dependent); the mean over many
        // independent draws sits near one half.
        let mut total = 0.0;
        for seed in 0..40 {
            let mut rng = crate::rng::SplitMix64::new(seed);
            let scores: Vec<Vec<f64>> = (0..8)
                .map(|_| {
                    (0..30)
                        .map(|_| rng.below(10_000) as f64 / 10_000.0)
                        .collect()
                })
                .collect();
            total += probability_of_backtest_overfitting(&scores).unwrap();
        }
        let mean = total / 40.0;
        assert!((0.4..=0.6).contains(&mean), "{mean}");
    }

    #[test]
    fn a_hand_checked_case() {
        // Config 0 earns 1 in periods 0-1 and loses 1 in periods 2-3; config 1 earns 0.1 always.
        // Of the six splits: in-sample {0,1} picks config 0, which then loses out of sample
        // (below median); in-sample {2,3} picks config 1, which then ranks last out of sample
        // (below median); the four mixed splits pick config 1, which is then best out of sample.
        // PBO = 2 / 6.
        let scores: Vec<Vec<f64>> = (0..4)
            .map(|g| {
                if g < 2 {
                    vec![1.0, 0.1]
                } else {
                    vec![-1.0, 0.1]
                }
            })
            .collect();
        let pbo = probability_of_backtest_overfitting(&scores).unwrap();
        assert!((pbo - 1.0 / 3.0).abs() < 1e-12, "{pbo}");
    }

    #[test]
    fn bad_shapes_have_no_answer() {
        assert_eq!(probability_of_backtest_overfitting(&[]), None);
        assert_eq!(
            probability_of_backtest_overfitting(&vec![vec![1.0, 2.0]; 3]),
            None
        );
        assert_eq!(
            probability_of_backtest_overfitting(&vec![vec![1.0]; 4]),
            None
        );
    }
}
