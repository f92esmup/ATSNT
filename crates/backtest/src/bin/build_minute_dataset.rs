// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Builds the one-minute feature dataset of the hierarchical agents (`docs/plan/medalhft.md`).
//!
//! Reads the klines and book-depth CSV files that `fetch_minute_data` left on disk, runs the causal
//! [`MinuteFeatureEngine`] and writes one CSV row per minute plus a manifest with the SHA-256 of
//! the CSV, the settings and the counts. A gap in the klines resets the engine, so no feature
//! window ever spans missing minutes; consumers split episodes wherever two rows are not exactly
//! one minute apart.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use adapters::{parse_book_depth, parse_klines, read_csv};
use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use clap::Parser;
use domain::analytics::{
    DepthSnapshot, MinuteFeatureEngine, MINUTE_FEATURE_NAMES, MINUTE_MS, MINUTE_WARM_UP,
};

#[derive(Parser, Debug)]
#[command(
    name = "build_minute_dataset",
    about = "Builds the 1-minute causal feature dataset from klines and bookDepth CSV files"
)]
struct Args {
    /// Directory written by `fetch_minute_data` (holds `klines1m/` and `bookDepth/`).
    #[arg(long, default_value = "data/minute")]
    data: PathBuf,

    /// Symbol, for example BTCUSDT.
    #[arg(long, default_value = "BTCUSDT")]
    symbol: String,

    /// First row day, inclusive (UTC, YYYY-MM-DD).
    #[arg(long)]
    from: String,

    /// Last row day, exclusive (UTC, YYYY-MM-DD).
    #[arg(long)]
    to: String,

    /// Output CSV path; the manifest is written next to it as `<path>.manifest.json`.
    #[arg(long)]
    output: PathBuf,
}

fn parse_day(text: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .with_context(|| format!("`{text}` is not a YYYY-MM-DD date"))
}

fn day_ms(date: NaiveDate) -> Result<i64> {
    Ok(date
        .and_hms_opt(0, 0, 0)
        .context("a date has a midnight")?
        .and_utc()
        .timestamp_millis())
}

/// Sorted CSV files of a folder whose name ends in `-YYYY-MM[-DD].csv`, from `start_key` on
/// (a `YYYY-MM` or `YYYY-MM-DD` prefix compared as text) and before `end_key`.
fn csv_files(dir: &Path, start_key: &str, end_key: &str) -> Result<Vec<PathBuf>> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("csv") {
            continue;
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        // Keep the date part: the last 10 or 7 characters after the final prefix dashes.
        let key: String = stem
            .rsplit('-')
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("-");
        let key = if key.len() >= 10 && key.as_bytes()[4] == b'-' {
            key
        } else {
            stem.rsplit('-')
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("-")
        };
        if key.as_str() >= start_key && key.as_str() < end_key {
            files.push((key, path));
        }
    }
    files.sort();
    Ok(files.into_iter().map(|(_, p)| p).collect())
}

/// Lazily reads the daily book-depth files in time order.
struct DepthFeed {
    files: VecDeque<PathBuf>,
    pending: VecDeque<DepthSnapshot>,
}

impl DepthFeed {
    /// Pushes every snapshot taken at or before `ts_ms` into the engine.
    fn feed_until(&mut self, ts_ms: i64, engine: &mut MinuteFeatureEngine) -> Result<()> {
        loop {
            while self.pending.front().is_some_and(|s| s.ts_ms <= ts_ms) {
                if let Some(snapshot) = self.pending.pop_front() {
                    engine.push_depth(snapshot);
                }
            }
            if !self.pending.is_empty() {
                return Ok(());
            }
            let Some(path) = self.files.pop_front() else {
                return Ok(());
            };
            let text = read_csv(&path)?;
            self.pending = parse_book_depth(&text)
                .with_context(|| format!("{}", path.display()))?
                .into();
        }
    }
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
    let from = parse_day(&args.from)?;
    let to = parse_day(&args.to)?;
    if from >= to {
        bail!("--from must be before --to");
    }
    let (from_ms, to_ms) = (day_ms(from)?, day_ms(to)?);
    let sym = args.symbol.to_uppercase();

