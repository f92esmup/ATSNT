//! From networks to decisions: batched action-value tables, the sequential position rollout and
//! the paper's close-to-close accounting.

use burn::prelude::*;

use crate::config::HrlConfig;
use crate::data::Features;
use crate::error::HrlError;
use crate::nets::{meta_q, Expert, Inputs, Manager};
use crate::regimes::EXPERTS;

const CHUNK: usize = 1024;

/// Per-row action values, `[position 0 / action 0, p0 a1, p1 a0, p1 a1]`.
pub const Q_PER_ROW: usize = 4;

fn floats(tensor: Tensor<2>) -> Result<Vec<f32>, HrlError> {
    tensor
        .into_data()
        .try_to_vec::<f32>()
        .map_err(|e| HrlError::Model(format!("reading a tensor: {e:?}")))
}

/// Action values of one expert for `rows`, at both positions.
pub fn expert_q(
    expert: &Expert,
    features: &Features,
    rows: &[usize],
    config: &HrlConfig,
    device: &Device,
) -> Result<Vec<f32>, HrlError> {
    // Inference runs on the plain device with a gradient-free copy of the network: an autodiff
    // graph recorded over hundreds of thousands of rows would only hold memory.
    let (expert, device) = (expert.valid(), device.clone().without_autodiff());
    let device = &device;
    let mut out = vec![0.0f32; rows.len() * Q_PER_ROW];
    for (chunk_index, chunk) in rows.chunks(CHUNK).enumerate() {
        let batch = features.state(chunk, config);
        for position in 0..2usize {
            let positions = vec![position as f32; chunk.len()];
            let inputs = Inputs::new(&batch, &positions, config, device);
            let q = floats(expert.forward(&inputs).detach())?;
            for (i, pair) in q.chunks(2).enumerate() {
                let base = (chunk_index * CHUNK + i) * Q_PER_ROW + 2 * position;
                out[base] = pair[0];
                out[base + 1] = pair[1];
            }
        }
    }
    Ok(out)
}

/// Every expert's action values on a set of rows.
#[derive(Debug, Clone)]
pub struct ExpertTable {
    /// Rows the table covers, sorted.
    pub rows: Vec<usize>,
    /// `rows.len() x EXPERTS x Q_PER_ROW` values.
    pub q: Vec<f32>,
}

impl ExpertTable {
    /// Evaluates all experts on `rows` (sorted, no repeats).
    pub fn build(
        experts: &[Expert],
        features: &Features,
        rows: Vec<usize>,
        config: &HrlConfig,
        device: &Device,
    ) -> Result<Self, HrlError> {
        if experts.len() != EXPERTS {
            return Err(HrlError::Config(format!(
                "need {EXPERTS} experts, got {}",
                experts.len()
            )));
        }
        let mut q = vec![0.0f32; rows.len() * EXPERTS * Q_PER_ROW];
        for (e, expert) in experts.iter().enumerate() {
            let values = expert_q(expert, features, &rows, config, device)?;
            for (i, chunk) in values.chunks(Q_PER_ROW).enumerate() {
                let base = (i * EXPERTS + e) * Q_PER_ROW;
                q[base..base + Q_PER_ROW].copy_from_slice(chunk);
            }
        }
        Ok(Self { rows, q })
    }

    /// Position of `row` in the table.
    pub fn index(&self, row: usize) -> Option<usize> {
        self.rows.binary_search(&row).ok()
    }

    /// The experts' values at table index `i` for one position, as `[EXPERTS][2]` flattened.
    pub fn at(&self, i: usize, position: usize) -> [f32; EXPERTS * 2] {
        let mut out = [0.0; EXPERTS * 2];
        for e in 0..EXPERTS {
            let base = (i * EXPERTS + e) * Q_PER_ROW + 2 * position;
            out[2 * e] = self.q[base];
            out[2 * e + 1] = self.q[base + 1];
        }
        out
    }
}

