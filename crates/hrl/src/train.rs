//! Training: the experts on their regime subsets (stage 1) and the manager on the frozen experts
//! with dual memory (stage 2).
//!
//! The environment is replayed from history. A transition is a sampled row `t`, a position `P` and
//! an action `a`; the reward and the next state follow from the data (the next state holds the
//! position `a`), so sampling `(t, P, a)` uniformly is an off-policy replay with full exploration.

use burn::grad_clipping::GradientClippingConfig;
use burn::optim::{AdamConfig, GradientsParams};
use burn::prelude::*;
use burn::tensor::activation::log_softmax;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha12Rng;

use crate::config::HrlConfig;
use crate::data::Features;
use crate::demo::demo_policy;
use crate::error::HrlError;
use crate::memory::{DualMemory, MemoryItem};
use crate::nets::{meta_q, Expert, Inputs, Manager};
use crate::policy::{ExpertTable, Q_PER_ROW};
use crate::regimes::EXPERTS;

const CLIP_NORM: f32 = 5.0;

fn int_column(values: &[i64], device: &Device) -> Tensor<2, Int> {
    Tensor::<2, Int>::from_data(TensorData::new(values.to_vec(), [values.len(), 1]), device)
}

fn float_column(values: &[f32], device: &Device) -> Tensor<2> {
    Tensor::<2>::from_data(TensorData::new(values.to_vec(), [values.len(), 1]), device)
}

fn scalar(tensor: Tensor<1>) -> f64 {
    let value: f32 = tensor.into_scalar();
    f64::from(value)
}

fn read(tensor: Tensor<2>) -> Result<Vec<f32>, HrlError> {
    tensor
        .into_data()
        .try_to_vec::<f32>()
        .map_err(|e| HrlError::Model(format!("reading a tensor: {e:?}")))
}

/// One sampled transition batch.
struct Sample {
    rows: Vec<usize>,
    next_rows: Vec<usize>,
    positions: Vec<f32>,
    actions: Vec<i64>,
    next_positions: Vec<f32>,
    rewards: Vec<f32>,
    /// Probability of action 1 under the demonstration policy.
    demo_one: Vec<f32>,
}

fn sample(
    pool: &[usize],
    features: &Features,
    demo: &[f32],
    config: &HrlConfig,
    rng: &mut ChaCha12Rng,
) -> Sample {
    let n = config.batch;
    let mut out = Sample {
        rows: Vec::with_capacity(n),
        next_rows: Vec::with_capacity(n),
        positions: Vec::with_capacity(n),
        actions: Vec::with_capacity(n),
        next_positions: Vec::with_capacity(n),
        rewards: Vec::with_capacity(n),
        demo_one: Vec::with_capacity(n),
    };
    for _ in 0..n {
        let row = pool[rng.gen_range(0..pool.len())];
        let position = rng.gen_range(0..2usize);
        let action = rng.gen_range(0..2usize);
        out.rows.push(row);
        out.next_rows.push(row + 1);
        out.positions.push(position as f32);
        out.actions.push(action as i64);
        out.next_positions.push(action as f32);
        out.rewards
            .push(features.reward(row, position as f32, action as f32, config));
        let base = 4 * row + 2 * position;
        out.demo_one.push(demo_policy(
            demo[base],
            demo[base + 1],
            config.demo_temperature,
        ));
    }
    out
}

/// `KL(softmax(q / T) || demo)` averaged over the batch; `demo_one` is the demo's P(action 1).
fn kl_to_demo(q: Tensor<2>, demo_one: &[f32], temperature: f32, device: &Device) -> Tensor<1> {
    let n = demo_one.len();
    let mut probs = Vec::with_capacity(2 * n);
    for &p in demo_one {
        probs.push((1.0 - p).clamp(1e-6, 1.0));
        probs.push(p.clamp(1e-6, 1.0));
    }
    let log_demo = Tensor::<2>::from_data(TensorData::new(probs, [n, 2]), device).log();
    let log_pi = log_softmax(q.div_scalar(temperature), 1);
    let pi = log_pi.clone().exp();
    (pi * (log_pi - log_demo)).sum_dim(1).mean()
}

