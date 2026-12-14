//! Market-Adaptive Decomposition (MAD): regime-consistent segments of trend, volatility and
//! liquidity, after Algorithm 1 of the MedalHFT paper.
//!
//! Steps: normalise and smooth with a zero-phase Butterworth low-pass, detect change points with
//! PELT under an L1, L2 or RBF segment cost, then merge adjacent segments that differ little in
//! mean or slope. Everything here looks at the whole series, so it is **non-causal on purpose**:
//! it only labels the training history so each expert learns on a homogeneous subset. Nothing at
//! evaluation time uses it.
//!
//! The RBF cost uses random Fourier features, so a segment costs `O(D)` from prefix sums instead of
//! the `O(n^2)` of the exact kernel; that is what lets PELT run on years of data.

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha12Rng;

/// One second-order section `y = b0 x + b1 x1 + b2 x2 - a1 y1 - a2 y2` (a0 = 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sos {
    b: [f64; 3],
    a: [f64; 2],
}

impl Sos {
    /// Magnitude of the frequency response at normalised frequency `w` (1 = Nyquist).
    pub fn gain(&self, w: f64) -> f64 {
        let omega = std::f64::consts::PI * w;
        let (c1, s1) = (omega.cos(), omega.sin());
        let (c2, s2) = ((2.0 * omega).cos(), (2.0 * omega).sin());
        let num_re = self.b[0] + self.b[1] * c1 + self.b[2] * c2;
        let num_im = -(self.b[1] * s1 + self.b[2] * s2);
        let den_re = 1.0 + self.a[0] * c1 + self.a[1] * c2;
        let den_im = -(self.a[0] * s1 + self.a[1] * s2);
        (num_re.hypot(num_im)) / (den_re.hypot(den_im))
    }

    fn filter(&self, x: &[f64]) -> Vec<f64> {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        x.iter()
            .map(|&xn| {
                let y = self.b[0] * xn + self.b[1] * x1 + self.b[2] * x2
                    - self.a[0] * y1
                    - self.a[1] * y2;
                x2 = x1;
                x1 = xn;
                y2 = y1;
                y1 = y;
                y
            })
            .collect()
    }
}

/// Butterworth low-pass of `order` (1 to 8) with cutoff `wn` (normalised, 0 to 1 = Nyquist), as a
/// cascade of second-order sections designed by the bilinear transform.
pub fn butterworth_lowpass(order: usize, wn: f64) -> Vec<Sos> {
    let omega = (std::f64::consts::PI * wn / 2.0).tan();
    let mut sections = Vec::new();
    for k in 0..order / 2 {
        let zeta = (std::f64::consts::PI * (2 * k + 1) as f64 / (2 * order) as f64).sin();
        let a0 = 1.0 + 2.0 * zeta * omega + omega * omega;
        let g = omega * omega / a0;
        sections.push(Sos {
            b: [g, 2.0 * g, g],
            a: [
                2.0 * (omega * omega - 1.0) / a0,
                (1.0 - 2.0 * zeta * omega + omega * omega) / a0,
            ],
        });
    }
    if order % 2 == 1 {
        let a0 = 1.0 + omega;
        sections.push(Sos {
            b: [omega / a0, omega / a0, 0.0],
            a: [(omega - 1.0) / a0, 0.0],
        });
    }
    sections
}

/// Zero-phase filtering: forward and backward, with the series' ends extended by odd reflection
/// so the start-up transient falls outside the signal.
pub fn filtfilt(x: &[f64], sections: &[Sos], pad: usize) -> Vec<f64> {
    let n = x.len();
    if n < 3 {
        return x.to_vec();
    }
    let pad = pad.min(n - 1);
    let mut ext = Vec::with_capacity(n + 2 * pad);
    for i in (1..=pad).rev() {
        ext.push(2.0 * x[0] - x[i]);
    }
    ext.extend_from_slice(x);
    for i in 1..=pad {
        ext.push(2.0 * x[n - 1] - x[n - 1 - i]);
    }
    let run = |signal: Vec<f64>| -> Vec<f64> {
        let first = signal.first().copied().unwrap_or(0.0);
        let centred: Vec<f64> = signal.iter().map(|v| v - first).collect();
        let out = sections.iter().fold(centred, |s, sos| sos.filter(&s));
        out.into_iter().map(|v| v + first).collect()
    };
    let forward = run(ext);
    let mut backward = run(forward.into_iter().rev().collect());
    backward.reverse();
    backward[pad..pad + n].to_vec()
}