    // One day of history before `from`, so the first row of `from` already has its warm-up.
    let history_start = from - chrono::Duration::days(1);
    let kline_dir = args.data.join("klines1m").join(&sym);
    let depth_dir = args.data.join("bookDepth").join(&sym);
    let kline_files = csv_files(
        &kline_dir,
        &history_start.format("%Y-%m").to_string(),
        &to.format("%Y-%m-%d").to_string(),
    )?;
    let depth_files = csv_files(
        &depth_dir,
        &history_start.format("%Y-%m-%d").to_string(),
        &to.format("%Y-%m-%d").to_string(),
    )?;
    if kline_files.is_empty() || depth_files.is_empty() {
        bail!(
            "no klines ({}) or book-depth files ({}) found under {}",
            kline_files.len(),
            depth_files.len(),
            args.data.display()
        );
    }
    println!(
        "[*] {} kline files, {} book-depth files",
        kline_files.len(),
        depth_files.len()
    );

    let mut depth = DepthFeed {
        files: depth_files.into(),
        pending: VecDeque::new(),
    };
    let mut engine = MinuteFeatureEngine::new();
    let mut writer = BufWriter::new(File::create(&args.output)?);
    write!(writer, "ts_ms,close")?;
    for name in MINUTE_FEATURE_NAMES {
        write!(writer, ",{name}")?;
    }
    writeln!(writer)?;

    let (mut rows, mut bars, mut gaps) = (0u64, 0u64, 0u64);
    let (mut first_row, mut last_row) = (None, 0i64);
    let mut previous_open: Option<i64> = None;
    'files: for path in &kline_files {
        let text = read_csv(path)?;
        for bar in parse_klines(&text).with_context(|| format!("{}", path.display()))? {
            if bar.close_ms() > to_ms {
                break 'files;
            }
            if bar.open_time_ms < day_ms(history_start)? {
                continue;
            }
            bars += 1;
            if previous_open.is_some_and(|p| bar.open_time_ms != p + MINUTE_MS) {
                gaps += 1;
                // Keep the book, drop the price history: windows must not span the gap.
                engine = MinuteFeatureEngine::new();
            }
            previous_open = Some(bar.open_time_ms);
            depth.feed_until(bar.close_ms(), &mut engine)?;
            let close_ms = bar.close_ms();
            if let Some(row) = engine.push_bar(bar)? {
                if close_ms >= from_ms {
                    write!(writer, "{},{}", row.close_ms, row.close)?;
                    for value in row.values {
                        write!(writer, ",{}", value.round_dp(6))?;
                    }
                    writeln!(writer)?;
                    rows += 1;
                    first_row.get_or_insert(row.close_ms);
                    last_row = row.close_ms;
                }
            }
        }
    }
    writer.flush()?;
    drop(writer);
    let first_row = first_row.context("no row was produced: not enough history or book data")?;

    let manifest = serde_json::json!({
        "csv": args.output.file_name().map(|n| n.to_string_lossy().to_string()),
        "sha256": sha256_hex(&args.output)?,
        "symbol": sym,
        "rows": rows,
        "bars_read": bars,
        "kline_gaps": gaps,
        "first_row_close_ms": first_row,
        "last_row_close_ms": last_row,
        "from": args.from,
        "to": args.to,
        "features": MINUTE_FEATURE_NAMES.to_vec(),
        "warm_up_minutes": MINUTE_WARM_UP,
    });
    let manifest_path = PathBuf::from(format!("{}.manifest.json", args.output.display()));
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;
    println!(
        "[*] {rows} rows from {bars} bars, {gaps} gaps; manifest {}",
        manifest_path.display()
    );
    Ok(())
}