fn optimizer() -> burn::optim::ModuleOptimizer {
    AdamConfig::new()
        .with_grad_clipping(Some(GradientClippingConfig::Norm(CLIP_NORM)))
        .init()
}

/// What both trainers read: the features and the demonstration action values over them.
#[derive(Clone, Copy)]
pub struct Material<'a> {
    /// Standardised features of the whole dataset.
    pub features: &'a Features,
    /// [`crate::demo::demo_q`] over the same rows.
    pub demo: &'a [f32],
}

/// Checkpoint selection: every `every` steps the model is scored on held-out validation rows and
/// the best-scoring copy is the one returned. Training never sees the rows it is scored on.
pub struct Monitor<'a, M> {
    /// Steps between scores; the last step is always scored.
    pub every: usize,
    /// Scores a model; higher is better.
    pub score: &'a mut dyn FnMut(&M) -> Result<f64, HrlError>,
}

/// What a trainer reports to and asks of its caller.
pub struct Hooks<'a, M> {
    /// Receives a progress line now and then.
    pub log: &'a mut dyn FnMut(String),
    /// Checkpoint selection, or `None` to keep the last step.
    pub monitor: Option<Monitor<'a, M>>,
}

impl<'a, M> Hooks<'a, M> {
    /// Hooks that only log: the last step is kept.
    pub fn logging(log: &'a mut dyn FnMut(String)) -> Self {
        Self { log, monitor: None }
    }
}

/// The best-scoring copy seen so far; a later model wins a tie.
struct Best<M> {
    score: f64,
    step: usize,
    model: M,
}

impl<M: Clone> Best<M> {
    fn offer(best: &mut Option<Best<M>>, score: f64, step: usize, model: &M) {
        if !best.as_ref().is_some_and(|b| score < b.score) {
            *best = Some(Best {
                score,
                step,
                model: model.clone(),
            });
        }
    }
}

/// A freshly initialised expert: the weights come from the process-wide generator, which
/// `seed` resets, so initialise experts one after another.
pub fn init_expert(config: &HrlConfig, seed: u64, device: &Device) -> Expert {
    device.seed(seed);
    Expert::new(config, device)
}

/// Trains one expert by double DQN with a KL term towards the demonstration policy.
///
/// `rows` are the decision rows of the expert's regime subset; `demo` is [`crate::demo::demo_q`]
/// over the whole dataset. `log` receives a progress line now and then.
pub fn train_expert(
    material: Material<'_>,
    rows: &[usize],
    config: &HrlConfig,
    seed: u64,
    device: &Device,
    hooks: Hooks<'_, Expert>,
) -> Result<Expert, HrlError> {
    let expert = init_expert(config, seed, device);
    fit_expert(material, rows, config, seed, device, expert, hooks)
}