/// The discrepancy measure of a segment (the kernel `K` of the paper).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CostKind {
    /// Sum of absolute deviations from the median.
    L1,
    /// Sum of squared deviations from the mean.
    L2,
    /// Gaussian-kernel cost, `exp(-gamma (x - y)^2)`, through `features` random Fourier features.
    Rbf { gamma: f64, features: usize },
}

/// Cost of a segment `[a, b)` of the series it was built for.
pub struct SegmentCost {
    kind: CostKind,
    values: Vec<f64>,
    prefix: Vec<f64>,
    prefix_sq: Vec<f64>,
    /// Random Fourier feature prefix sums, `(n + 1) x features`, row-major.
    fourier: Vec<f64>,
    features: usize,
    scratch: Vec<f64>,
}

impl SegmentCost {
    /// Prepares the cost of `series`. `seed` fixes the random features of the RBF cost.
    pub fn new(series: &[f64], kind: CostKind, seed: u64) -> Self {
        let n = series.len();
        let mut prefix = vec![0.0; n + 1];
        let mut prefix_sq = vec![0.0; n + 1];
        for (i, v) in series.iter().enumerate() {
            prefix[i + 1] = prefix[i] + v;
            prefix_sq[i + 1] = prefix_sq[i] + v * v;
        }
        let mut fourier = Vec::new();
        let mut features = 0;
        if let CostKind::Rbf { gamma, features: d } = kind {
            features = d.max(1);
            let mut rng = ChaCha12Rng::seed_from_u64(seed);
            let scale = (2.0 * gamma).sqrt();
            let frequencies: Vec<(f64, f64)> = (0..features)
                .map(|_| {
                    let (u1, u2): (f64, f64) = (rng.gen_range(1e-12..1.0), rng.gen_range(0.0..1.0));
                    let normal = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
                    (
                        normal * scale,
                        rng.gen_range(0.0..2.0 * std::f64::consts::PI),
                    )
                })
                .collect();
            let norm = (2.0 / features as f64).sqrt();
            fourier = vec![0.0; (n + 1) * features];
            for i in 0..n {
                for (j, (w, b)) in frequencies.iter().enumerate() {
                    fourier[(i + 1) * features + j] =
                        fourier[i * features + j] + norm * (w * series[i] + b).cos();
                }
            }
        }
        Self {
            kind,
            values: series.to_vec(),
            prefix,
            prefix_sq,
            fourier,
            features,
            scratch: Vec::new(),
        }
    }

    /// Number of points.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the series is empty.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Cost of the segment `[a, b)`, `a < b`.
    pub fn cost(&mut self, a: usize, b: usize) -> f64 {
        let n = (b - a) as f64;
        match self.kind {
            CostKind::L2 => {
                let s = self.prefix[b] - self.prefix[a];
                let sq = self.prefix_sq[b] - self.prefix_sq[a];
                (sq - s * s / n).max(0.0)
            }
            CostKind::L1 => {
                self.scratch.clear();
                self.scratch.extend_from_slice(&self.values[a..b]);
                let mid = self.scratch.len() / 2;
                let (_, median, _) = self.scratch.select_nth_unstable_by(mid, f64::total_cmp);
                let median = *median;
                self.values[a..b].iter().map(|v| (v - median).abs()).sum()
            }
            CostKind::Rbf { .. } => {
                let d = self.features;
                let norm_sq: f64 = (0..d)
                    .map(|j| {
                        let s = self.fourier[b * d + j] - self.fourier[a * d + j];
                        s * s
                    })
                    .sum();
                (n - norm_sq / n).max(0.0)
            }
        }
    }
}

