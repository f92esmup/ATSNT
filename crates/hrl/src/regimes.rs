//! The six regime subsets the experts train on, from the MAD decomposition of trend, volatility
//! and liquidity.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::data::{Dataset, COL_LIQ, COL_VOL};
use crate::mad::{decompose, CostKind, Decomposition, MadConfig, PeltConfig};

/// Number of experts, one per regime.
pub const EXPERTS: usize = 6;

/// Expert names, in index order.
pub const EXPERT_NAMES: [&str; EXPERTS] = [
    "bull",
    "bear",
    "high_vol",
    "low_vol",
    "strong_liq",
    "weak_liq",
];

/// Settings of the three decompositions and of the subsampling they run on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RegimeConfig {
    /// MAD runs on every `sample_every`-th row; labels are projected back to every minute.
    pub sample_every: usize,
    /// Butterworth order.
    pub order: usize,
    /// Butterworth cutoff (normalised to the subsampled series' Nyquist).
    pub cutoff: f64,
    /// PELT penalty of the trend decomposition.
    pub trend_penalty: f64,
    /// PELT penalty of the volatility decomposition.
    pub vol_penalty: f64,
    /// PELT penalty of the liquidity decomposition.
    pub liq_penalty: f64,
    /// Shortest segment, in subsampled points.
    pub min_size: usize,
    /// Breakpoint grid step, in subsampled points.
    pub jump: usize,
    /// Merge threshold on the mean, in standard deviations.
    pub theta_avg: f64,
    /// Merge threshold on the slope, in standard deviations per point.
    pub theta_slope: f64,
    /// Bandwidth of the liquidity RBF kernel.
    pub rbf_gamma: f64,
}

impl Default for RegimeConfig {
    fn default() -> Self {
        Self {
            sample_every: 15,
            order: 2,
            cutoff: 0.1,
            trend_penalty: 2.0,
            vol_penalty: 15.0,
            liq_penalty: 5.0,
            min_size: 8,
            jump: 4,
            theta_avg: 0.1,
            theta_slope: 0.0,
            rbf_gamma: 1.0,
        }
    }
}

/// Which regime each training row belongs to: three bits per row.
#[derive(Debug, Clone, PartialEq)]
pub struct Regimes {
    /// First row the labels refer to.
    pub first_row: usize,
    /// Bit 0: bull (else bear). Bit 1: high volatility. Bit 2: strong liquidity.
    pub mask: Vec<u8>,
    /// Segments found for trend, volatility and liquidity.
    pub segments: [usize; 3],
}

impl Regimes {
    /// Whether `row` belongs to the subset of `expert`.
    pub fn contains(&self, expert: usize, row: usize) -> bool {
        let Some(bits) = row
            .checked_sub(self.first_row)
            .and_then(|i| self.mask.get(i))
        else {
            return false;
        };
        let bit = [1u8, 1, 2, 2, 4, 4][expert];
        let wanted = expert % 2 == 0;
        (bits & bit != 0) == wanted
    }

    /// Rows of `rows` in the subset of `expert`.
    pub fn subset(&self, expert: usize, rows: &[usize]) -> Vec<usize> {
        rows.iter()
            .copied()
            .filter(|&r| self.contains(expert, r))
            .collect()
    }
}

