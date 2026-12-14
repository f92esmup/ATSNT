//! End to end on a market with a planted signal: the expert learns it, a second run with the same
//! seed is bit-identical, and the manager trains with its memory.

use burn::prelude::*;
use hrl::config::HrlConfig;
use hrl::data::{Dataset, Features, Standardizer, FEATURES};
use hrl::demo::demo_q;
use hrl::nets::Expert;
use hrl::policy::{expert_q, manager_q, paper_metrics, rollout, ExpertTable};
use hrl::regimes::EXPERTS;
use hrl::train::{train_expert, train_manager, Hooks, Material};
use std::sync::Mutex;

/// Weight initialisation draws from a process-wide generator, so trainings must not interleave.
static SERIAL: Mutex<()> = Mutex::new(());

fn small_config() -> HrlConfig {
    HrlConfig {
        hidden: 16,
        r_min: 4,
        r_max: 8,
        batch: 64,
        expert_steps: 250,
        manager_steps: 60,
        target_sync: 50,
        learning_rate: 3e-3,
        short_memory: 256,
        long_memory: 32,
        manager_pool: 2000,
        ..HrlConfig::default()
    }
}

/// Next-minute return is +0.2 % when the 1-minute return feature is positive, -0.2 % otherwise.
fn planted_market(rows: usize) -> Dataset {
    let (mut ts, mut close, mut raw) = (Vec::new(), Vec::new(), Vec::new());
    let mut price = 100.0f64;
    let mut state = 99u64;
    let mut next_signal = 1.0f32;
    for i in 0..rows {
        let signal = next_signal;
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        next_signal = if (state >> 40) & 1 == 0 { 1.0 } else { -1.0 };
        ts.push(i as i64 * 60_000);
        close.push(price);
        let mut row = vec![0.0f32; FEATURES];
        for (c, v) in row.iter_mut().enumerate() {
            let jitter = (((state >> (c % 20)) & 7) as f32) / 40.0;
            *v = jitter;
        }
        row[8] = signal; // 1m_ret
        row[7] = signal * 0.5 + 0.1;
        raw.extend(row);
        price *= 1.0 + 0.002 * f64::from(signal);
    }
    Dataset { ts, close, raw }
}

fn setup(config: &HrlConfig) -> (Dataset, Features, Vec<usize>, Vec<usize>) {
    let data = planted_market(6000);
    let train_range = 0..4500;
    let standardizer = Standardizer::fit(&data, train_range.clone()).unwrap();
    let features = Features::new(&data, &standardizer, config);
    let train = features.valid_rows(train_range);
    let test = features.valid_rows(4600..5900);
    (data, features, train, test)
}

#[test]
fn an_expert_learns_the_signal_and_retraining_is_bit_identical() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let config = small_config();
    let (_, features, train, test) = setup(&config);
    let demo = demo_q(&features, &config);
    let material = Material {
        features: &features,
        demo: &demo,
    };
    let device = Device::flex().autodiff();
    let mut quiet = |_: String| {};

    let expert = train_expert(
        material,
        &train,
        &config,
        5,
        &device,
        Hooks::logging(&mut quiet),
    )
    .unwrap();
    let q = expert_q(&expert, &features, &test, &config, &device).unwrap();
    let held = rollout(&q, &test, &features);
    let learned = paper_metrics(&features, &test, &held, config.fee);
    assert!(
        learned.trr > 0.5,
        "the expert should exploit a planted 0.2 % edge: {learned:?}"
    );

    let again = train_expert(
        material,
        &train,
        &config,
        5,
        &device,
        Hooks::logging(&mut quiet),
    )
    .unwrap();
    let q_again = expert_q(&again, &features, &test, &config, &device).unwrap();
    let worst = q
        .iter()
        .zip(&q_again)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(worst == 0.0, "max diff between two runs: {worst}");
    assert_eq!(q, q_again, "same seed, same weights");

    let other = train_expert(
        material,
        &train,
        &config,
        6,
        &device,
        Hooks::logging(&mut quiet),
    )
    .unwrap();
    let q_other = expert_q(&other, &features, &test, &config, &device).unwrap();
    assert_ne!(q, q_other, "another seed trains another network");
}

#[test]
fn the_manager_trains_on_frozen_experts_and_fills_its_memory() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = small_config();
    config.expert_steps = 40;
    let (_, features, train, test) = setup(&config);
    let demo = demo_q(&features, &config);
    let material = Material {
        features: &features,
        demo: &demo,
    };
    let device = Device::flex().autodiff();
    let mut lines = Vec::new();
    let mut log = |line: String| lines.push(line);

    let experts: Vec<Expert> = (0..EXPERTS)
        .map(|i| {
            train_expert(
                material,
                &train,
                &config,
                10 + i as u64,
                &device,
                Hooks::logging(&mut |_| {}),
            )
            .unwrap()
        })
        .collect();
    let mut rows: Vec<usize> = train.iter().step_by(3).copied().collect();
    let next: Vec<usize> = rows.iter().map(|r| r + 1).collect();
    rows.extend(next);
    rows.sort_unstable();
    rows.dedup();
    let table = ExpertTable::build(&experts, &features, rows, &config, &device).unwrap();
    let pool: Vec<usize> = train.iter().step_by(3).copied().collect();
    let manager = train_manager(
        material,
        &pool,
        &table,
        &config,
        3,
        &device,
        Hooks::logging(&mut log),
    )
    .unwrap();
    assert!(lines.iter().any(|l| l.contains("memory")), "{lines:?}");

    let eval_rows: Vec<usize> = test.iter().step_by(2).copied().collect();
    let eval_table =
        ExpertTable::build(&experts, &features, eval_rows.clone(), &config, &device).unwrap();
    let q = manager_q(&manager, &eval_table, &features, &config, &device).unwrap();
    assert_eq!(q.len(), eval_rows.len() * 4);
    assert!(q.iter().all(|v| v.is_finite()));
}

#[test]
fn the_experiment_with_threads_and_checkpoints_is_reproducible() {
    use hrl::pipeline::{Experiment, Split, Variant};
    use hrl::regimes::RegimeConfig;

    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let config = HrlConfig {
        expert_steps: 60,
        manager_steps: 30,
        checkpoint_every: 20,
        validation_blocks: 2,
        ..small_config()
    };
    let data = planted_market(6000);
    let run = || {
        let experiment = Experiment {
            data: &data,
            split: Split {
                train: 0..4000,
                validation: 4000..5000,
                test: Some(5000..5900),
            },
            config: config.clone(),
            regimes: RegimeConfig {
                sample_every: 5,
                min_size: 4,
                jump: 2,
                trend_penalty: 0.05,
                vol_penalty: 0.05,
                liq_penalty: 0.05,
                ..RegimeConfig::default()
            },
        };
        let mut lines = Vec::new();
        let outcomes = experiment
            .run(&[Variant::SingleAgent, Variant::Full], &mut |l| {
                lines.push(l)
            })
            .unwrap();
        (outcomes, lines)
    };
    let (first, lines) = run();
    let (second, _) = run();
    assert!(
        lines.iter().any(|l| l.contains("kept the checkpoint")),
        "{lines:?}"
    );
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.validation.held, b.validation.held, "{:?}", a.variant);
        assert_eq!(
            a.test.as_ref().map(|t| &t.held),
            b.test.as_ref().map(|t| &t.held)
        );
    }
}
