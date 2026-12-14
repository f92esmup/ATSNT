//! The demonstration policy of Eq. 13: optimal action values by dynamic programming over the
//! historical trajectory, softened into a reference policy. It sees the future, so it is only a
//! training target for the KL term, never something an agent can use when trading.

use crate::config::HrlConfig;
use crate::data::Features;

/// `Q_demo[t][position][action]` flattened as `4 * t + 2 * position + action`; zero where the row
/// has no next minute.
pub fn demo_q(features: &Features, config: &HrlConfig) -> Vec<f32> {
    let n = features.len();
    let mut q = vec![0.0f32; 4 * n];
    let mut next_value = [0.0f32; 2];
    for t in (0..n).rev() {
        if !features.valid_step(t) {
            next_value = [0.0, 0.0];
            continue;
        }
        let mut value = [0.0f32; 2];
        for position in 0..2usize {
            let mut best = f32::NEG_INFINITY;
            for action in 0..2usize {
                let reward = features.reward(t, position as f32, action as f32, config);
                let action_value = reward + config.gamma * next_value[action];
                q[4 * t + 2 * position + action] = action_value;
                best = best.max(action_value);
            }
            value[position] = best;
        }
        next_value = value;
    }
    q
}

/// Softmax over the two actions of `q_demo / temperature`: the probability of `action = 1`.
pub fn demo_policy(q_hold_off: f32, q_hold_on: f32, temperature: f32) -> f32 {
    let z = (q_hold_on - q_hold_off) / temperature;
    1.0 / (1.0 + (-z).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Dataset, Standardizer, FEATURES};

    fn features_for(prices: &[f64], config: &HrlConfig) -> Features {
        let mut text = String::from("ts_ms,close");
        for i in 0..FEATURES {
            text.push_str(&format!(",f{i}"));
        }
        text.push('\n');
        for (m, p) in prices.iter().enumerate() {
            text.push_str(&format!("{},{p}", m as i64 * 60_000));
            for _ in 0..FEATURES {
                text.push_str(",0");
            }
            text.push('\n');
        }
        let data = Dataset::from_csv(&text).unwrap();
        let standardizer = Standardizer {
            mean: vec![0.0; FEATURES],
            std: vec![1.0; FEATURES],
        };
        Features::new(&data, &standardizer, config)
    }

    /// Value of the best action sequence from `t` with the position `p`, by enumeration.
    fn enumerate(features: &Features, config: &HrlConfig, t: usize, p: usize, last: usize) -> f32 {
        if t >= last {
            return 0.0;
        }
        (0..2)
            .map(|a| {
                features.reward(t, p as f32, a as f32, config)
                    + config.gamma * enumerate(features, config, t + 1, a, last)
            })
            .fold(f32::NEG_INFINITY, f32::max)
    }

    #[test]
    fn the_dynamic_program_matches_enumerating_every_action_sequence() {
        let config = HrlConfig::default();
        let prices = [100.0, 100.4, 100.1, 100.9, 100.2, 100.3, 101.0, 100.7];
        let features = features_for(&prices, &config);
        let q = demo_q(&features, &config);
        let last = prices.len() - 1;
        for t in 0..last {
            for p in 0..2 {
                for a in 0..2 {
                    let expected = features.reward(t, p as f32, a as f32, &config)
                        + config.gamma * enumerate(&features, &config, t + 1, a, last);
                    let got = q[4 * t + 2 * p + a];
                    assert!(
                        (got - expected).abs() < 1e-4,
                        "t={t} p={p} a={a}: {got} vs {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_policy_prefers_the_better_action() {
        assert!(demo_policy(0.0, 2.0, 1.0) > 0.85);
        assert!(demo_policy(2.0, 0.0, 1.0) < 0.15);
        assert!((demo_policy(1.0, 1.0, 1.0) - 0.5).abs() < 1e-6);
    }
}
