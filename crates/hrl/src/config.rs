//! Settings of the agents. Every default is fixed before the validation period is read; the
//! paper leaves several of them undefined (see `docs/plan/medalhft.md`).

use serde::{Deserialize, Serialize};

use crate::error::HrlError;

/// Hyper-parameters of the observer, the experts, the manager and the memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HrlConfig {
    /// Hidden width `H` of every layer (the paper uses 64).
    pub hidden: usize,
    /// Steps of the 1-minute sequence the observer reads.
    pub steps_1m: usize,
    /// Steps of the 3-minute sequence.
    pub steps_3m: usize,
    /// Steps of the 5-minute sequence.
    pub steps_5m: usize,
    /// Narrowest band bottleneck, `r_min` of Eq. 5.
    pub r_min: usize,
    /// Widest band bottleneck, `r_max` of Eq. 5.
    pub r_max: usize,
    /// Curvature `p` of Eq. 5.
    pub r_power: f64,
    /// Discount factor.
    pub gamma: f32,
    /// Transaction cost per unit of position change (0.0002 = the paper's 0.02 %).
    pub fee: f64,
    /// Reward multiplier: returns are small, so they are scaled before learning.
    pub reward_scale: f64,
    /// Samples per gradient step.
    pub batch: usize,
    /// Adam learning rate.
    pub learning_rate: f64,
    /// Steps between copies of the online network into the target network.
    pub target_sync: usize,
    /// Weight `alpha` of the KL term towards the demonstration policy (experts and manager).
    pub kl_weight: f32,
    /// Temperature of the demonstration policy `softmax(Q_demo / T)`.
    pub demo_temperature: f32,
    /// Gradient steps per expert.
    pub expert_steps: usize,
    /// Gradient steps of the manager.
    pub manager_steps: usize,
    /// Most training rows the manager draws its samples from (its expert values are tabulated once).
    pub manager_pool: usize,
    /// Capacity of the short-term memory (FIFO).
    pub short_memory: usize,
    /// Capacity of the long-term memory (priority and diversity).
    pub long_memory: usize,
    /// Items retrieved per bank.
    pub memory_top_k: usize,
    /// Exponent of the priority in the retrieval score (Eq. 15).
    pub priority_exponent: f32,
    /// Decay per step of the short-term bank.
    pub decay_short: f32,
    /// Decay per step of the long-term bank.
    pub decay_long: f32,
    /// Weight of the diversity term in the long-term retention score (Eq. 14).
    pub diversity_weight: f32,
    /// Weight of the memory value loss (Eq. 18).
    pub memory_weight: f32,
    /// Weight of the coordination loss (Eq. 18).
    pub coordination_weight: f32,
    /// Whether the market observer feeds the agents (off for the ablation).
    pub use_observer: bool,
    /// Steps between checkpoint scores on validation rows; 0 keeps the last step.
    pub checkpoint_every: usize,
    /// Blocks of one day of consecutive validation minutes used to score a checkpoint.
    pub validation_blocks: usize,
    /// Seed of the weights, the sampling and the memory.
    pub seed: u64,
}

impl Default for HrlConfig {
    fn default() -> Self {
        Self {
            hidden: 64,
            steps_1m: 15,
            steps_3m: 5,
            steps_5m: 3,
            r_min: 8,
            r_max: 32,
            r_power: 1.0,
            gamma: 0.99,
            fee: 0.0002,
            reward_scale: 1000.0,
            batch: 128,
            learning_rate: 1e-3,
            target_sync: 200,
            kl_weight: 0.1,
            demo_temperature: 1.0,
            expert_steps: 3000,
            manager_steps: 3000,
            manager_pool: 150_000,
            short_memory: 4096,
            long_memory: 512,
            memory_top_k: 8,
            priority_exponent: 0.5,
            decay_short: 0.01,
            decay_long: 0.0005,
            diversity_weight: 0.1,
            memory_weight: 0.1,
            coordination_weight: 0.1,
            use_observer: true,
            checkpoint_every: 0,
            validation_blocks: 8,
            seed: 7,
        }
    }
}

impl HrlConfig {
    /// Checks that the settings can be run.
    pub fn validate(&self) -> Result<(), HrlError> {
        let bad = |what: &str| Err(HrlError::Config(what.to_string()));
        if self.hidden == 0 || self.batch == 0 || self.target_sync == 0 {
            return bad("hidden, batch and target_sync must be positive");
        }
        if self.steps_1m < 3 || self.steps_3m < 3 || self.steps_5m < 3 {
            return bad("each observer sequence needs at least 3 steps, one per frequency band");
        }
        if self.r_min == 0 || self.r_min > self.r_max {
            return bad("the bottleneck widths need 0 < r_min <= r_max");
        }
        if !(0.0..1.0).contains(&self.gamma) {
            return bad("gamma must be in [0, 1)");
        }
        if self.fee < 0.0 || self.reward_scale <= 0.0 {
            return bad("fee must not be negative and reward_scale must be positive");
        }
        if self.short_memory == 0 || self.long_memory == 0 || self.memory_top_k == 0 {
            return bad("memory capacities and top-k must be positive");
        }
        Ok(())
    }

    /// Minutes of history before a decision that the observer reads.
    pub fn look_back(&self) -> usize {
        (self.steps_1m - 1)
            .max(3 * (self.steps_3m - 1))
            .max(5 * (self.steps_5m - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_valid_and_read_fourteen_minutes() {
        let config = HrlConfig::default();
        config.validate().unwrap();
        assert_eq!(config.look_back(), 14);
    }

    #[test]
    fn nonsense_is_refused() {
        let config = HrlConfig {
            gamma: 1.0,
            ..HrlConfig::default()
        };
        assert!(config.validate().is_err());
        let config = HrlConfig {
            steps_5m: 2,
            ..HrlConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