/// Settings of the change-point search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PeltConfig {
    /// Penalty added per segment (the paper's `lambda`).
    pub penalty: f64,
    /// Shortest segment, in points.
    pub min_size: usize,
    /// Candidate breakpoints are multiples of `jump`.
    pub jump: usize,
}

/// PELT change-point detection. Returns the segment ends (exclusive), the last one being `n`.
pub fn pelt(cost: &mut SegmentCost, config: PeltConfig) -> Vec<usize> {
    let n = cost.len();
    let jump = config.jump.max(1);
    let min_size = config.min_size.max(1);
    if n < 2 * min_size {
        return vec![n];
    }
    let mut grid: Vec<usize> = (1..=n / jump)
        .map(|i| i * jump)
        .filter(|&t| t >= min_size)
        .collect();
    if grid.last() != Some(&n) {
        grid.push(n);
    }
    let mut best = vec![f64::INFINITY; n + 1];
    let mut last = vec![0usize; n + 1];
    best[0] = -config.penalty;
    let mut candidates = vec![0usize];
    for &t in &grid {
        let mut chosen = (f64::INFINITY, 0usize);
        let mut costs = Vec::with_capacity(candidates.len());
        for &tau in &candidates {
            if t - tau < min_size {
                costs.push(f64::INFINITY);
                continue;
            }
            let c = cost.cost(tau, t);
            costs.push(c);
            let value = best[tau] + c + config.penalty;
            if value < chosen.0 {
                chosen = (value, tau);
            }
        }
        if !chosen.0.is_finite() {
            continue;
        }
        best[t] = chosen.0;
        last[t] = chosen.1;
        let mut kept = Vec::with_capacity(candidates.len() + 1);
        for (&tau, &c) in candidates.iter().zip(&costs) {
            // Too-short candidates stay: their cost is undefined, not large.
            if !c.is_finite() || best[tau] + c <= best[t] {
                kept.push(tau);
            }
        }
        kept.push(t);
        candidates = kept;
    }
    let mut ends = Vec::new();
    let mut t = n;
    while t > 0 {
        ends.push(t);
        t = last[t];
    }
    ends.reverse();
    ends
}

fn mean_and_slope(series: &[f64]) -> (f64, f64) {
    let n = series.len() as f64;
    let mean = series.iter().sum::<f64>() / n.max(1.0);
    if series.len() < 2 {
        return (mean, 0.0);
    }
    let x_mean = (n - 1.0) / 2.0;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (i, y) in series.iter().enumerate() {
        let dx = i as f64 - x_mean;
        sxy += dx * (y - mean);
        sxx += dx * dx;
    }
    (mean, sxy / sxx)
}

/// Greedy refinement: walking left to right, the running segment absorbs the next one when their
/// means differ by less than `theta_avg` **or** their slopes by less than `theta_slope` (the
/// wording of the paper's text; its pseudo-code states the test the other way round).
pub fn refine(series: &[f64], ends: &[usize], theta_avg: f64, theta_slope: f64) -> Vec<usize> {
    let mut merged: Vec<usize> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < ends.len() {
        let mut end = ends[i];
        while i + 1 < ends.len() {
            let (m_run, g_run) = mean_and_slope(&series[start..end]);
            let (m_next, g_next) = mean_and_slope(&series[end..ends[i + 1]]);
            if (m_next - m_run).abs() < theta_avg || (g_next - g_run).abs() < theta_slope {
                i += 1;
                end = ends[i];
            } else {
                break;
            }
        }
        merged.push(end);
        start = end;
        i += 1;
    }
    merged
}

/// Settings of one decomposition (trend, volatility or liquidity).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MadConfig {
    /// Butterworth order.
    pub order: usize,
    /// Butterworth cutoff, normalised to Nyquist.
    pub cutoff: f64,
    /// Segment cost.
    pub cost: CostKind,
    /// PELT settings.
    pub pelt: PeltConfig,
    /// Merge threshold on the mean (in standard deviations of the series).
    pub theta_avg: f64,
    /// Merge threshold on the slope (standard deviations per point).
    pub theta_slope: f64,
}

