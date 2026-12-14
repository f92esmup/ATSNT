//! The manager's dual memory (Eq. 14 to 17): a short-term FIFO of recent coordination records and
//! a long-term bank that keeps the important and the diverse ones, retrieved by priority, recency
//! and similarity to the current latent state.
//!
//! It is plain deterministic Rust (ordered `Vec`s, no hashing): the same writes and reads give the
//! same answers in every run.

use std::collections::VecDeque;

use crate::config::HrlConfig;
use crate::regimes::EXPERTS;

const EPSILON: f32 = 1e-6;

/// One coordination record.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryItem {
    /// Latent representation of the manager state.
    pub latent: Vec<f32>,
    /// Action taken (0 or 1).
    pub action: u8,
    /// Expert weights the manager gave.
    pub weights: [f32; EXPERTS],
    /// Meta action value of that action, the "retrieved value reference".
    pub value: f32,
    /// Training step at which the record was written.
    pub step: u64,
    /// Learning priority (absolute TD error).
    pub priority: f32,
}

impl MemoryItem {
    fn key(&self) -> impl Iterator<Item = f32> + '_ {
        self.latent
            .iter()
            .copied()
            .chain(self.weights.iter().copied())
    }
}

fn key_distance(a: &MemoryItem, b: &MemoryItem) -> f32 {
    a.key()
        .zip(b.key())
        .map(|(x, y)| (x - y) * (x - y))
        .sum::<f32>()
        .sqrt()
}

/// What the two banks say about the current state.
#[derive(Debug, Clone, PartialEq)]
pub struct Retrieval {
    /// Fused value reference `Q_mem`.
    pub value: f32,
    /// Fused expert allocation `omega_mem`.
    pub weights: [f32; EXPERTS],
    /// Fused confidence `c_mem`, in `[0, 1]`; zero when nothing matched.
    pub confidence: f32,
}

#[derive(Debug, Clone)]
struct BankAnswer {
    value: f32,
    weights: [f32; EXPERTS],
    confidence: f32,
}

/// Short-term FIFO plus long-term priority-and-diversity bank.
#[derive(Debug, Clone)]
pub struct DualMemory {
    short: VecDeque<MemoryItem>,
    long: Vec<(MemoryItem, f32)>,
    short_capacity: usize,
    long_capacity: usize,
    top_k: usize,
    priority_exponent: f32,
    decay_short: f32,
    decay_long: f32,
    diversity_weight: f32,
}

impl DualMemory {
    /// An empty memory with the capacities and weights of `config`.
    pub fn new(config: &HrlConfig) -> Self {
        Self {
            short: VecDeque::with_capacity(config.short_memory + 1),
            long: Vec::with_capacity(config.long_memory),
            short_capacity: config.short_memory,
            long_capacity: config.long_memory,
            top_k: config.memory_top_k,
            priority_exponent: config.priority_exponent,
            decay_short: config.decay_short,
            decay_long: config.decay_long,
            diversity_weight: config.diversity_weight,
        }
    }

    /// Items in the short-term bank.
    pub fn short_len(&self) -> usize {
        self.short.len()
    }

    /// Items in the long-term bank.
    pub fn long_len(&self) -> usize {
        self.long.len()
    }

    /// Writes a record to the short-term bank and offers it to the long-term one.
    pub fn insert(&mut self, item: MemoryItem) {
        let nearest = self
            .long
            .iter()
            .map(|(other, _)| key_distance(&item, other))
            .fold(f32::INFINITY, f32::min);
        // The first record has no neighbour: give it the diversity of an arbitrary distant point.
        let diversity = if nearest.is_finite() { nearest } else { 1.0 };
        let retention = item.priority + self.diversity_weight * diversity;
        if self.long.len() < self.long_capacity {
            self.long.push((item.clone(), retention));
        } else if let Some((weakest, lowest)) = self
            .long
            .iter()
            .enumerate()
            .map(|(i, (_, r))| (i, *r))
            .min_by(|a, b| a.1.total_cmp(&b.1))
        {
            if retention > lowest {
                self.long[weakest] = (item.clone(), retention);
            }
        }
        if self.short.len() == self.short_capacity {
            self.short.pop_front();
        }
        self.short.push_back(item);
    }

