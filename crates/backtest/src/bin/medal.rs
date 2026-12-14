// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Trains and evaluates the MedalHFT agents on a dataset built by `build_minute_dataset`.
//!
//! One process runs the whole experiment: MAD regimes, the six experts, the manager and the
//! ablations. For every variant and window it writes the action calendar (the `--shared-config`
//! file of the `scheduled_position` strategy, replayed on the tick simulation) and a report with
//! the metrics under the paper's accounting. The test window is read only with `--with-test`,
//! after the settings were chosen on the validation window.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, TimeZone, Utc};
use clap::Parser;
use hrl::data::Dataset;
use hrl::pipeline::{Evaluation, Experiment, Outcome, Split, Variant};
use hrl::regimes::RegimeConfig;
use hrl::HrlConfig;
use serde_json::json;

#[derive(Parser, Debug)]
#[command(
    name = "medal",
    about = "MedalHFT: regimes, experts, manager and ablations"
)]
struct Args {
    /// Dataset CSV from `build_minute_dataset`.
    #[arg(long)]
    dataset: PathBuf,

    /// Directory for the calendars and `report.json`.
    #[arg(long)]
    output_dir: PathBuf,

    /// JSON with agent settings (`HrlConfig`); missing fields keep their defaults.
    #[arg(long)]
    config: Option<PathBuf>,

    /// JSON with regime decomposition settings (`RegimeConfig`).
    #[arg(long)]
    regimes: Option<PathBuf>,

    /// Variants to run, comma separated (full, no_mad, no_observer, no_memory, single_agent,
    /// buy_and_hold).
    #[arg(long, value_delimiter = ',', default_value = "full,buy_and_hold")]
    variants: Vec<String>,

    /// Seed of weights, sampling and regime detection; overrides the configuration's.
    #[arg(long)]
    seed: Option<u64>,

    /// First day (UTC) of the validation window; the training window ends the day before.
    #[arg(long, default_value = "2024-12-26")]
    validation_from: String,

    /// First day (UTC) after the validation window.
    #[arg(long, default_value = "2025-06-19")]
    validation_to: String,

    /// First day (UTC) of the test window.
    #[arg(long, default_value = "2025-06-19")]
    test_from: String,

    /// First day (UTC) after the test window.
    #[arg(long, default_value = "2026-01-01")]
    test_to: String,

    /// First day (UTC) of the training window.
    #[arg(long, default_value = "2023-01-01")]
    train_from: String,

    /// Also evaluate the test window. Run it once, with every setting frozen.
    #[arg(long, default_value_t = false)]
    with_test: bool,
}

fn day_ms(day: &str) -> Result<i64> {
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").with_context(|| format!("date {day}"))?;
    let midnight = date.and_hms_opt(0, 0, 0).context("midnight")?;
    Ok(Utc.from_utc_datetime(&midnight).timestamp_millis())
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: Option<&PathBuf>) -> Result<T> {
    match path {
        Some(path) => {
            let text = fs::read_to_string(path).with_context(|| format!("{}", path.display()))?;
            serde_json::from_str(&text).with_context(|| format!("{}", path.display()))
        }
        None => Ok(T::default()),
    }
}

fn metrics_json(evaluation: &Evaluation) -> serde_json::Value {
    let m = &evaluation.metrics;
    json!({
        "decisions": evaluation.rows.len(),
        "trr": m.trr,
        "mdd": m.mdd,
        "avol": m.avol,
        "calmar_paper": m.calmar_paper,
        "calmar_annual": m.calmar_annual,
        "asr": m.asr,
        "trades": m.trades,
        "exposure": m.exposure,
    })
}

fn write_calendar(dir: &Path, name: &str, evaluation: &Evaluation, ts: &[i64]) -> Result<usize> {
    let steps: Vec<_> = evaluation
        .calendar(ts)
        .into_iter()
        .map(|(at_ms, long)| json!({ "at_ms": at_ms, "long": long }))
        .collect();
    let count = steps.len();
    let path = dir.join(name);
    fs::write(&path, serde_json::to_string(&json!({ "steps": steps }))?)
        .with_context(|| format!("{}", path.display()))?;
    Ok(count)
}

fn print_row(name: &str, window: &str, evaluation: &Evaluation) {
    let m = &evaluation.metrics;
    println!(
        "{name:<13} {window:<10} TRR {:>+8.2}%  MDD {:>6.2}%  ASR {:>7.2}  CR(paper) {:>8.5}  trades {:>6}  exposure {:>5.1}%",
        m.trr * 100.0,
        m.mdd * 100.0,
        m.asr,
        m.calmar_paper,
        m.trades,
        m.exposure * 100.0,
    );
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut config: HrlConfig = read_json(args.config.as_ref())?;
    if let Some(seed) = args.seed {
        config.seed = seed;
    }
    let regimes: RegimeConfig = read_json(args.regimes.as_ref())?;
    let variants = args
        .variants
        .iter()
        .map(|name| Variant::parse(name).with_context(|| format!("unknown variant {name}")))
        .collect::<Result<Vec<_>>>()?;
    if variants.is_empty() {
        bail!("no variant requested");
    }

    let text =
        fs::read_to_string(&args.dataset).with_context(|| format!("{}", args.dataset.display()))?;
    let data = Dataset::from_csv(&text)?;
    drop(text);
    let (train_from, validation_from, validation_to, test_from, test_to) = (
        day_ms(&args.train_from)?,
        day_ms(&args.validation_from)?,
        day_ms(&args.validation_to)?,
        day_ms(&args.test_from)?,
        day_ms(&args.test_to)?,
    );
    let split = Split {
        train: data.rows_between(train_from, validation_from),
        validation: data.rows_between(validation_from, validation_to),
        test: args
            .with_test
            .then(|| data.rows_between(test_from, test_to)),
    };
    println!(
        "dataset {} rows; train {:?} validation {:?} test {:?}",
        data.len(),
        split.train,
        split.validation,
        split.test
    );
    fs::create_dir_all(&args.output_dir)?;

    let experiment = Experiment {
        data: &data,
        split,
        config: config.clone(),
        regimes: regimes.clone(),
    };
    let started = std::time::Instant::now();
    let outcomes: Vec<Outcome> = experiment.run(&variants, &mut |line| println!("{line}"))?;

    let mut report = Vec::new();
    println!();
    for outcome in &outcomes {
        let name = outcome.variant.name();
        print_row(name, "validation", &outcome.validation);
        let steps = write_calendar(
            &args.output_dir,
            &format!("{name}_validation.json"),
            &outcome.validation,
            &data.ts,
        )?;
        let mut entry = json!({
            "variant": name,
            "validation": metrics_json(&outcome.validation),
            "validation_calendar_steps": steps,
        });
        if let Some(test) = &outcome.test {
            print_row(name, "test", test);
            let steps = write_calendar(
                &args.output_dir,
                &format!("{name}_test.json"),
                test,
                &data.ts,
            )?;
            entry["test"] = metrics_json(test);
            entry["test_calendar_steps"] = json!(steps);
        }
        report.push(entry);
    }
    let name = if args.with_test {
        "report_test.json"
    } else {
        "report.json"
    };
    fs::write(
        args.output_dir.join(name),
        serde_json::to_string_pretty(&json!({
            "dataset": args.dataset.display().to_string(),
            "config": config,
            "regimes": regimes,
            "seconds": started.elapsed().as_secs_f64(),
            "results": report,
        }))?,
    )?;
    println!(
        "\nwrote {} in {:.0}s",
        name,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
