// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! Downloads the one-minute klines and the `bookDepth` snapshots the minute-feature builder reads.
//!
//! Months are fetched as monthly kline archives and daily book-depth archives. A day with no
//! archive (Binance has gaps) is reported and skipped; the builder carries the last snapshot over
//! it. Files already on disk are not fetched again.

use std::path::PathBuf;

use adapters::{run_bounded, ArchiveKind, MinuteArchiveFetcher};
use anyhow::{bail, Context, Result};
use chrono::{Datelike, NaiveDate};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "fetch_minute_data",
    about = "Downloads 1-minute klines and bookDepth snapshots of a USD-M futures symbol"
)]
struct Args {
    /// Symbol, for example BTCUSDT.
    #[arg(long, default_value = "BTCUSDT")]
    symbol: String,

    /// First month, inclusive (YYYY-MM).
    #[arg(long)]
    from: String,

    /// Last month, inclusive (YYYY-MM).
    #[arg(long)]
    to: String,

    /// Output directory.
    #[arg(long, default_value = "data/minute")]
    out: PathBuf,

    /// Parallel downloads.
    #[arg(long, default_value_t = 4)]
    jobs: usize,

    /// Skip the book-depth archives (klines only).
    #[arg(long)]
    no_depth: bool,
}

fn parse_month(text: &str) -> Result<(u32, u32)> {
    let date = NaiveDate::parse_from_str(&format!("{text}-01"), "%Y-%m-%d")
        .with_context(|| format!("`{text}` is not a YYYY-MM month"))?;
    Ok((date.year() as u32, date.month()))
}

fn days_in(year: u32, month: u32) -> Result<u32> {
    let first = NaiveDate::from_ymd_opt(year as i32, month, 1).context("a valid month")?;
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year as i32 + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year as i32, month + 1, 1)
    }
    .context("a valid next month")?;
    Ok((next - first).num_days() as u32)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let (mut year, mut month) = parse_month(&args.from)?;
    let (end_year, end_month) = parse_month(&args.to)?;
    if (year, month) > (end_year, end_month) {
        bail!("--from is after --to");
    }

    let mut jobs: Vec<(ArchiveKind, u32, u32, Option<u32>)> = Vec::new();
    loop {
        jobs.push((ArchiveKind::Klines1m, year, month, None));
        if !args.no_depth {
            for day in 1..=days_in(year, month)? {
                jobs.push((ArchiveKind::BookDepth, year, month, Some(day)));
            }
        }
        if (year, month) == (end_year, end_month) {
            break;
        }
        if month == 12 {
            year += 1;
            month = 1;
        } else {
            month += 1;
        }
    }

    let fetcher = MinuteArchiveFetcher::new();
    let results = run_bounded(&jobs, args.jobs, |(kind, y, m, d)| {
        fetcher.fetch(*kind, &args.symbol, *y, *m, *d, &args.out)
    })?;

    let mut failed_klines = 0usize;
    let mut skipped_days = 0usize;
    for ((kind, y, m, d), result) in jobs.iter().zip(&results) {
        if let Err(error) = result {
            match kind {
                ArchiveKind::Klines1m => {
                    failed_klines += 1;
                    eprintln!("klines {y}-{m:02}: {error}");
                }
                ArchiveKind::BookDepth => {
                    skipped_days += 1;
                    eprintln!("bookDepth {y}-{m:02}-{:02}: {error}", d.unwrap_or(0));
                }
            }
        }
    }
    println!(
        "{} archives requested; {failed_klines} kline months failed; {skipped_days} book-depth days missing",
        jobs.len()
    );
    if failed_klines > 0 {
        bail!("some kline months could not be fetched");
    }
    Ok(())
}
