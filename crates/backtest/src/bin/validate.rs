// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Validates the viability gate on the training period only.
//!
//! Purged walk-forward and CPCV over a grid of configurations, baselines, calibration, the
//! deflated Sharpe ratio and the probability of backtest overfitting, judged against acceptance
//! checks fixed in `docs/plan/xgb-gate.md` before any result existed. The held-out validation
//! month is refused: it is read once, in P8.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use backtest::optimization::{deflated_sharpe_p_value, ReturnMoments};
use clap::Parser;
use ml::harness::{run, Report, ValidationConfig};
use ml::TrainingSet;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;

/// First day of the period that stays unread until the final experiment.
const HELD_OUT_FROM: &str = "2026-11-01";

#[derive(Parser, Debug)]
#[command(
    name = "validate",
    about = "Validates the viability gate on the training period"
)]
struct Args {
    /// Training dataset CSV from `build_dataset`; its manifest must sit next to it.
    #[arg(long)]
    dataset: PathBuf,

    /// Directory for `validation_report.json` and `validation_summary.md`.
    #[arg(long)]
    output_dir: PathBuf,
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Sample variance of the values; 0 below two.
fn variance(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)
}

fn summary(report: &Report, checks: &[ml::harness::Check], dataset_sha: &str) -> String {
    let mut out = String::new();
    let fmt = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.4}"));
    let _ = writeln!(
        out,
        "# Validation summary\n\nDataset SHA-256 `{dataset_sha}`\n"
    );
    let _ = writeln!(out, "## Walk-forward blocks (primary configuration)\n");
    let _ = writeln!(out, "| Block | Train | Test | Threshold | AUC | Logloss | Const logloss | Trades | Mean net return |");
    let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|");
    for f in &report.folds {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {:.3} | {:.4} | {:.4} | {} | {} |",
            f.block,
            f.train_rows,
            f.test_rows,
            fmt(f.threshold),
            f.auc,
            f.logloss,
            f.base_rate_logloss,
            f.trades,
            fmt(f.mean_return)
        );
    }
    let _ = writeln!(out, "\n## Baselines\n");
    let _ = writeln!(out, "| Block | Presets-only AUC | Shuffled AUC (mean/sd of 20) | Random trades | Random mean | Buy all (preset: n, mean) |");
    let _ = writeln!(out, "|---|---|---|---|---|---|");
    for b in &report.baselines {
        let buy: Vec<String> = b
            .buy_all
            .iter()
            .map(|(name, n, mean)| format!("{name}: {n}, {}", fmt(*mean)))
            .collect();
        let _ = writeln!(
            out,
            "| {} | {:.3} | {:.3} ({:.3} / {:.3}) | {} | {} | {} |",
            b.block,
            b.presets_only_auc,
            b.permuted_auc,
            b.permuted_auc_spread.0,
            b.permuted_auc_spread.1,
            b.random_trades.map_or("-".to_string(), |n| n.to_string()),
            fmt(b.random_mean_return),
            buy.join("; ")
        );
    }
    let aucs: Vec<f64> = report
        .cpcv
        .iter()
        .map(|c| c.auc)
        .filter(|a| a.is_finite())
        .collect();
    if !aucs.is_empty() {
        let mean = aucs.iter().sum::<f64>() / aucs.len() as f64;
        let min = aucs.iter().copied().fold(f64::INFINITY, f64::min);
        let max = aucs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let _ = writeln!(
            out,
            "\n## CPCV\n\n{} splits; AUC mean {mean:.3}, min {min:.3}, max {max:.3}.",
            report.cpcv.len()
        );
    }
    let _ = writeln!(out, "\n## Acceptance (fixed before the results)\n");
    for c in checks {
        let _ = writeln!(
            out,
            "- [{}] {} ({})",
            if c.passed { "x" } else { " " },
            c.name,
            c.detail
        );
    }
    let verdict = if checks.iter().all(|c| c.passed) {
        "PASS"
    } else {
        "FAIL"
    };
    let _ = writeln!(out, "\n**Verdict: {verdict}**");
    out
}

fn main() -> Result<()> {
    let args = Args::parse();
    let manifest_path = PathBuf::from(format!("{}.manifest.json", args.dataset.display()));
    let manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&manifest_path).with_context(|| manifest_path.display().to_string())?,
    )?;
    let from = manifest["from"].as_str().unwrap_or("");
    let to = manifest["to"].as_str().unwrap_or("");
    let name = args
        .dataset
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if name.starts_with("validation") || from >= HELD_OUT_FROM || to > HELD_OUT_FROM {
        bail!("refusing {name}: the validation month is read once, in the final experiment");
    }
    let bytes = fs::read(&args.dataset).with_context(|| args.dataset.display().to_string())?;
    let dataset_sha = sha256_hex(&bytes);
    if manifest["sha256"].as_str() != Some(dataset_sha.as_str()) {
        bail!("the dataset does not match its manifest's SHA-256");
    }
    let set = TrainingSet::from_csv(std::str::from_utf8(&bytes)?)?;

    let config = ValidationConfig::default();
    let report = run(&set, &config)?;

    let sharpes: Vec<f64> = report.configs.iter().filter_map(|c| c.wf_sharpe).collect();
    let dsr_p = ReturnMoments::of(&report.primary_returns).and_then(|moments| {
        deflated_sharpe_p_value(&moments, report.trials, variance(&sharpes)).to_f64()
    });
    let checks = report.checks(dsr_p);
    let passed = checks.iter().all(|c| c.passed);

    fs::create_dir_all(&args.output_dir)?;
    let json = json!({
        "dataset_sha256": dataset_sha,
        "dsr_p_value": dsr_p,
        "checks": checks,
        "passed": passed,
        "report": report,
    });
    let json_text = serde_json::to_string_pretty(&json)?;
    let md_text = summary(&report, &checks, &dataset_sha);
    fs::write(args.output_dir.join("validation_report.json"), &json_text)?;
    fs::write(args.output_dir.join("validation_summary.md"), &md_text)?;
    println!("{md_text}");
    println!(
        "validation_report.json sha256 {}",
        sha256_hex(json_text.as_bytes())
    );
    println!(
        "validation_summary.md  sha256 {}",
        sha256_hex(md_text.as_bytes())
    );
    Ok(())
}
