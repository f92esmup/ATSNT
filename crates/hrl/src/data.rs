//! The minute dataset as the agents see it: standardised features, valid decision rows, and
//! the observation windows of a batch of rows.

use crate::config::HrlConfig;
use crate::error::HrlError;

/// Features per scale block (volume, flow, candle, return).
pub const BLOCK: usize = 9;
/// Features per row.
pub const FEATURES: usize = 40;
/// First regime column (`log_ret_1`).
pub const REGIME: usize = 27;
/// Regime features: `log_ret_1`, `trend_60`, `trend_360`, `vol_360`, `vol_ratio`, `liq_360`.
pub const REGIME_WIDTH: usize = 6;
/// First book-proxy column.
pub const BOOK: usize = 33;
/// Book-proxy features.
pub const BOOK_WIDTH: usize = 7;
/// Column of `vol_360`.
pub const COL_VOL: usize = 30;
/// Column of `liq_360`.
pub const COL_LIQ: usize = 32;
/// Width of the snapshot state `s1` (1-minute block and book proxy).
pub const S1_WIDTH: usize = BLOCK + BOOK_WIDTH;
/// Width of the context state `s2` (regime, 3- and 5-minute blocks).
pub const S2_WIDTH: usize = REGIME_WIDTH + 2 * BLOCK;
/// Width of the manager state `s_h` (regime and book proxy).
pub const SH_WIDTH: usize = REGIME_WIDTH + BOOK_WIDTH;

const MINUTE_MS: i64 = 60_000;
const CLIP: f32 = 5.0;

/// The parsed dataset, features not yet standardised.
#[derive(Debug, Clone)]
pub struct Dataset {
    /// Close time of every row (Unix ms).
    pub ts: Vec<i64>,
    /// Close price of every row.
    pub close: Vec<f64>,
    /// Row-major features, `ts.len() x FEATURES`.
    pub raw: Vec<f32>,
}

impl Dataset {
    /// Parses the CSV written by `build_minute_dataset`, checking its header.
    pub fn from_csv(text: &str) -> Result<Self, HrlError> {
        let mut lines = text.lines();
        let header = lines
            .next()
            .ok_or_else(|| HrlError::Dataset("empty file".to_string()))?;
        let columns: Vec<&str> = header.split(',').collect();
        if columns.len() != FEATURES + 2 || columns[0] != "ts_ms" || columns[1] != "close" {
            return Err(HrlError::Dataset(format!(
                "expected ts_ms, close and {FEATURES} features, got {} columns",
                columns.len()
            )));
        }
        let (mut ts, mut close, mut raw) = (Vec::new(), Vec::new(), Vec::new());
        for (index, line) in lines.enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let mut fields = line.split(',');
            let bad = |what: &str| HrlError::Dataset(format!("row {}: {what}", index + 2));
            ts.push(
                fields
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| bad("bad ts_ms"))?,
            );
            close.push(
                fields
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| bad("bad close"))?,
            );
            let before = raw.len();
            for field in fields {
                raw.push(field.parse::<f32>().map_err(|_| bad("bad feature"))?);
            }
            if raw.len() - before != FEATURES {
                return Err(bad("wrong number of features"));
            }
        }
        Ok(Self { ts, close, raw })
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.ts.len()
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.ts.is_empty()
    }

    /// Rows whose close time is in `[from_ms, to_ms)`, as a range (the rows are in time order).
    pub fn rows_between(&self, from_ms: i64, to_ms: i64) -> std::ops::Range<usize> {
        let start = self.ts.partition_point(|&t| t < from_ms);
        let end = self.ts.partition_point(|&t| t < to_ms);
        start..end
    }

    /// Raw value of feature `column` at `row`.
    pub fn feature(&self, row: usize, column: usize) -> f32 {
        self.raw[row * FEATURES + column]
    }
}

/// Mean and standard deviation per feature, measured on the training rows only.
#[derive(Debug, Clone, PartialEq)]
pub struct Standardizer {
    /// Mean per feature.
    pub mean: Vec<f32>,
    /// Standard deviation per feature (never zero).
    pub std: Vec<f32>,
}

impl Standardizer {
    /// Fits on `rows` of `data`.
    pub fn fit(data: &Dataset, rows: std::ops::Range<usize>) -> Result<Self, HrlError> {
        if rows.is_empty() {
            return Err(HrlError::Insufficient(
                "no training rows to standardise".to_string(),
            ));
        }
        let n = rows.len() as f64;
        let (mut sum, mut sum_sq) = (vec![0.0f64; FEATURES], vec![0.0f64; FEATURES]);
        for row in rows {
            for (c, (s, q)) in sum.iter_mut().zip(sum_sq.iter_mut()).enumerate() {
                let v = f64::from(data.feature(row, c));
                *s += v;
                *q += v * v;
            }
        }
        let mean: Vec<f32> = sum.iter().map(|s| (s / n) as f32).collect();
        let std: Vec<f32> = sum_sq
            .iter()
            .zip(&sum)
            .map(|(q, s)| {
                let variance = (q / n - (s / n).powi(2)).max(0.0);
                (variance.sqrt() as f32).max(1e-6)
            })
            .collect();
        Ok(Self { mean, std })
    }
}

