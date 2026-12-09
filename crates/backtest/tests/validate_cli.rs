//! `validate` reads the training period only: the held-out month is refused before any row is
//! read, whatever the file is called.

use std::process::Command;

fn refuse(file: &str, from: &str, to: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join(file);
    std::fs::write(&csv, "decision_ms\n").unwrap();
    let manifest = format!("{}.manifest.json", csv.display());
    std::fs::write(
        manifest,
        format!("{{\"from\":\"{from}\",\"to\":\"{to}\",\"sha256\":\"x\"}}"),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_validate"))
        .arg("--dataset")
        .arg(&csv)
        .arg("--output-dir")
        .arg(dir.path().join("out"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn the_validation_month_is_refused_by_name_and_by_period() {
    assert!(refuse("validation_2026-11.csv", "2026-09-01", "2026-10-01").contains("refusing"));
    assert!(refuse("renamed.csv", "2026-11-01", "2026-12-01").contains("refusing"));
    assert!(refuse("straddles.csv", "2026-10-15", "2026-11-15").contains("refusing"));
}

#[test]
fn a_dataset_that_does_not_match_its_manifest_hash_is_refused() {
    let err = refuse("train_2026-09_2026-10.csv", "2026-09-01", "2026-11-01");
    assert!(err.contains("SHA-256"), "{err}");
}