/// Meta action values of the manager over every row of `table`, at both positions.
pub fn manager_q(
    manager: &Manager,
    table: &ExpertTable,
    features: &Features,
    config: &HrlConfig,
    device: &Device,
) -> Result<Vec<f32>, HrlError> {
    let (manager, device) = (manager.valid(), device.clone().without_autodiff());
    let device = &device;
    let mut out = vec![0.0f32; table.rows.len() * Q_PER_ROW];
    for (chunk_index, chunk) in table.rows.chunks(CHUNK).enumerate() {
        let batch = features.state(chunk, config);
        for position in 0..2usize {
            let positions = vec![position as f32; chunk.len()];
            let inputs = Inputs::new(&batch, &positions, config, device);
            let (weights, _) = manager.forward(&inputs);
            let mut stacked = Vec::with_capacity(chunk.len() * EXPERTS * 2);
            for i in 0..chunk.len() {
                stacked.extend_from_slice(&table.at(chunk_index * CHUNK + i, position));
            }
            let expert_values =
                Tensor::<3>::from_data(TensorData::new(stacked, [chunk.len(), EXPERTS, 2]), device);
            let q = floats(meta_q(weights, expert_values).detach())?;
            for (i, pair) in q.chunks(2).enumerate() {
                let base = (chunk_index * CHUNK + i) * Q_PER_ROW + 2 * position;
                out[base] = pair[0];
                out[base + 1] = pair[1];
            }
        }
    }
    Ok(out)
}

/// Runs the greedy policy over `rows`: the position held after each decision. The position starts
/// flat and resets to flat wherever the rows are not consecutive minutes.
pub fn rollout(q: &[f32], rows: &[usize], features: &Features) -> Vec<u8> {
    let mut held = Vec::with_capacity(rows.len());
    let mut position = 0usize;
    let mut previous: Option<usize> = None;
    for (i, &row) in rows.iter().enumerate() {
        if previous.is_some_and(|p| p + 1 != row) {
            position = 0;
        }
        let base = i * Q_PER_ROW + 2 * position;
        // Ties keep the current position: no trade without a reason.
        let action = if q[base + 1] > q[base] {
            1
        } else if q[base + 1] < q[base] {
            0
        } else {
            position
        };
        held.push(action as u8);
        position = action;
        previous = Some(row);
        let _ = features;
    }
    held
}

/// Metrics under the paper's accounting (appendix B.1): decisions fill at the minute's close.
#[derive(Debug, Clone, PartialEq)]
pub struct PaperMetrics {
    /// Total return rate, `V_T / V_0 - 1`.
    pub trr: f64,
    /// Maximum drawdown, positive.
    pub mdd: f64,
    /// Annualised volatility of the per-minute returns.
    pub avol: f64,
    /// Calmar ratio as the paper prints it, `E[r] / |MDD|`.
    pub calmar_paper: f64,
    /// Annualised return over the maximum drawdown.
    pub calmar_annual: f64,
    /// Annualised Sharpe ratio, `N E[r] / AVOL`.
    pub asr: f64,
    /// Number of position changes.
    pub trades: usize,
    /// Fraction of minutes spent long.
    pub exposure: f64,
}

/// Minutes in a year, the annualisation factor of one-minute returns.
pub const MINUTES_PER_YEAR: f64 = 525_600.0;