/// A decomposed series: smoothed values, segment ends and one mean and slope per segment.
#[derive(Debug, Clone, PartialEq)]
pub struct Decomposition {
    /// Segment ends (exclusive); the last is the series length.
    pub ends: Vec<usize>,
    /// Mean of the smoothed, normalised series in each segment.
    pub means: Vec<f64>,
    /// Least-squares slope of the smoothed, normalised series in each segment (per point).
    pub slopes: Vec<f64>,
}

/// Runs Algorithm 1 on `series`: normalise, smooth, PELT, refine.
pub fn decompose(series: &[f64], config: &MadConfig, seed: u64) -> Decomposition {
    let n = series.len().max(1) as f64;
    let mean = series.iter().sum::<f64>() / n;
    let std = (series.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n)
        .sqrt()
        .max(1e-12);
    let normalised: Vec<f64> = series.iter().map(|v| (v - mean) / std).collect();
    let sections = butterworth_lowpass(config.order, config.cutoff);
    let pad = (3.0 / config.cutoff).ceil() as usize;
    let smooth = filtfilt(&normalised, &sections, pad);
    let mut cost = SegmentCost::new(&smooth, config.cost, seed);
    let raw = pelt(&mut cost, config.pelt);
    let ends = refine(&smooth, &raw, config.theta_avg, config.theta_slope);
    let (mut means, mut slopes, mut start) = (Vec::new(), Vec::new(), 0usize);
    for &end in &ends {
        let (m, g) = mean_and_slope(&smooth[start..end]);
        means.push(m);
        slopes.push(g);
        start = end;
    }
    Decomposition {
        ends,
        means,
        slopes,
    }
}

impl Decomposition {
    /// Segment index of every point.
    pub fn segment_of(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for (index, &end) in self.ends.iter().enumerate() {
            out.resize(end, index);
        }
        out
    }

