//! One-minute klines and `bookDepth` snapshots from the public Binance Vision archives.
//!
//! The archives are checked against their published SHA-256 before they are read, like the tape
//! downloads. [`parse_klines`] and [`parse_book_depth`] turn the CSV text into the domain types the
//! minute-feature engine consumes; nothing here touches the network except [`MinuteArchiveFetcher`].

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::NaiveDateTime;
use domain::analytics::{DepthSnapshot, MinuteBar};
use reqwest::blocking::Client;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use zip::ZipArchive;

use crate::binance_fetcher::verify_archive_sha256;
use crate::error::AdapterError;

const BASE_URL: &str = "https://data.binance.vision";

/// The two archive families this module reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    /// Monthly one-minute klines of the USD-M futures.
    Klines1m,
    /// Daily `bookDepth` snapshots of the USD-M futures.
    BookDepth,
}

impl ArchiveKind {
    /// Folder name under the output directory.
    pub fn folder(self) -> &'static str {
        match self {
            Self::Klines1m => "klines1m",
            Self::BookDepth => "bookDepth",
        }
    }

    /// Path of the archive on the Binance Vision host. `day` selects a daily file (book depth is
    /// daily only; klines are monthly only).
    pub fn archive_path(self, symbol: &str, year: u32, month: u32, day: Option<u32>) -> String {
        let sym = symbol.to_uppercase();
        match (self, day) {
            (Self::Klines1m, _) => format!(
                "/data/futures/um/monthly/klines/{sym}/1m/{sym}-1m-{year:04}-{month:02}.zip"
            ),
            (Self::BookDepth, Some(day)) => format!(
                "/data/futures/um/daily/bookDepth/{sym}/{sym}-bookDepth-{year:04}-{month:02}-{day:02}.zip"
            ),
            (Self::BookDepth, None) => format!(
                "/data/futures/um/daily/bookDepth/{sym}/{sym}-bookDepth-{year:04}-{month:02}-01.zip"
            ),
        }
    }
}

/// Downloads archives and writes the CSV inside each one.
pub struct MinuteArchiveFetcher {
    client: Client,
    base_url: String,
}

impl Default for MinuteArchiveFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl MinuteArchiveFetcher {
    /// A fetcher against the public archive.
    pub fn new() -> Self {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            base_url: BASE_URL.to_string(),
        }
    }

    /// Points the fetcher at another origin serving the same layout (local test servers).
    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    /// Fetches one archive into `out_dir/<folder>/<SYMBOL>/<name>.csv`, unless it is already there.
    /// Returns the CSV path.
    pub fn fetch(
        &self,
        kind: ArchiveKind,
        symbol: &str,
        year: u32,
        month: u32,
        day: Option<u32>,
        out_dir: &Path,
    ) -> Result<PathBuf, AdapterError> {
        let path = kind.archive_path(symbol, year, month, day);
        let file_name = path
            .rsplit('/')
            .next()
            .unwrap_or("archive.zip")
            .replace(".zip", ".csv");
        let target = out_dir
            .join(kind.folder())
            .join(symbol.to_uppercase())
            .join(file_name);
        if target.exists() {
            return Ok(target);
        }
        let url = format!("{}{path}", self.base_url);
        let checksum = self.get(&format!("{url}.CHECKSUM"))?.text()?;
        let mut response = self.get(&url)?;
        let zip_file = tempfile::NamedTempFile::new()?;
        let mut writer = File::create(zip_file.path())?;
        std::io::copy(&mut response, &mut writer)?;
        writer.flush()?;
        verify_archive_sha256(zip_file.path(), &checksum)?;

        let mut archive = ZipArchive::new(File::open(zip_file.path())?)?;
        let index = (0..archive.len())
            .find(|&i| {
                archive
                    .by_index(i)
                    .map(|f| f.name().ends_with(".csv"))
                    .unwrap_or(false)
            })
            .ok_or_else(|| AdapterError::General("no CSV inside the archive".to_string()))?;
        let mut csv = archive.by_index(index)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        // Write beside the target, then rename, so an interrupted run leaves no partial file.
        let partial = target.with_extension("csv.part");
        let mut out = File::create(&partial)?;
        std::io::copy(&mut csv, &mut out)?;
        out.flush()?;
        fs::rename(&partial, &target)?;
        Ok(target)
    }

    fn get(&self, url: &str) -> Result<reqwest::blocking::Response, AdapterError> {
        let response = self.client.get(url).send()?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(AdapterError::General(format!(
                "Failed to download {url} (HTTP {})",
                response.status()
            )))
        }
    }
}

