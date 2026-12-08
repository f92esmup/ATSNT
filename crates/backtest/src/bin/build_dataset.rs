// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Builds the training dataset of the viability classifier from a tick tape.
//!
//! One row per hourly candle and preset: the candle's causal features and the outcome of the long
//! trade the tick venue would have run (see `docs/plan/xgb-gate.md`). It writes the rows as CSV
//! and a manifest that records the settings, the counts and the SHA-256 of the CSV, so a model can
//! name the exact dataset it was trained on.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use adapters::TapeReader;
use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use clap::Parser;
use domain::analytics::HOUR_MS;
use domain::{DatasetBuilder, DatasetConfig, DatasetRow, LabelRules, RowStatus, TradePreset};
use ports::MarketDataStream;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

#[derive(Parser, Debug)]
#[command(
    name = "build_dataset",
    about = "Builds the viability classifier's dataset (features and tick-tape labels) as CSV"
)]
struct Args {
    /// A Parquet tape file or a directory of them, read in name order. Include the days before
    /// `--from` that the features need (about a week).
    #[arg(long)]
    data: PathBuf,

    /// Binance funding-rate CSV files (`calc_time,funding_interval_hours,last_funding_rate`).
    #[arg(long, num_args = 0..)]
    funding_csv: Vec<PathBuf>,

    /// First decision day, inclusive (UTC, YYYY-MM-DD).
    #[arg(long)]
    from: String,

    /// Last decision day, exclusive (UTC, YYYY-MM-DD).
    #[arg(long)]
    to: String,

    /// Delay of every order, in milliseconds.
    #[arg(long, default_value_t = 1_000)]
    latency_ms: i64,

    /// Taker fee as a fraction of notional.
    #[arg(long, default_value = "0.008")]
    taker_fee: Decimal,

    /// Maker fee, for the take-profit exit.
    #[arg(long, default_value = "0.004")]
    maker_fee: Decimal,

    /// Output CSV path; the manifest is written next to it as `<path>.manifest.json`.
    #[arg(long)]
    output: PathBuf,
}

fn day_ms(text: &str) -> Result<i64> {
    let date = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .with_context(|| format!("`{text}` is not a YYYY-MM-DD date"))?;
    let midnight = date.and_hms_opt(0, 0, 0).context("a date has a midnight")?;
    Ok(midnight.and_utc().timestamp_millis())
}

/// Reads Binance funding CSVs into `(settlement_ms, rate)` in time order.
fn read_funding(paths: &[PathBuf]) -> Result<Vec<(i64, Decimal)>> {
    let mut points = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        for line in text.lines().skip(1).filter(|l| !l.trim().is_empty()) {
            let fields: Vec<&str> = line.split(',').collect();
            let (Some(time), Some(rate)) = (fields.first(), fields.get(2)) else {
                bail!("{}: unexpected funding line `{line}`", path.display());
            };
            let time: i64 = time
                .trim()
                .parse()
                .with_context(|| format!("{}: bad time in `{line}`", path.display()))?;
            let rate: Decimal = rate
                .trim()
                .parse()
                .with_context(|| format!("{}: bad rate in `{line}`", path.display()))?;
            points.push((time, rate));
        }
    }
    points.sort_by_key(|(time, _)| *time);
    points.dedup_by_key(|(time, _)| *time);
    Ok(points)
}

fn sha256_hex(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn main() -> Result<()> {
    let args = Args::parse();
    let from_ms = day_ms(&args.from)?;
    let to_ms = day_ms(&args.to)?;
    let funding = read_funding(&args.funding_csv)?;
    println!(
        "[*] Funding points: {} ({} files)",
        funding.len(),
        args.funding_csv.len()
    );

    let config = DatasetConfig {
        from_ms,
        to_ms,
        rules: LabelRules {
            latency_ms: args.latency_ms,
            taker_fee: args.taker_fee,
            maker_fee: Some(args.maker_fee),
        },
        presets: TradePreset::starting_set().to_vec(),
    };
    let mut builder = DatasetBuilder::new(config.clone(), funding)?;

    println!("[*] Reading the tape from {}", args.data.display());
    let mut tape = TapeReader::open(&args.data)?;
    let mut trades: u64 = 0;
    let (mut first_ms, mut last_ms) = (None, 0);
    while let Some(trade) = tape.next_trade()? {
        first_ms.get_or_insert(trade.timestamp);
        last_ms = trade.timestamp;
        builder.push_trade(&trade)?;
        trades += 1;
    }
    let first_ms = first_ms.context("the tape is empty")?;
    if first_ms > from_ms - 7 * 24 * HOUR_MS {
        bail!(
            "the tape starts at {first_ms}, less than 7 days before --from: the features need \
             168 hourly candles of history"
        );
    }
    println!("[*] {trades} trades, {first_ms} to {last_ms} ms");
    let rows = builder.finish()?;

    let mut writer = BufWriter::new(File::create(&args.output)?);
    writeln!(writer, "{}", DatasetRow::csv_header().join(","))?;
    for row in &rows {
        writeln!(writer, "{}", row.csv_fields().join(","))?;
    }
    writer.flush()?;
    drop(writer);

    let count = |status: RowStatus| rows.iter().filter(|r| r.status == status).count();
    let mut per_preset = serde_json::Map::new();
    for preset in &config.presets {
        let of_preset: Vec<_> = rows
            .iter()
            .filter(|r| r.preset == preset.name && r.status == RowStatus::Labeled)
            .collect();
        let viable = of_preset
            .iter()
            .filter(|r| r.outcome.as_ref().is_some_and(|o| o.viable))
            .count();
        let rate = if of_preset.is_empty() {
            dec!(0)
        } else {
            (Decimal::from(viable) / Decimal::from(of_preset.len())).round_dp(4)
        };
        per_preset.insert(
            preset.name.to_string(),
            serde_json::json!({ "labeled": of_preset.len(), "viable": viable, "viable_rate": rate }),
        );
    }
    let manifest = serde_json::json!({
        "csv": args.output.file_name().map(|n| n.to_string_lossy().to_string()),
        "sha256": sha256_hex(&args.output)?,
        "rows": rows.len(),
        "labeled": count(RowStatus::Labeled),
        "unfilled": count(RowStatus::Unfilled),
        "unresolved": count(RowStatus::Unresolved),
        "per_preset": per_preset,
        "from": args.from,
        "to": args.to,
        "from_ms": from_ms,
        "to_ms": to_ms,
        "trades_read": trades,
        "tape_first_ms": first_ms,
        "tape_last_ms": last_ms,
        "latency_ms": args.latency_ms,
        "taker_fee": args.taker_fee,
        "maker_fee": args.maker_fee,
        "presets": config.presets,
    });
    let manifest_path = PathBuf::from(format!("{}.manifest.json", args.output.display()));
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;
    println!("[*] Wrote {} rows to {}", rows.len(), args.output.display());
    println!("[*] Manifest: {}", manifest_path.display());
    Ok(())
}