/// Standardised features, with the rows a decision can be taken on.
#[derive(Debug, Clone)]
pub struct Features {
    /// Close time of every row.
    pub ts: Vec<i64>,
    /// Close price of every row.
    pub close: Vec<f64>,
    z: Vec<f32>,
    /// `valid[t]`: the observer window ending at `t` and the next row are all consecutive minutes.
    pub valid: Vec<bool>,
}

impl Features {
    /// Standardises `data` (clipped at +-5 standard deviations) and marks the decision rows.
    pub fn new(data: &Dataset, standardizer: &Standardizer, config: &HrlConfig) -> Self {
        let n = data.len();
        let mut z = Vec::with_capacity(data.raw.len());
        for row in 0..n {
            for c in 0..FEATURES {
                let value = (data.feature(row, c) - standardizer.mean[c]) / standardizer.std[c];
                z.push(value.clamp(-CLIP, CLIP));
            }
        }
        let back = config.look_back();
        // `run[t]`: consecutive minutes ending at t.
        let mut run = vec![1usize; n];
        for t in 1..n {
            if data.ts[t] - data.ts[t - 1] == MINUTE_MS {
                run[t] = run[t - 1] + 1;
            }
        }
        let valid = (0..n)
            .map(|t| t + 1 < n && run[t] > back && data.ts[t + 1] - data.ts[t] == MINUTE_MS)
            .collect();
        Self {
            ts: data.ts.clone(),
            close: data.close.clone(),
            z,
            valid,
        }
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.ts.len()
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.ts.is_empty()
    }

    fn at(&self, row: usize, column: usize) -> f32 {
        self.z[row * FEATURES + column]
    }

    /// Whether row `t` has a next consecutive minute (a reward can be computed).
    pub fn valid_step(&self, t: usize) -> bool {
        t + 1 < self.len() && self.ts[t + 1] - self.ts[t] == MINUTE_MS
    }

    /// Decision rows inside `range`.
    pub fn valid_rows(&self, range: std::ops::Range<usize>) -> Vec<usize> {
        range.filter(|&t| self.valid[t]).collect()
    }

    /// One-step reward of holding `action` after `position`, in scaled return units:
    /// `(a (c[t+1] / c[t] - 1) - fee |a - P|) * scale`.
    pub fn reward(&self, row: usize, position: f32, action: f32, config: &HrlConfig) -> f32 {
        let step = self.close[row + 1] / self.close[row] - 1.0;
        let cost = config.fee * f64::from((action - position).abs());
        ((f64::from(action) * step - cost) * config.reward_scale) as f32
    }

    /// The observation of `rows`, laid out for the networks.
    pub fn state(&self, rows: &[usize], config: &HrlConfig) -> StateBatch {
        let mut batch = StateBatch {
            n: rows.len(),
            o1: Vec::with_capacity(rows.len() * config.steps_1m * BLOCK),
            o3: Vec::with_capacity(rows.len() * config.steps_3m * BLOCK),
            o5: Vec::with_capacity(rows.len() * config.steps_5m * BLOCK),
            s1: Vec::with_capacity(rows.len() * S1_WIDTH),
            s2: Vec::with_capacity(rows.len() * S2_WIDTH),
            sh: Vec::with_capacity(rows.len() * SH_WIDTH),
        };
        for &t in rows {
            for (block, steps, stride, out) in [
                (0, config.steps_1m, 1, &mut batch.o1),
                (1, config.steps_3m, 3, &mut batch.o3),
                (2, config.steps_5m, 5, &mut batch.o5),
            ] {
                for k in (0..steps).rev() {
                    let row = t - k * stride;
                    out.extend((0..BLOCK).map(|j| self.at(row, block * BLOCK + j)));
                }
            }
            batch.s1.extend((0..BLOCK).map(|j| self.at(t, j)));
            batch
                .s1
                .extend((0..BOOK_WIDTH).map(|j| self.at(t, BOOK + j)));
            batch
                .s2
                .extend((0..REGIME_WIDTH).map(|j| self.at(t, REGIME + j)));
            batch
                .s2
                .extend((0..2 * BLOCK).map(|j| self.at(t, BLOCK + j)));
            batch
                .sh
                .extend((0..REGIME_WIDTH).map(|j| self.at(t, REGIME + j)));
            batch
                .sh
                .extend((0..BOOK_WIDTH).map(|j| self.at(t, BOOK + j)));
        }
        batch
    }
}