/// Reads a CSV file into text.
pub fn read_csv(path: &Path) -> Result<String, AdapterError> {
    let mut text = String::new();
    File::open(path)?.read_to_string(&mut text)?;
    Ok(text)
}

fn decimal(raw: &str, line: usize) -> Result<Decimal, AdapterError> {
    Decimal::from_str(raw.trim()).map_err(|_| AdapterError::DecimalParseError {
        line,
        raw: raw.to_string(),
    })
}

/// Parses a one-minute kline CSV (with or without its header row).
///
/// Columns: `open_time, open, high, low, close, volume, close_time, quote_volume, count,
/// taker_buy_volume, taker_buy_quote_volume, ignore`. A microsecond open time is read as such.
pub fn parse_klines(text: &str) -> Result<Vec<MinuteBar>, AdapterError> {
    let mut bars = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("open_time") {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        if parts.len() < 10 {
            return Err(AdapterError::MalformedLine {
                line: line_number,
                found: parts.len(),
            });
        }
        let mut open_time: i64 =
            parts[0]
                .trim()
                .parse()
                .map_err(|_| AdapterError::TimestampParseError {
                    line: line_number,
                    raw: parts[0].to_string(),
                })?;
        if open_time > 100_000_000_000_000 {
            open_time /= 1000;
        }
        bars.push(MinuteBar {
            open_time_ms: open_time,
            open: decimal(parts[1], line_number)?,
            high: decimal(parts[2], line_number)?,
            low: decimal(parts[3], line_number)?,
            close: decimal(parts[4], line_number)?,
            volume: decimal(parts[5], line_number)?,
            quote_volume: decimal(parts[7], line_number)?,
            taker_buy_volume: decimal(parts[9], line_number)?,
        });
    }
    Ok(bars)
}

