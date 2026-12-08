//! What P5 promises: the training is deterministic, the decimal model reproduces the trained one,
//! the booster learns real structure and does not invent it from noise.

use ml::{auc, export_ensemble, train, GbdtParams, ModelFile, TrainingSet, MODEL_FEATURE_COUNT};
use rust_decimal::Decimal;

/// A small deterministic generator (no dependency, same numbers everywhere).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    /// A decimal in [-1, 1) with three places.
    fn value(&mut self) -> Decimal {
        Decimal::new((self.next() % 2000) as i64 - 1000, 3)
    }
}

/// Rows whose label is 1 when `x0 + x1 > 0`, flipped with probability `noise_pct` percent.
fn synthetic(rows: usize, seed: u64, noise_pct: u64) -> TrainingSet {
    let mut rng = Lcg(seed);
    let mut data = Vec::new();
    let mut y = Vec::new();
    for _ in 0..rows {
        let row: Vec<Decimal> = (0..MODEL_FEATURE_COUNT).map(|_| rng.value()).collect();
        let mut label = row[0] + row[1] > Decimal::ZERO;
        if rng.next() % 100 < noise_pct {
            label = !label;
        }
        y.push(if label { 1.0 } else { 0.0 });
        data.push(row);
    }
    let times = (0..rows as i64).collect();
    TrainingSet::from_rows(data, y, times).unwrap()
}

fn params() -> GbdtParams {
    GbdtParams {
        iterations: 60,
        early_stopping_rounds: None,
        ..GbdtParams::default()
    }
}

fn booster_json(set: &TrainingSet, params: &GbdtParams) -> String {
    train(set, params, None)
        .unwrap()
        .booster
        .json_dump()
        .unwrap()
}

#[test]
fn training_twice_gives_the_same_bytes_and_the_seed_matters() {
    let set = synthetic(600, 7, 5);
    let a = booster_json(&set, &params());
    let b = booster_json(&set, &params());
    assert_eq!(a, b, "the same inputs must give the same model");

    let other_seed = GbdtParams {
        seed: 43,
        ..params()
    };
    assert_ne!(a, booster_json(&set, &other_seed), "the seed is not used");

    let model_a = train(&set, &params(), None).unwrap();
    let model_b = train(&set, &params(), None).unwrap();
    assert_eq!(
        model_a.to_file("x").to_json().unwrap(),
        model_b.to_file("x").to_json().unwrap()
    );
}

#[test]
fn the_decimal_model_reproduces_the_trained_one() {
    let set = synthetic(600, 11, 10);
    let model = train(&set, &params(), None).unwrap();
    let float = model.predict_probabilities(&set);
    let mut worst = 0.0_f64;
    for (row, expected) in set.decimal_rows.iter().zip(&float) {
        let got = model.ensemble.predict_probability(row).unwrap();
        let got: f64 = got.to_string().parse().unwrap();
        worst = worst.max((got - expected).abs());
    }
    assert!(worst < 1e-9, "decimal and float models differ by {worst}");

    // Rows the trainer never saw, including ones that sit exactly on a threshold.
    let fresh = synthetic(300, 99, 10);
    let float = model.predict_probabilities(&fresh);
    for (row, expected) in fresh.decimal_rows.iter().zip(&float) {
        let got: f64 = model
            .ensemble
            .predict_probability(row)
            .unwrap()
            .to_string()
            .parse()
            .unwrap();
        assert!((got - expected).abs() < 1e-9);
    }
    // Exporting again gives the same trees.
    assert_eq!(export_ensemble(&model.booster).unwrap(), model.ensemble);
}

#[test]
fn it_learns_structure_and_does_not_invent_it() {
    let train_set = synthetic(1500, 3, 5);
    let test_set = synthetic(600, 4, 5);
    let model = train(&train_set, &params(), None).unwrap();
    let held_out = auc(&test_set.y, &model.predict_probabilities(&test_set));
    assert!(held_out > 0.9, "held-out AUC {held_out}");
    // The signal sits in columns 0 and 1; they carry the gain.
    let top = model
        .gain
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, _)| i)
        .unwrap();
    assert!(top == 0 || top == 1, "most gain is in column {top}");

    // The same features with labels that carry no information: no skill out of sample.
    let mut rng = Lcg(5);
    let mut noise = train_set.clone();
    for label in &mut noise.y {
        *label = (rng.next() % 2) as f64;
    }
    let noise = TrainingSet::from_rows(
        noise.decimal_rows.clone(),
        noise.y.clone(),
        noise.decision_ms.clone(),
    )
    .unwrap();
    let mut shuffled_test = test_set.clone();
    for label in &mut shuffled_test.y {
        *label = (rng.next() % 2) as f64;
    }
    let model = train(&noise, &params(), None).unwrap();
    let skill = auc(
        &shuffled_test.y,
        &model.predict_probabilities(&shuffled_test),
    );
    assert!((skill - 0.5).abs() < 0.07, "AUC on noise {skill}");
}

#[test]
fn early_stopping_uses_fewer_trees_than_the_limit() {
    let train_set = synthetic(800, 21, 15);
    let stop_set = synthetic(400, 22, 15);
    let long = GbdtParams {
        iterations: 400,
        early_stopping_rounds: Some(10),
        ..GbdtParams::default()
    };
    let model = train(&train_set, &long, Some(&stop_set)).unwrap();
    let trees = model.ensemble.trees().len();
    assert!(trees > 0 && trees < 400, "{trees} trees");
}

#[test]
fn the_model_file_round_trips_and_refuses_inconsistent_trees() {
    let set = synthetic(300, 31, 5);
    let model = train(&set, &params(), None).unwrap();
    let file = model.to_file("abc");
    let json = file.to_json().unwrap();
    let back = ModelFile::from_json(&json).unwrap();
    assert_eq!(back, file);

    // A tree whose child points back at its parent is refused on load.
    let broken = json.replacen("\"left\": 1", "\"left\": 0", 1);
    assert_ne!(broken, json, "the fixture has no split to break");
    assert!(ModelFile::from_json(&broken).is_err());
    // Columns that do not match this build are refused.
    let renamed = json.replacen("ret_1", "ret_x", 1);
    assert!(ModelFile::from_json(&renamed).is_err());
}