    /// Number of segments.
    pub fn segments(&self) -> usize {
        self.ends.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: u64) -> impl FnMut() -> f64 {
        let mut state = seed;
        move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 11) as f64) / ((1u64 << 53) as f64)
        }
    }

    /// Optimal partitioning by dynamic programming, with no pruning.
    fn brute_force(cost: &mut SegmentCost, penalty: f64, min_size: usize) -> f64 {
        let n = cost.len();
        let mut best = vec![f64::INFINITY; n + 1];
        best[0] = -penalty;
        for t in 1..=n {
            for tau in 0..t {
                if t - tau >= min_size && best[tau].is_finite() {
                    best[t] = best[t].min(best[tau] + cost.cost(tau, t) + penalty);
                }
            }
        }
        best[n]
    }

    fn total_cost(cost: &mut SegmentCost, ends: &[usize], penalty: f64) -> f64 {
        let mut start = 0;
        let mut total = -penalty;
        for &end in ends {
            total += cost.cost(start, end) + penalty;
            start = end;
        }
        total
    }

    #[test]
    fn pelt_matches_exhaustive_optimal_partitioning_for_every_cost() {
        let mut rand = lcg(7);
        let series: Vec<f64> = (0..60)
            .map(|i| if (i / 15) % 2 == 0 { 0.0 } else { 3.0 } + rand())
            .collect();
        for kind in [
            CostKind::L1,
            CostKind::L2,
            CostKind::Rbf {
                gamma: 0.5,
                features: 48,
            },
        ] {
            for penalty in [0.5, 4.0, 20.0] {
                let mut cost = SegmentCost::new(&series, kind, 3);
                let config = PeltConfig {
                    penalty,
                    min_size: 2,
                    jump: 1,
                };
                let ends = pelt(&mut cost, config);
                let found = total_cost(&mut cost, &ends, penalty);
                let optimum = brute_force(&mut cost, penalty, 2);
                assert!(
                    (found - optimum).abs() < 1e-9,
                    "{kind:?} {penalty}: {found} vs {optimum}"
                );
            }
        }
    }

    #[test]
    fn pelt_finds_the_planted_changes() {
        let mut rand = lcg(11);
        let series: Vec<f64> = (0..300)
            .map(|i| [0.0, 5.0, -3.0][i / 100] + 0.3 * rand())
            .collect();
        let mut cost = SegmentCost::new(&series, CostKind::L2, 0);
        let ends = pelt(
            &mut cost,
            PeltConfig {
                penalty: 10.0,
                min_size: 5,
                jump: 1,
            },
        );
        assert_eq!(ends, vec![100, 200, 300]);
    }

    #[test]
    fn the_rbf_cost_approximates_the_exact_kernel_cost() {
        let mut rand = lcg(5);
        let series: Vec<f64> = (0..40).map(|_| 2.0 * rand()).collect();
        let gamma = 0.8;
        let mut cost = SegmentCost::new(
            &series,
            CostKind::Rbf {
                gamma,
                features: 4000,
            },
            9,
        );
        let exact = |a: usize, b: usize| {
            let n = (b - a) as f64;
            let mut sum = 0.0;
            for i in a..b {
                for j in a..b {
                    sum += (-gamma * (series[i] - series[j]).powi(2)).exp();
                }
            }
            n - sum / n
        };
        for (a, b) in [(0, 20), (10, 40), (5, 12)] {
            assert!((cost.cost(a, b) - exact(a, b)).abs() < 0.35, "{a}..{b}");
        }
    }

    #[test]
    fn the_butterworth_has_unit_dc_gain_and_half_power_at_the_cutoff() {
        for order in 1..=4 {
            let sections = butterworth_lowpass(order, 0.2);
            let dc: f64 = sections.iter().map(|s| s.gain(1e-9)).product();
            let at_cutoff: f64 = sections.iter().map(|s| s.gain(0.2)).product();
            let far: f64 = sections.iter().map(|s| s.gain(0.9)).product();
            assert!((dc - 1.0).abs() < 1e-6, "order {order}: {dc}");
            assert!(
                (at_cutoff - 0.5_f64.sqrt()).abs() < 1e-6,
                "order {order}: {at_cutoff}"
            );
            assert!(far < 0.06 / (order * order) as f64, "order {order}: {far}");
        }
    }

    #[test]
    fn filtfilt_keeps_a_ramp_and_removes_fast_noise_without_delay() {
        let n = 400;
        let signal: Vec<f64> = (0..n)
            .map(|i| 0.01 * i as f64 + if i % 2 == 0 { 0.5 } else { -0.5 })
            .collect();
        let smooth = filtfilt(&signal, &butterworth_lowpass(2, 0.1), 40);
        for (i, value) in smooth.iter().enumerate().take(n - 50).skip(50) {
            assert!((value - 0.01 * i as f64).abs() < 0.02, "{i}: {value}");
        }
    }

    #[test]
    fn refine_merges_close_segments_and_keeps_distinct_ones() {
        let series: Vec<f64> = (0..90)
            .map(|i| {
                if i < 30 {
                    0.0
                } else if i < 60 {
                    0.05
                } else {
                    5.0
                }
            })
            .collect();
        let merged = refine(&series, &[30, 60, 90], 0.5, 0.0);
        assert_eq!(merged, vec![60, 90]);
    }

    #[test]
    fn decompose_labels_a_bull_then_bear_series() {
        let mut rand = lcg(2);
        let series: Vec<f64> = (0..600)
            .map(|i| {
                let trend = if i < 300 {
                    i as f64 * 0.02
                } else {
                    6.0 - (i - 300) as f64 * 0.02
                };
                trend + 0.3 * rand()
            })
            .collect();
        let config = MadConfig {
            order: 2,
            cutoff: 0.1,
            cost: CostKind::L1,
            pelt: PeltConfig {
                penalty: 30.0,
                min_size: 10,
                jump: 2,
            },
            theta_avg: 0.0,
            theta_slope: 0.0,
        };
        let decomposition = decompose(&series, &config, 1);
        let by_point = decomposition.segment_of();
        assert_eq!(by_point.len(), series.len());
        assert!(decomposition.slopes[by_point[100]] > 0.0);
        assert!(decomposition.slopes[by_point[500]] < 0.0);
    }
}