    fn bank<'a>(
        &self,
        items: impl Iterator<Item = &'a MemoryItem>,
        latent: &[f32],
        action: u8,
        step: u64,
        decay: f32,
    ) -> Option<BankAnswer> {
        let mut scored: Vec<(f32, f32, &MemoryItem)> = items
            .filter(|item| item.action == action)
            .map(|item| {
                let distance: f32 = item
                    .latent
                    .iter()
                    .zip(latent)
                    .map(|(a, b)| (a - b) * (a - b))
                    .sum();
                let age = step.saturating_sub(item.step) as f32;
                let score = (item.priority + EPSILON).powf(self.priority_exponent)
                    * (-decay * age).exp()
                    / (distance + EPSILON);
                (score, distance, item)
            })
            .collect();
        if scored.is_empty() {
            return None;
        }
        // Stable on ties: the earlier record wins, so the answer never depends on iteration luck.
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.truncate(self.top_k);
        let total: f32 = scored.iter().map(|s| s.0).sum::<f32>() + EPSILON;
        let mut answer = BankAnswer {
            value: 0.0,
            weights: [0.0; EXPERTS],
            confidence: 0.0,
        };
        for (score, distance, item) in &scored {
            let alpha = score / total;
            answer.value += alpha * item.value;
            for (w, stored) in answer.weights.iter_mut().zip(&item.weights) {
                *w += alpha * stored;
            }
            answer.confidence += 1.0 / (1.0 + distance) / self.top_k as f32;
        }
        // The retrieval weights sum to total / (total + eps): renormalise the allocation so it
        // stays a distribution.
        let norm: f32 = answer.weights.iter().sum();
        if norm > EPSILON {
            for w in &mut answer.weights {
                *w /= norm;
            }
        }
        Some(answer)
    }

    /// Retrieves from both banks for a state with this `latent`, the action taken and the current
    /// training `step`, and fuses them by confidence (Eq. 17). `None` when nothing matched.
    pub fn retrieve(&self, latent: &[f32], action: u8, step: u64) -> Option<Retrieval> {
        let short = self.bank(self.short.iter(), latent, action, step, self.decay_short);
        let long = self.bank(
            self.long.iter().map(|(i, _)| i),
            latent,
            action,
            step,
            self.decay_long,
        );
        match (short, long) {
            (None, None) => None,
            (Some(a), None) | (None, Some(a)) => Some(Retrieval {
                value: a.value,
                weights: a.weights,
                confidence: a.confidence,
            }),
            (Some(s), Some(l)) => {
                let eta = s.confidence / (s.confidence + l.confidence + EPSILON);
                let mut weights = [0.0; EXPERTS];
                for (i, w) in weights.iter_mut().enumerate() {
                    *w = eta * s.weights[i] + (1.0 - eta) * l.weights[i];
                }
                Some(Retrieval {
                    value: eta * s.value + (1.0 - eta) * l.value,
                    weights,
                    confidence: eta * s.confidence + (1.0 - eta) * l.confidence,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HrlConfig {
        HrlConfig {
            short_memory: 4,
            long_memory: 3,
            memory_top_k: 2,
            ..HrlConfig::default()
        }
    }

    fn item(x: f32, action: u8, step: u64, priority: f32, value: f32) -> MemoryItem {
        MemoryItem {
            latent: vec![x, 0.0],
            action,
            weights: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            value,
            step,
            priority,
        }
    }

    #[test]
    fn the_short_bank_forgets_the_oldest_first() {
        let mut memory = DualMemory::new(&config());
        for i in 0..6 {
            memory.insert(item(i as f32, 1, i, 0.1, 0.0));
        }
        assert_eq!(memory.short_len(), 4);
        assert_eq!(memory.short.front().map(|i| i.step), Some(2));
    }

    #[test]
    fn the_long_bank_keeps_what_is_important_or_different() {
        let mut memory = DualMemory::new(&config());
        // Three near-duplicates of low priority fill the bank...
        for i in 0..3 {
            memory.insert(item(0.0 + i as f32 * 0.001, 1, i, 0.01, 0.0));
        }
        // ...a distant record displaces one of them (diversity), a high-priority one too.
        memory.insert(item(10.0, 1, 3, 0.01, 0.0));
        memory.insert(item(0.0005, 1, 4, 5.0, 0.0));
        let xs: Vec<f32> = memory.long.iter().map(|(i, _)| i.latent[0]).collect();
        assert_eq!(memory.long_len(), 3);
        assert!(xs.contains(&10.0), "{xs:?}");
        assert!(xs.contains(&0.0005), "{xs:?}");
        // A redundant, unimportant record is refused.
        memory.insert(item(10.0001, 1, 5, 0.0, 0.0));
        let xs: Vec<f32> = memory.long.iter().map(|(i, _)| i.latent[0]).collect();
        assert!(!xs.contains(&10.0001), "{xs:?}");
    }

    #[test]
    fn retrieval_filters_by_action_and_weights_sum_to_one() {
        let mut memory = DualMemory::new(&config());
        memory.insert(item(1.0, 0, 0, 1.0, -5.0));
        memory.insert(item(1.1, 1, 1, 1.0, 3.0));
        memory.insert(item(0.9, 1, 2, 1.0, 5.0));
        let got = memory.retrieve(&[1.0, 0.0], 1, 3).unwrap();
        assert!(got.value > 2.9 && got.value <= 5.0, "{}", got.value);
        assert!((got.weights.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(got.confidence > 0.0 && got.confidence <= 1.0);
        let none_for_action = DualMemory::new(&config()).retrieve(&[1.0, 0.0], 0, 3);
        assert!(none_for_action.is_none());
        let mut only_ones = DualMemory::new(&config());
        only_ones.insert(item(1.0, 1, 0, 1.0, 1.0));
        assert!(only_ones.retrieve(&[1.0, 0.0], 0, 1).is_none());
    }

    #[test]
    fn closer_and_fresher_records_dominate_the_answer() {
        let mut memory = DualMemory::new(&HrlConfig {
            memory_top_k: 2,
            ..config()
        });
        memory.insert(item(0.0, 1, 0, 1.0, 100.0)); // far and old
        memory.insert(item(2.0, 1, 90, 1.0, 1.0)); // close and recent
        let got = memory.retrieve(&[2.05, 0.0], 1, 100).unwrap();
        assert!(
            got.value < 10.0,
            "the stale far record should barely count: {}",
            got.value
        );
    }

    #[test]
    fn retrieval_is_deterministic() {
        let build = || {
            let mut memory = DualMemory::new(&config());
            for i in 0..9u64 {
                memory.insert(item((i % 4) as f32, (i % 2) as u8, i, 0.5, i as f32));
            }
            memory.retrieve(&[1.0, 0.0], 1, 10)
        };
        assert_eq!(build(), build());
    }
}