/// Parses a `bookDepth` CSV (`timestamp,percentage,depth,notional`) into snapshots.
///
/// Rows of one timestamp form a snapshot; a snapshot that lacks any of the ten bands (+-1 to 5 %)
/// is dropped. Timestamps are UTC.
pub fn parse_book_depth(text: &str) -> Result<Vec<DepthSnapshot>, AdapterError> {
    let mut snapshots = Vec::new();
    let mut current: Option<(i64, [Option<Decimal>; 10])> = None;
    let mut flush = |slot: Option<(i64, [Option<Decimal>; 10])>| {
        if let Some((ts_ms, bands)) = slot {
            if bands.iter().all(Option::is_some) {
                let get = |i: usize| bands[i].unwrap_or(Decimal::ZERO);
                snapshots.push(DepthSnapshot {
                    ts_ms,
                    bid: [get(0), get(1), get(2), get(3), get(4)],
                    ask: [get(5), get(6), get(7), get(8), get(9)],
                });
            }
        }
    };
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("timestamp") {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        if parts.len() < 4 {
            return Err(AdapterError::MalformedLine {
                line: line_number,
                found: parts.len(),
            });
        }
        let ts_ms = NaiveDateTime::parse_from_str(parts[0].trim(), "%Y-%m-%d %H:%M:%S")
            .map_err(|_| AdapterError::TimestampParseError {
                line: line_number,
                raw: parts[0].to_string(),
            })?
            .and_utc()
            .timestamp_millis();
        // The band is `-5` until 2026-01-13 and `-5.00` after; from 2026-01-15 Binance also
        // publishes +-0.20 %. Only the whole-percent bands, in force since 2023, are used, so
        // the features mean the same thing over the whole history.
        let band = decimal(parts[1], line_number)?;
        let percentage: Option<i32> = if band.fract().is_zero() {
            band.to_i32()
        } else {
            None
        };
        let notional = decimal(parts[3], line_number)?;
        if current.as_ref().is_some_and(|(ts, _)| *ts != ts_ms) {
            flush(current.take());
        }
        let slot = current.get_or_insert((ts_ms, [None; 10]));
        let position = match percentage {
            Some(p @ -5..=-1) => Some((-p - 1) as usize),
            Some(p @ 1..=5) => Some(4 + p as usize),
            _ => None,
        };
        if let Some(position) = position {
            slot.1[position] = Some(notional);
        }
    }
    flush(current.take());
    Ok(snapshots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn archive_paths_follow_the_vision_layout() {
        assert_eq!(
            ArchiveKind::Klines1m.archive_path("btcusdt", 2025, 3, None),
            "/data/futures/um/monthly/klines/BTCUSDT/1m/BTCUSDT-1m-2025-03.zip"
        );
        assert_eq!(
            ArchiveKind::BookDepth.archive_path("BTCUSDT", 2025, 6, Some(9)),
            "/data/futures/um/daily/bookDepth/BTCUSDT/BTCUSDT-bookDepth-2025-06-09.zip"
        );
    }

    #[test]
    fn klines_parse_with_or_without_a_header() {
        let text = "open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore\n\
            1748736000000,104000.0,104100.5,103990.1,104050.2,12.5,1748736059999,1300000.5,300,6.25,650000.1,0\n";
        let bars = parse_klines(text).unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].open_time_ms, 1_748_736_000_000);
        assert_eq!(bars[0].high, dec!(104100.5));
        assert_eq!(bars[0].quote_volume, dec!(1300000.5));
        assert_eq!(bars[0].taker_buy_volume, dec!(6.25));
        let headerless = text.lines().nth(1).unwrap();
        assert_eq!(parse_klines(headerless).unwrap(), bars);
        assert!(parse_klines("1,2,3").is_err());
    }

    #[test]
    fn a_microsecond_open_time_is_read_as_milliseconds() {
        let text = "1748736000000000,1,2,1,2,1,0,1,1,1,1,0\n";
        assert_eq!(
            parse_klines(text).unwrap()[0].open_time_ms,
            1_748_736_000_000
        );
    }

    #[test]
    fn book_depth_groups_rows_into_complete_snapshots() {
        let mut text = String::from("timestamp,percentage,depth,notional\n");
        for (ts, complete) in [
            ("2025-06-19 00:00:07", true),
            ("2025-06-19 00:00:52", false),
        ] {
            for pct in [-5i32, -4, -3, -2, -1, 1, 2, 3, 4, 5] {
                if !complete && pct == 3 {
                    continue;
                }
                text.push_str(&format!("{ts},{pct},1.0,{}\n", pct.abs() * 100));
            }
        }
        let snapshots = parse_book_depth(&text).unwrap();
        assert_eq!(snapshots.len(), 1, "the incomplete snapshot is dropped");
        assert_eq!(snapshots[0].ts_ms, 1_750_291_207_000);
        assert_eq!(snapshots[0].bid[0], dec!(100));
        assert_eq!(snapshots[0].bid[4], dec!(500));
        assert_eq!(snapshots[0].ask[2], dec!(300));
    }

    #[test]
    fn book_depth_accepts_the_decimal_percent_format_of_2026() {
        let mut text = String::from("timestamp,percentage,depth,notional\n");
        for pct in [-5i32, -4, -3, -2, -1, 1, 2, 3, 4, 5] {
            text.push_str(&format!(
                "2026-01-14 00:00:09,{pct}.00,1.0,{}\n",
                pct.abs() * 100
            ));
        }
        let snapshots = parse_book_depth(&text).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].bid[0], dec!(100));
        assert_eq!(snapshots[0].ask[4], dec!(500));
        assert!(parse_book_depth("2026-01-14 00:00:09,abc,1.0,100\n").is_err());
    }

    #[test]
    fn book_depth_ignores_the_fine_bands_added_in_2026() {
        let mut text = String::from("timestamp,percentage,depth,notional\n");
        for pct in [
            "-5.00", "-4.00", "-3.00", "-2.00", "-1.00", "-0.20", "0.20", "1.00", "2.00", "3.00",
            "4.00", "5.00",
        ] {
            text.push_str(&format!("2026-01-15 07:01:04,{pct},1.0,100\n"));
        }
        let snapshots = parse_book_depth(&text).unwrap();
        assert_eq!(snapshots.len(), 1);
    }
}