/// Trains an already initialised expert (see [`train_expert`]); it touches no process-wide
/// state, so several experts can be fitted in parallel threads.
pub fn fit_expert(
    material: Material<'_>,
    rows: &[usize],
    config: &HrlConfig,
    seed: u64,
    device: &Device,
    mut expert: Expert,
    hooks: Hooks<'_, Expert>,
) -> Result<Expert, HrlError> {
    if rows.is_empty() {
        return Err(HrlError::Insufficient(
            "an expert has no training rows".to_string(),
        ));
    }
    let Material { features, demo } = material;
    let Hooks { log, mut monitor } = hooks;
    let mut best: Option<Best<Expert>> = None;
    let mut rng = ChaCha12Rng::seed_from_u64(seed);
    let mut target = expert.clone();
    let mut optim = optimizer();
    let (mut td_sum, mut kl_sum) = (0.0f64, 0.0f64);
    for step in 1..=config.expert_steps {
        let s = sample(rows, features, demo, config, &mut rng);
        let now = Inputs::new(
            &features.state(&s.rows, config),
            &s.positions,
            config,
            device,
        );
        let next = Inputs::new(
            &features.state(&s.next_rows, config),
            &s.next_positions,
            config,
            device,
        );
        let actions = int_column(&s.actions, device);
        let q = expert.forward(&now);
        let q_taken = q.clone().gather(1, actions);

        let best_next = expert.forward(&next).detach().argmax(1);
        let value_next = target.forward(&next).detach().gather(1, best_next);
        let y = float_column(&s.rewards, device) + value_next.mul_scalar(config.gamma);
        let td = (q_taken - y).powf_scalar(2.0).mean();
        let kl = kl_to_demo(q, &s.demo_one, config.demo_temperature, device);
        let loss = td.clone() + kl.clone().mul_scalar(config.kl_weight);
        td_sum += scalar(td);
        kl_sum += scalar(kl);

        let grads = GradientsParams::from_grads(loss.backward(), &expert);
        expert = optim.step(config.learning_rate, expert, grads);
        if step % config.target_sync == 0 {
            target = expert.clone();
        }
        if step % 500 == 0 || step == config.expert_steps {
            log(format!(
                "  step {step}/{}: td {:.4} kl {:.4}",
                config.expert_steps,
                td_sum / 500.0,
                kl_sum / 500.0
            ));
            td_sum = 0.0;
            kl_sum = 0.0;
        }
        if let Some(monitor) = monitor.as_mut() {
            if step % monitor.every.max(1) == 0 || step == config.expert_steps {
                let score = (monitor.score)(&expert)?;
                log(format!("  checkpoint {step}: validation score {score:+.4}"));
                Best::offer(&mut best, score, step, &expert);
            }
        }
    }
    match best {
        Some(best) => {
            log(format!(
                "  kept the checkpoint of step {} (validation score {:+.4})",
                best.step, best.score
            ));
            Ok(best.model)
        }
        None => Ok(expert),
    }
}

