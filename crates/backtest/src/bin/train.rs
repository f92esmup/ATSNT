// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Trains the viability gate on a dataset built by `build_dataset`.
//!
//! The last part of the training period (by time) is held back for early stopping, with a purge
//! of the longest trade horizon between it and the rows trained on, so no trained row's label
//! reaches into it. The validation month is never an input. Writes `model.json` (the decimal
//! trees, ready for a strategy) and `report.json` (scores, calibration, feature gain), and prints
//! the SHA-256 of both so two runs can be compared.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Parser;
use domain::analytics::HOUR_MS;
use ml::{auc, brier, logloss, reliability, train, GbdtParams, TrainingSet, MODEL_FEATURE_NAMES};
use serde_json::json;

#[derive(Parser, Debug)]
#[command(name = "train", about = "Trains the boosted-tree viability gate")]
struct Args {
    /// Dataset CSV from `build_dataset`; its manifest must sit next to it.
    #[arg(long)]
    dataset: PathBuf,

    /// Directory for `model.json` and `report.json`.
    #[arg(long)]
    output_dir: PathBuf,

    /// JSON file with the booster parameters; the defaults are used when absent.
    #[arg(long)]
    params: Option<PathBuf>,

    /// Share of the period, from the end, held back for early stopping.
    #[arg(long, default_value_t = 0.2)]
    early_stop_share: f64,

    /// Hours between the training rows and the early-stopping rows (the longest horizon).
    #[arg(long, default_value_t = 96)]
    purge_hours: i64,
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write(dir: &Path, name: &str, text: &str) -> Result<String> {
    let path = dir.join(name);
    fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(sha256_hex(text.as_bytes()))
}

fn main() -> Result<()> {
    let args = Args::parse();
    if !(0.0..1.0).contains(&args.early_stop_share) {
        bail!("--early-stop-share must be in [0, 1)");
    }
    let bytes = fs::read(&args.dataset).with_context(|| args.dataset.display().to_string())?;
    let dataset_sha = sha256_hex(&bytes);
    let manifest_path = PathBuf::from(format!("{}.manifest.json", args.dataset.display()));
    let manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&manifest_path).with_context(|| manifest_path.display().to_string())?,
    )?;
    if manifest["sha256"].as_str() != Some(dataset_sha.as_str()) {
        bail!("the dataset does not match its manifest's SHA-256");
    }
    let set = TrainingSet::from_csv(std::str::from_utf8(&bytes)?)?;

    let params: GbdtParams = match &args.params {
        Some(path) => serde_json::from_str(&fs::read_to_string(path)?)?,
        None => GbdtParams::default(),
    };

    // Split by time: train | purge | early stopping.
    let first = set.decision_ms.first().copied().unwrap_or(0);
    let last = set.decision_ms.last().copied().unwrap_or(0);
    let split_ms = last - ((last - first) as f64 * args.early_stop_share) as i64;
    let train_end_ms = split_ms - args.purge_hours * HOUR_MS;
    let n_train = set.decision_ms.partition_point(|ms| *ms < train_end_ms);
    let n_stop_from = set.decision_ms.partition_point(|ms| *ms < split_ms);
    let train_set = set.slice(0, n_train)?;
    let stop_set = set.slice(n_stop_from, set.rows)?;
    let use_stop = args.early_stop_share > 0.0 && stop_set.rows > 0;

    let model = train(&train_set, &params, use_stop.then_some(&stop_set))?;

    let score = |s: &TrainingSet| {
        let p = model.predict_probabilities(s);
        json!({
            "rows": s.rows,
            "base_rate": s.y.iter().sum::<f64>() / (s.rows.max(1) as f64),
            "logloss": logloss(&s.y, &p),
            "auc": auc(&s.y, &p),
            "brier": brier(&s.y, &p),
            "reliability_deciles": reliability(&s.y, &p, 10)
                .iter()
                .map(|b| json!([b.count, b.mean_predicted, b.observed_rate]))
                .collect::<Vec<_>>(),
        })
    };
    let mut gain: Vec<(String, f64)> = MODEL_FEATURE_NAMES
        .iter()
        .map(ToString::to_string)
        .zip(model.gain.iter().copied())
        .collect();
    gain.sort_by(|a, b| b.1.total_cmp(&a.1));
    let report = json!({
        "dataset": args.dataset.display().to_string(),
        "dataset_sha256": dataset_sha,
        "params": params,
        "trees": model.ensemble.trees().len(),
        "rows_trained": train_set.rows,
        "rows_purged": n_stop_from - n_train,
        "train": score(&train_set),
        "early_stopping": if use_stop { score(&stop_set) } else { serde_json::Value::Null },
        "note": "the early-stopping set chose the number of trees, so its scores are optimistic",
        "gain_by_feature": gain,
    });

    fs::create_dir_all(&args.output_dir)?;
    let model_sha = write(
        &args.output_dir,
        "model.json",
        &model.to_file(&dataset_sha).to_json()?,
    )?;
    let report_sha = write(
        &args.output_dir,
        "report.json",
        &serde_json::to_string_pretty(&report)?,
    )?;
    println!("trees          {}", model.ensemble.trees().len());
    println!("model.json     sha256 {model_sha}");
    println!("report.json    sha256 {report_sha}");
    Ok(())
}