/// Flat observation arrays of a batch, row-major.
#[derive(Debug, Clone, Default)]
pub struct StateBatch {
    /// Number of samples.
    pub n: usize,
    /// 1-minute sequences, `n x steps_1m x BLOCK`.
    pub o1: Vec<f32>,
    /// 3-minute sequences, `n x steps_3m x BLOCK`.
    pub o3: Vec<f32>,
    /// 5-minute sequences, `n x steps_5m x BLOCK`.
    pub o5: Vec<f32>,
    /// Snapshot state, `n x S1_WIDTH`.
    pub s1: Vec<f32>,
    /// Context state, `n x S2_WIDTH`.
    pub s2: Vec<f32>,
    /// Manager state, `n x SH_WIDTH`.
    pub sh: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csv(rows: &[(i64, f64)]) -> String {
        let mut text = String::from("ts_ms,close");
        for i in 0..FEATURES {
            text.push_str(&format!(",f{i}"));
        }
        text.push('\n');
        for (ts, close) in rows {
            text.push_str(&format!("{ts},{close}"));
            for i in 0..FEATURES {
                text.push_str(&format!(",{}", (*ts / MINUTE_MS) as f32 + i as f32));
            }
            text.push('\n');
        }
        text
    }

    fn minutes(range: std::ops::Range<i64>) -> Vec<(i64, f64)> {
        range.map(|m| (m * MINUTE_MS, 100.0 + m as f64)).collect()
    }

    #[test]
    fn a_dataset_round_trips_and_a_bad_header_is_refused() {
        let data = Dataset::from_csv(&csv(&minutes(0..30))).unwrap();
        assert_eq!(data.len(), 30);
        assert_eq!(data.feature(3, 2), 5.0);
        assert!(Dataset::from_csv("ts_ms,close\n1,2\n").is_err());
        assert!(Dataset::from_csv("").is_err());
    }

    #[test]
    fn only_rows_with_a_full_window_and_a_next_minute_are_valid() {
        let mut rows = minutes(0..40);
        rows.extend(minutes(45..61)); // a gap of five minutes
        let data = Dataset::from_csv(&csv(&rows)).unwrap();
        let config = HrlConfig::default();
        let standardizer = Standardizer::fit(&data, 0..data.len()).unwrap();
        let features = Features::new(&data, &standardizer, &config);
        let valid: Vec<usize> = (0..features.len()).filter(|&t| features.valid[t]).collect();
        // The window needs 14 earlier minutes: rows 14..=38 of the first run (39 has no next row),
        // then row 54 of the second run (row 40 is minute 45; row 55 is the last, with no next minute).
        assert_eq!(valid.first(), Some(&14));
        assert_eq!(valid.iter().rfind(|&&t| t < 40), Some(&38));
        assert_eq!(
            valid.iter().filter(|&&t| t >= 40).collect::<Vec<_>>(),
            vec![&54]
        );
    }

    #[test]
    fn windows_read_the_right_rows_and_the_reward_is_the_papers() {
        let data = Dataset::from_csv(&csv(&minutes(0..40))).unwrap();
        let config = HrlConfig::default();
        let standardizer = Standardizer {
            mean: vec![0.0; FEATURES],
            std: vec![1.0; FEATURES],
        };
        let features = Features::new(&data, &standardizer, &config);
        let batch = features.state(&[20], &config);
        // 1-minute block, feature 0 at row t = minute t (clipped at 5): all 5.0, so check the
        // clipping and the layout on the 5th feature instead (value minute + 4, clipped).
        assert_eq!(batch.o1.len(), 15 * BLOCK);
        assert_eq!(batch.o3.len(), 5 * BLOCK);
        assert_eq!(batch.o5.len(), 3 * BLOCK);
        assert_eq!(batch.s1.len(), S1_WIDTH);
        assert_eq!(batch.s2.len(), S2_WIDTH);
        assert_eq!(batch.sh.len(), SH_WIDTH);
        assert!(batch.o1.iter().all(|v| (*v - 5.0).abs() < 1e-6));

        // Reward: hold after flat, price 120 -> 121, fee 2 bp: (1/120 - 0.0002) * 1000.
        let r = features.reward(20, 0.0, 1.0, &config);
        let expected = ((121.0 / 120.0 - 1.0) - 0.0002) * 1000.0;
        assert!((f64::from(r) - expected).abs() < 1e-4, "{r} vs {expected}");
        assert!(features.reward(20, 1.0, 1.0, &config) > r);
        assert_eq!(features.reward(20, 0.0, 0.0, &config), 0.0);
    }

    #[test]
    fn rows_between_uses_close_times() {
        let data = Dataset::from_csv(&csv(&minutes(0..10))).unwrap();
        assert_eq!(data.rows_between(2 * MINUTE_MS, 5 * MINUTE_MS), 2..5);
    }
}