/// Trains the manager on frozen experts, with the dual memory.
///
/// `table` holds the experts' values on the manager's pool rows and on the row after each (so the
/// next state's values are looked up, not recomputed).
pub fn train_manager(
    material: Material<'_>,
    pool: &[usize],
    table: &ExpertTable,
    config: &HrlConfig,
    seed: u64,
    device: &Device,
    hooks: Hooks<'_, Manager>,
) -> Result<Manager, HrlError> {
    if pool.is_empty() {
        return Err(HrlError::Insufficient(
            "the manager has no training rows".to_string(),
        ));
    }
    let Material { features, demo } = material;
    let Hooks { log, mut monitor } = hooks;
    let mut best: Option<Best<Manager>> = None;
    device.seed(seed);
    let mut rng = ChaCha12Rng::seed_from_u64(seed);
    let mut manager = Manager::new(config, device);
    let mut target = manager.clone();
    let mut optim = optimizer();
    let mut memory = DualMemory::new(config);
    let use_memory = config.memory_weight > 0.0 || config.coordination_weight > 0.0;
    let mut sums = [0.0f64; 4];
    for step in 1..=config.manager_steps {
        let s = sample(pool, features, demo, config, &mut rng);
        let n = s.rows.len();
        let now = Inputs::new(
            &features.state(&s.rows, config),
            &s.positions,
            config,
            device,
        );
        let next = Inputs::new(
            &features.state(&s.next_rows, config),
            &s.next_positions,
            config,
            device,
        );
        let expert_values = |rows: &[usize], positions: &[f32]| -> Result<Tensor<3>, HrlError> {
            let mut flat = Vec::with_capacity(rows.len() * EXPERTS * 2);
            for (&row, &p) in rows.iter().zip(positions) {
                let i = table
                    .index(row)
                    .ok_or_else(|| HrlError::Insufficient(format!("row {row} is not tabulated")))?;
                flat.extend_from_slice(&table.at(i, p as usize));
            }
            Ok(Tensor::<3>::from_data(
                TensorData::new(flat, [rows.len(), EXPERTS, 2]),
                device,
            ))
        };
        let q_now = expert_values(&s.rows, &s.positions)?;
        let q_next = expert_values(&s.next_rows, &s.next_positions)?;

        let (weights, latent) = manager.forward(&now);
        let meta = meta_q(weights.clone(), q_now);
        let taken = meta.clone().gather(1, int_column(&s.actions, device));

        let (online_w, _) = manager.forward(&next);
        let best_next = meta_q(online_w, q_next.clone()).detach().argmax(1);
        let (target_w, _) = target.forward(&next);
        let value_next = meta_q(target_w, q_next).detach().gather(1, best_next);
        let y = float_column(&s.rewards, device) + value_next.mul_scalar(config.gamma);
        let td_error = taken.clone() - y;
        let td = td_error.clone().powf_scalar(2.0).mean();
        let kl = kl_to_demo(meta.clone(), &s.demo_one, config.demo_temperature, device);
        let mut loss = td.clone() + kl.clone().mul_scalar(config.kl_weight);

        let latent_values = read(latent.clone().detach())?;
        let weight_values = read(weights.clone().detach())?;
        let taken_values = read(taken.clone().detach())?;
        let td_values = read(td_error.detach())?;
        let hidden = config.hidden;
        let (mut mem_loss, mut coord_loss) = (0.0f64, 0.0f64);
        if use_memory {
            let (mut q_mem, mut mask, mut w_mem, mut c_mem) = (
                vec![0.0f32; n],
                vec![0.0f32; n],
                vec![0.0f32; n * EXPERTS],
                vec![0.0f32; n],
            );
            for i in 0..n {
                let latent_i = &latent_values[i * hidden..(i + 1) * hidden];
                if let Some(found) = memory.retrieve(latent_i, s.actions[i] as u8, step as u64) {
                    q_mem[i] = found.value;
                    mask[i] = 1.0;
                    c_mem[i] = found.confidence;
                    w_mem[i * EXPERTS..(i + 1) * EXPERTS].copy_from_slice(&found.weights);
                }
            }
            let mask_t = float_column(&mask, device);
            let mem =
                ((taken.clone() - float_column(&q_mem, device)).powf_scalar(2.0) * mask_t).mean();
            let w_mem_t = Tensor::<2>::from_data(TensorData::new(w_mem, [n, EXPERTS]), device);
            let coord = ((weights.clone() - w_mem_t).powf_scalar(2.0).sum_dim(1)
                * float_column(&c_mem, device))
            .mean();
            mem_loss = scalar(mem.clone());
            coord_loss = scalar(coord.clone());
            loss = loss
                + mem.mul_scalar(config.memory_weight)
                + coord.mul_scalar(config.coordination_weight);
        }
        sums[0] += scalar(td);
        sums[1] += scalar(kl);
        sums[2] += mem_loss;
        sums[3] += coord_loss;

        let grads = GradientsParams::from_grads(loss.backward(), &manager);
        manager = optim.step(config.learning_rate, manager, grads);
        if step % config.target_sync == 0 {
            target = manager.clone();
        }

        if use_memory {
            for i in 0..n {
                let mut w = [0.0f32; EXPERTS];
                w.copy_from_slice(&weight_values[i * EXPERTS..(i + 1) * EXPERTS]);
                memory.insert(MemoryItem {
                    latent: latent_values[i * hidden..(i + 1) * hidden].to_vec(),
                    action: s.actions[i] as u8,
                    weights: w,
                    value: taken_values[i],
                    step: step as u64,
                    priority: td_values[i].abs(),
                });
            }
        }
        if step % 250 == 0 || step == config.manager_steps {
            let m = sums.map(|v| v / 250.0);
            log(format!(
                "  manager step {step}/{}: td {:.4} kl {:.4} mem {:.4} coord {:.4} (memory {}+{})",
                config.manager_steps,
                m[0],
                m[1],
                m[2],
                m[3],
                memory.short_len(),
                memory.long_len()
            ));
            sums = [0.0; 4];
        }
        if let Some(monitor) = monitor.as_mut() {
            if step % monitor.every.max(1) == 0 || step == config.manager_steps {
                let score = (monitor.score)(&manager)?;
                log(format!("  checkpoint {step}: validation score {score:+.4}"));
                Best::offer(&mut best, score, step, &manager);
            }
        }
    }
    let _ = Q_PER_ROW;
    match best {
        Some(best) => {
            log(format!(
                "  kept the checkpoint of step {} (validation score {:+.4})",
                best.step, best.score
            ));
            Ok(best.model)
        }
        None => Ok(manager),
    }
}