/// Replays `held` (the position after each row's decision) on the closes with the training fee.
pub fn paper_metrics(features: &Features, rows: &[usize], held: &[u8], fee: f64) -> PaperMetrics {
    let mut equity = 1.0f64;
    let mut peak = 1.0f64;
    let mut mdd = 0.0f64;
    let mut returns: Vec<f64> = Vec::with_capacity(rows.len());
    let (mut position, mut trades, mut long) = (0u8, 0usize, 0usize);
    let mut previous: Option<usize> = None;
    for (&row, &action) in rows.iter().zip(held) {
        if previous.is_some_and(|p| p + 1 != row) {
            position = 0;
        }
        previous = Some(row);
        if !features.valid_step(row) {
            continue;
        }
        let step = features.close[row + 1] / features.close[row] - 1.0;
        let turnover = f64::from(action.abs_diff(position));
        let r = f64::from(action) * step - fee * turnover;
        trades += usize::from(action != position);
        long += usize::from(action == 1);
        equity *= 1.0 + r;
        peak = peak.max(equity);
        mdd = mdd.max(1.0 - equity / peak);
        returns.push(r);
        position = action;
    }
    let n = returns.len().max(1) as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let variance = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / n;
    let avol = MINUTES_PER_YEAR.sqrt() * variance.sqrt();
    PaperMetrics {
        trr: equity - 1.0,
        mdd,
        avol,
        calmar_paper: if mdd > 0.0 { mean / mdd } else { 0.0 },
        calmar_annual: if mdd > 0.0 {
            MINUTES_PER_YEAR * mean / mdd
        } else {
            0.0
        },
        asr: if avol > 0.0 {
            MINUTES_PER_YEAR * mean / avol
        } else {
            0.0
        },
        trades,
        exposure: long as f64 / n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Dataset, Standardizer, FEATURES};

    fn features(prices: &[f64]) -> Features {
        let mut text = String::from("ts_ms,close");
        for i in 0..FEATURES {
            text.push_str(&format!(",f{i}"));
        }
        text.push('\n');
        for (m, p) in prices.iter().enumerate() {
            text.push_str(&format!("{},{p}", m as i64 * 60_000));
            for _ in 0..FEATURES {
                text.push_str(",0");
            }
            text.push('\n');
        }
        let data = Dataset::from_csv(&text).unwrap();
        let standardizer = Standardizer {
            mean: vec![0.0; FEATURES],
            std: vec![1.0; FEATURES],
        };
        Features::new(&data, &standardizer, &HrlConfig::default())
    }

    #[test]
    fn the_rollout_follows_the_greedy_action_and_keeps_ties() {
        let f = features(&[100.0, 101.0, 102.0, 103.0]);
        // Row 0: long wins from flat. Row 1: tie while long -> stay long. Row 2: short wins.
        let q = vec![
            0.0, 1.0, 0.0, 0.0, // row 0, position 0: a1 > a0; position 1 unused
            0.0, 0.0, 0.5, 0.5, // row 1, position 1: tie
            0.0, 0.0, 2.0, 1.0, // row 2, position 1: a0 > a1
        ];
        assert_eq!(rollout(&q, &[0, 1, 2], &f), vec![1, 1, 0]);
    }

    #[test]
    fn the_rollout_goes_flat_after_a_gap() {
        let f = features(&[100.0; 10]);
        let q = vec![0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        // Rows 0 and 5 are not consecutive: at row 5 the position is flat again, a tie keeps flat.
        assert_eq!(rollout(&q, &[0, 5], &f), vec![1, 0]);
    }

    #[test]
    fn the_accounting_charges_fees_on_changes_and_compounds_returns() {
        // Long on rows 0 and 1, flat on row 2.
        let f = features(&[100.0, 110.0, 99.0, 99.0, 99.0]);
        let m = paper_metrics(&f, &[0, 1, 2], &[1, 1, 0], 0.001);
        // Row 0: +10 % less 0.1 % entry; row 1: 99/110 - 1 = -10 %; row 2: flat, exit fee only
        // (no exposure to 99 -> 99), -0.1 %.
        let expected = (1.0 + 0.1 - 0.001) * (1.0 + (99.0 / 110.0 - 1.0)) * (1.0 - 0.001) - 1.0;
        assert!((m.trr - expected).abs() < 1e-12, "{} vs {expected}", m.trr);
        assert_eq!(m.trades, 2);
        assert!(m.mdd > 0.09 && m.mdd < 0.11);
        assert!((m.exposure - 2.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn buy_and_hold_has_one_trade_and_the_price_return() {
        let f = features(&[100.0, 101.0, 103.0, 102.0, 105.0, 106.0]);
        let rows: Vec<usize> = (0..5).collect();
        let m = paper_metrics(&f, &rows, &[1; 5], 0.0);
        assert!((m.trr - 0.06).abs() < 1e-12);
        assert_eq!(m.trades, 1);
    }
}
