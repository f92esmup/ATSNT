//! `build_dataset` end to end on a synthetic tape: it writes the CSV and a manifest, the same
//! input gives byte-identical files, and it refuses a tape without the week of warm-up.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use adapters::TapeWriter;
use domain::Trade;

mod support;
use support::reference::reference_trades;

fn write_tape(dir: &Path, trades: &[Trade]) -> PathBuf {
    let path = dir.join("BTCUSDT-aggTrades-test.parquet");
    let mut writer = TapeWriter::new(&path).expect("create parquet fixture");
    for trade in trades {
        writer.write_trade(trade).expect("write trade");
    }
    writer.finish().expect("finish parquet fixture");
    path
}

fn run(data: &Path, output: &Path, from: &str, to: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_build_dataset"))
        .arg("--data")
        .arg(data)
        .args(["--from", from, "--to", to])
        .arg("--output")
        .arg(output)
        .output()
        .expect("run build_dataset")
}

#[test]
fn it_writes_the_rows_and_a_manifest_with_the_hash_of_the_csv() {
    let dir = tempfile::tempdir().unwrap();
    // Forty days from 2026-01-01; one burst every three hours, so a candle every three hours.
    let data = write_tape(dir.path(), &reference_trades(40));
    let first = dir.path().join("first.csv");
    let second = dir.path().join("second.csv");

    let out = run(&data, &first, "2026-01-31", "2026-02-02");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(run(&data, &second, "2026-01-31", "2026-02-02")
        .status
        .success());

    let csv = std::fs::read_to_string(&first).unwrap();
    let mut lines = csv.lines();
    let header = lines.next().unwrap();
    assert!(header.starts_with("decision_ms,preset,stop_atr,tp_atr,horizon_hours,close,atr,ret_1"));
    assert!(header.ends_with("net_return,funding_cost,viable"));
    let rows: Vec<&str> = lines.collect();
    assert!(
        !rows.is_empty() && rows.len() % 3 == 0,
        "{} rows",
        rows.len()
    );
    assert!(rows
        .iter()
        .all(|r| r.split(',').count() == header.split(',').count()));

    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{}.manifest.json", first.display())).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["rows"], rows.len());
    assert_eq!(manifest["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(manifest["presets"].as_array().unwrap().len(), 3);

    // Deterministic: the same input gives the same bytes and the same hash.
    assert_eq!(csv, std::fs::read_to_string(&second).unwrap());
    let manifest_again: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{}.manifest.json", second.display())).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["sha256"], manifest_again["sha256"]);
}

#[test]
fn a_tape_without_a_week_of_history_before_from_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = write_tape(dir.path(), &reference_trades(10));
    let out = run(&data, &dir.path().join("x.csv"), "2026-01-03", "2026-01-05");
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("168 hourly candles"), "{text}");
}