/// Median of the segment means, each counted as many times as the segment has points, so the
/// split between the two classes is balanced in time rather than in segments.
fn weighted_median(decomposition: &Decomposition) -> f64 {
    let mut start = 0usize;
    let mut pairs: Vec<(f64, usize)> = Vec::with_capacity(decomposition.ends.len());
    for (&end, &mean) in decomposition.ends.iter().zip(&decomposition.means) {
        pairs.push((mean, end - start));
        start = end;
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let half = start / 2;
    let mut seen = 0usize;
    for (mean, length) in &pairs {
        seen += length;
        if seen > half {
            return *mean;
        }
    }
    0.0
}

fn mad_config(config: &RegimeConfig, cost: CostKind, penalty: f64) -> MadConfig {
    MadConfig {
        order: config.order,
        cutoff: config.cutoff,
        cost,
        pelt: PeltConfig {
            penalty,
            min_size: config.min_size,
            jump: config.jump,
        },
        theta_avg: config.theta_avg,
        theta_slope: config.theta_slope,
    }
}

/// Decomposes trend (log close, L1), volatility (`vol_360`, L1) and liquidity (`liq_360`, RBF) over
/// `rows` of `data`, and labels every row.
pub fn decompose_regimes(
    data: &Dataset,
    rows: Range<usize>,
    config: &RegimeConfig,
    seed: u64,
) -> Regimes {
    let every = config.sample_every.max(1);
    let points: Vec<usize> = rows.clone().step_by(every).collect();
    let series = |f: &dyn Fn(usize) -> f64| -> Vec<f64> { points.iter().map(|&r| f(r)).collect() };
    let trend = series(&|r| data.close[r].ln());
    let vol = series(&|r| f64::from(data.feature(r, COL_VOL)));
    let liq = series(&|r| f64::from(data.feature(r, COL_LIQ)));

    let trend_d = decompose(
        &trend,
        &mad_config(config, CostKind::L1, config.trend_penalty),
        seed,
    );
    let vol_d = decompose(
        &vol,
        &mad_config(config, CostKind::L1, config.vol_penalty),
        seed + 1,
    );
    let liq_d = decompose(
        &liq,
        &mad_config(
            config,
            CostKind::Rbf {
                gamma: config.rbf_gamma,
                features: 64,
            },
            config.liq_penalty,
        ),
        seed + 2,
    );

    let labels =
        |d: &Decomposition, positive: &dyn Fn(&Decomposition, usize) -> bool| -> Vec<bool> {
            let of_point = d.segment_of();
            (0..points.len())
                .map(|j| positive(d, of_point[j]))
                .collect()
        };
    let bull = labels(&trend_d, &|d, s| d.slopes[s] > 0.0);
    let vol_median = weighted_median(&vol_d);
    let high_vol = labels(&vol_d, &|d, s| d.means[s] > vol_median);
    let liq_median = weighted_median(&liq_d);
    let strong = labels(&liq_d, &|d, s| d.means[s] > liq_median);

    let mut mask = Vec::with_capacity(rows.len());
    for (j, &start) in points.iter().enumerate() {
        let end = (start + every).min(rows.end);
        let bits = u8::from(bull[j]) | (u8::from(high_vol[j]) << 1) | (u8::from(strong[j]) << 2);
        mask.resize(mask.len() + (end - start), bits);
    }
    Regimes {
        first_row: rows.start,
        mask,
        segments: [trend_d.segments(), vol_d.segments(), liq_d.segments()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::FEATURES;

    /// A market that rises in calm, liquid weeks and falls in wild, thin ones.
    fn synthetic(rows: usize) -> Dataset {
        let (mut ts, mut close, mut raw) = (Vec::new(), Vec::new(), Vec::new());
        let mut price = 100.0f64;
        let mut state = 17u64;
        for i in 0..rows {
            let phase = (i / 4000) % 2;
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = ((state >> 33) as f64 / (1u64 << 31) as f64) - 0.5;
            let drift = if phase == 0 { 0.002 } else { -0.002 };
            price += drift + noise * if phase == 0 { 0.02 } else { 0.1 };
            ts.push(i as i64 * 60_000);
            close.push(price);
            let mut row = vec![0.0f32; FEATURES];
            row[COL_VOL] = if phase == 0 { 2.0 } else { 9.0 } + noise as f32 * 0.2;
            row[COL_LIQ] = if phase == 0 { 16.5 } else { 15.0 } + noise as f32 * 0.1;
            raw.extend(row);
        }
        Dataset { ts, close, raw }
    }

    #[test]
    fn the_subsets_follow_the_planted_regimes() {
        let data = synthetic(40_000);
        let config = RegimeConfig {
            trend_penalty: 15.0,
            vol_penalty: 15.0,
            liq_penalty: 6.0,
            ..RegimeConfig::default()
        };
        let regimes = decompose_regimes(&data, 0..data.len(), &config, 1);
        assert_eq!(regimes.mask.len(), data.len());
        // Middle of phase 0 (calm, liquid, rising) and of phase 1 (wild, thin, falling).
        assert!(
            regimes.contains(0, 2000) && regimes.contains(3, 2000) && regimes.contains(4, 2000)
        );
        assert!(
            regimes.contains(1, 6000) && regimes.contains(2, 6000) && regimes.contains(5, 6000)
        );
        assert!(!regimes.contains(0, 6000));
        assert_eq!(regimes.subset(2, &[2000, 6000]), vec![6000]);
    }

    #[test]
    fn rows_outside_the_labelled_range_belong_to_no_expert() {
        let regimes = Regimes {
            first_row: 10,
            mask: vec![0b111; 5],
            segments: [1, 1, 1],
        };
        assert!(regimes.contains(0, 12));
        for expert in 0..EXPERTS {
            assert!(!regimes.contains(expert, 3));
            assert!(!regimes.contains(expert, 99));
        }
    }
}
