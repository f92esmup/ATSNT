//! The networks: the frequency-domain market observer, the dueling double-DQN expert with
//! adaptive layer normalisation, and the manager that weights the experts.

use burn::nn::{LayerNorm, LayerNormConfig, Linear, LinearConfig};
use burn::prelude::*;
use burn::tensor::activation::{gelu, sigmoid, softmax};

use crate::config::HrlConfig;
use crate::data::{StateBatch, BLOCK, S1_WIDTH, S2_WIDTH, SH_WIDTH};
use crate::regimes::EXPERTS;

/// Frequency bands per scale: low, mid and high.
pub const BANDS: usize = 3;

/// Tensors of one batch, ready for the networks.
#[derive(Clone)]
pub struct Inputs {
    /// 1-minute sequences `[B, T1, BLOCK]`.
    pub o1: Tensor<3>,
    /// 3-minute sequences `[B, T3, BLOCK]`.
    pub o3: Tensor<3>,
    /// 5-minute sequences `[B, T5, BLOCK]`.
    pub o5: Tensor<3>,
    /// Snapshot state `[B, S1]`.
    pub s1: Tensor<2>,
    /// Context state `[B, S2]`.
    pub s2: Tensor<2>,
    /// Manager state `[B, SH]`.
    pub sh: Tensor<2>,
    /// One-hot position `[B, 2]`.
    pub position: Tensor<2>,
}

impl Inputs {
    /// Builds the tensors of `batch` for the given positions (0 or 1 per sample).
    pub fn new(batch: &StateBatch, positions: &[f32], config: &HrlConfig, device: &Device) -> Self {
        let n = batch.n;
        let one_hot: Vec<f32> = positions
            .iter()
            .flat_map(|&p| if p >= 0.5 { [0.0, 1.0] } else { [1.0, 0.0] })
            .collect();
        let t3 = |v: &Vec<f32>, steps: usize| {
            Tensor::<3>::from_data(TensorData::new(v.clone(), [n, steps, BLOCK]), device)
        };
        let t2 = |v: &Vec<f32>, width: usize| {
            Tensor::<2>::from_data(TensorData::new(v.clone(), [n, width]), device)
        };
        Self {
            o1: t3(&batch.o1, config.steps_1m),
            o3: t3(&batch.o3, config.steps_3m),
            o5: t3(&batch.o5, config.steps_5m),
            s1: t2(&batch.s1, S1_WIDTH),
            s2: t2(&batch.s2, S2_WIDTH),
            sh: t2(&batch.sh, SH_WIDTH),
            position: Tensor::<2>::from_data(TensorData::new(one_hot, [n, 2]), device),
        }
    }
}

#[derive(Debug, Clone)]
struct Shape {
    steps: usize,
    hidden: usize,
}

/// Bottleneck width of each band (Eq. 5): wide for the low band, narrow for the high one.
pub fn band_widths(bins: usize, config: &HrlConfig) -> [usize; BANDS] {
    let mut widths = [config.r_min; BANDS];
    for (k, width) in widths.iter_mut().enumerate() {
        let (lo, hi) = (k * bins / BANDS, (k + 1) * bins / BANDS);
        let centre = (lo + hi) as f64 / 2.0;
        let shrink = (1.0 - centre / bins as f64).max(0.0).powf(config.r_power);
        let r = config.r_min as f64 + (config.r_max - config.r_min) as f64 * shrink;
        *width = (r.floor() as usize).clamp(config.r_min, config.r_max);
    }
    widths
}

/// Contiguous band boundaries `b_k = floor(k F / 3)`.
pub fn band_bounds(bins: usize) -> [(usize, usize); BANDS] {
    [0, 1, 2].map(|k| (k * bins / BANDS, (k + 1) * bins / BANDS))
}

/// Spectrum of one time scale: DFT, band split, per-band bottleneck and normalisation.
#[derive(Module, Debug)]
pub struct ScaleEncoder {
    spectral: Linear,
    down: Vec<Linear>,
    up: Vec<Linear>,
    norm: Vec<LayerNorm>,
    #[module(skip)]
    shape: Shape,
}

impl ScaleEncoder {
    fn new(steps: usize, config: &HrlConfig, device: &Device) -> Self {
        let h = config.hidden;
        let widths = band_widths(steps, config);
        Self {
            spectral: LinearConfig::new(2 * BLOCK, h).init(device),
            down: widths
                .iter()
                .map(|&r| LinearConfig::new(h, r).init(device))
                .collect(),
            up: widths
                .iter()
                .map(|&r| LinearConfig::new(r, h).init(device))
                .collect(),
            norm: (0..BANDS)
                .map(|_| LayerNormConfig::new(h).init(device))
                .collect(),
            shape: Shape { steps, hidden: h },
        }
    }

    /// `[B, T, BLOCK]` to one `[B, H]` embedding per band.
    fn forward(&self, x: Tensor<3>) -> Vec<Tensor<2>> {
        let [b, t, d] = x.dims();
        let device = x.device();
        let (mut cos, mut sin) = (Vec::with_capacity(t * t), Vec::with_capacity(t * t));
        for k in 0..t {
            for j in 0..t {
                let angle = 2.0 * std::f64::consts::PI * ((k * j) % t) as f64 / t as f64;
                cos.push(angle.cos() as f32);
                sin.push(-angle.sin() as f32);
            }
        }
        let cos = Tensor::<2>::from_data(TensorData::new(cos, [t, t]), &device);
        let sin = Tensor::<2>::from_data(TensorData::new(sin, [t, t]), &device);
        // X[k] = sum_t x[t] e^{-j 2 pi k t / T}, as two matrix products over the time axis.
        let flat = x.swap_dims(0, 1).reshape([t, b * d]);
        let real = cos.matmul(flat.clone()).reshape([t, b, d]).swap_dims(0, 1);
        let imag = sin.matmul(flat).reshape([t, b, d]).swap_dims(0, 1);
        let spectrum = gelu(self.spectral.forward(Tensor::cat(vec![real, imag], 2)));
        band_bounds(self.shape.steps)
            .iter()
            .enumerate()
            .map(|(j, &(lo, hi))| {
                let pooled = spectrum
                    .clone()
                    .narrow(1, lo, hi - lo)
                    .mean_dim(1)
                    .reshape([b, self.shape.hidden]);
                let squeezed = self.up[j].forward(gelu(self.down[j].forward(pooled)));
                self.norm[j].forward(squeezed)
            })
            .collect()
    }
}

/// Market observer: three scales, three frequency bands, a softmax gate over the bands.
#[derive(Module, Debug)]
pub struct Observer {
    scale_1: ScaleEncoder,
    scale_3: ScaleEncoder,
    scale_5: ScaleEncoder,
    fuse: Vec<Linear>,
    gate_hidden: Linear,
    gate_out: Linear,
}

impl Observer {
    /// A freshly initialised observer.
    pub fn new(config: &HrlConfig, device: &Device) -> Self {
        let h = config.hidden;
        Self {
            scale_1: ScaleEncoder::new(config.steps_1m, config, device),
            scale_3: ScaleEncoder::new(config.steps_3m, config, device),
            scale_5: ScaleEncoder::new(config.steps_5m, config, device),
            fuse: (0..BANDS)
                .map(|_| LinearConfig::new(3 * h, h).init(device))
                .collect(),
            gate_hidden: LinearConfig::new(BANDS * h, h).init(device),
            gate_out: LinearConfig::new(h, BANDS).init(device),
        }
    }

    /// `h_market` of Eq. 8, `[B, H]`.
    pub fn forward(&self, inputs: &Inputs) -> Tensor<2> {
        let z1 = self.scale_1.forward(inputs.o1.clone());
        let z3 = self.scale_3.forward(inputs.o3.clone());
        let z5 = self.scale_5.forward(inputs.o5.clone());
        let bands: Vec<Tensor<2>> = (0..BANDS)
            .map(|j| {
                let joined = Tensor::cat(vec![z1[j].clone(), z3[j].clone(), z5[j].clone()], 1);
                gelu(self.fuse[j].forward(joined))
            })
            .collect();
        let stacked = Tensor::cat(bands.clone(), 1);
        let alpha = softmax(
            self.gate_out
                .forward(gelu(self.gate_hidden.forward(stacked))),
            1,
        );
        let mut out = bands[0].clone() * alpha.clone().narrow(1, 0, 1);
        for (j, band) in bands.iter().enumerate().skip(1) {
            out = out + band.clone() * alpha.clone().narrow(1, j, 1);
        }
        out
    }
}

/// Dueling double-DQN expert with adaptive layer normalisation and observer fusion.
#[derive(Module, Debug)]
pub struct Expert {
    observer: Observer,
    psi1: Linear,
    psi2: Linear,
    psi3: Linear,
    psi_c: Linear,
    norm: LayerNorm,
    gate: Linear,
    value_hidden: Linear,
    value_out: Linear,
    advantage_hidden: Linear,
    advantage_out: Linear,
    #[module(skip)]
    use_observer: bool,
    #[module(skip)]
    hidden: usize,
}

impl Expert {
    /// A freshly initialised expert.
    pub fn new(config: &HrlConfig, device: &Device) -> Self {
        let h = config.hidden;
        Self {
            observer: Observer::new(config, device),
            psi1: LinearConfig::new(S1_WIDTH, h).init(device),
            psi2: LinearConfig::new(S2_WIDTH, h).init(device),
            psi3: LinearConfig::new(2, h).init(device),
            psi_c: LinearConfig::new(h, 2 * h).init(device),
            norm: LayerNormConfig::new(h).init(device),
            gate: LinearConfig::new(2 * h, h).init(device),
            value_hidden: LinearConfig::new(h, h).init(device),
            value_out: LinearConfig::new(h, 1).init(device),
            advantage_hidden: LinearConfig::new(h, h).init(device),
            advantage_out: LinearConfig::new(h, 2).init(device),
            use_observer: config.use_observer,
            hidden: h,
        }
    }

    /// Action values `[B, 2]` (Eq. 12).
    pub fn forward(&self, inputs: &Inputs) -> Tensor<2> {
        let h = self.hidden;
        let market = if self.use_observer {
            self.observer.forward(inputs)
        } else {
            Tensor::<2>::zeros([inputs.s1.dims()[0], h], &inputs.s1.device())
        };
        let state = gelu(self.psi1.forward(inputs.s1.clone()));
        let context =
            gelu(self.psi2.forward(inputs.s2.clone())) + self.psi3.forward(inputs.position.clone());
        let modulation = self.psi_c.forward(context);
        let scale = modulation.clone().narrow(1, 0, h).add_scalar(1.0);
        let shift = modulation.narrow(1, h, h);
        let expert = scale * self.norm.forward(state) + shift;
        let lambda = sigmoid(
            self.gate
                .forward(Tensor::cat(vec![expert.clone(), market.clone()], 1)),
        );
        let fused = lambda.clone() * expert + (lambda.neg().add_scalar(1.0)) * market;
        let value = self
            .value_out
            .forward(gelu(self.value_hidden.forward(fused.clone())));
        let advantage = self
            .advantage_out
            .forward(gelu(self.advantage_hidden.forward(fused)));
        let mean_advantage = advantage.clone().mean_dim(1);
        value + advantage - mean_advantage
    }
}

/// The manager: weights over the experts from the macro state, the position and the observer.
#[derive(Module, Debug)]
pub struct Manager {
    observer: Observer,
    psi_h: Linear,
    psi_p: Linear,
    gate: Linear,
    head: Linear,
    out: Linear,
    #[module(skip)]
    use_observer: bool,
    #[module(skip)]
    hidden: usize,
}

impl Manager {
    /// A freshly initialised manager.
    pub fn new(config: &HrlConfig, device: &Device) -> Self {
        let h = config.hidden;
        Self {
            observer: Observer::new(config, device),
            psi_h: LinearConfig::new(SH_WIDTH, h).init(device),
            psi_p: LinearConfig::new(2, h).init(device),
            gate: LinearConfig::new(2 * h, h).init(device),
            head: LinearConfig::new(h, h).init(device),
            out: LinearConfig::new(h, EXPERTS).init(device),
            use_observer: config.use_observer,
            hidden: h,
        }
    }

    /// Expert weights `[B, 6]` (softmax) and the latent state `[B, H]` used for memory retrieval.
    pub fn forward(&self, inputs: &Inputs) -> (Tensor<2>, Tensor<2>) {
        let h = self.hidden;
        let market = if self.use_observer {
            self.observer.forward(inputs)
        } else {
            Tensor::<2>::zeros([inputs.sh.dims()[0], h], &inputs.sh.device())
        };
        let state = gelu(self.psi_h.forward(inputs.sh.clone()))
            + self.psi_p.forward(inputs.position.clone());
        let lambda = sigmoid(
            self.gate
                .forward(Tensor::cat(vec![state.clone(), market.clone()], 1)),
        );
        let latent = lambda.clone() * state + (lambda.neg().add_scalar(1.0)) * market;
        let weights = softmax(self.out.forward(gelu(self.head.forward(latent.clone()))), 1);
        (weights, latent)
    }
}

/// `Q_meta = sum_i w_i Q_i`, from the weights `[B, 6]` and the stacked expert values `[B, 6, 2]`.
pub fn meta_q(weights: Tensor<2>, expert_q: Tensor<3>) -> Tensor<2> {
    let [b, _] = weights.dims();
    (weights.unsqueeze_dim::<3>(2) * expert_q)
        .sum_dim(1)
        .reshape([b, 2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Dataset, Features, Standardizer, FEATURES};

    fn config() -> HrlConfig {
        HrlConfig::default()
    }

    fn inputs(n: usize, positions: &[f32], config: &HrlConfig, device: &Device) -> Inputs {
        let rows = 40;
        let mut text = String::from("ts_ms,close");
        for i in 0..FEATURES {
            text.push_str(&format!(",f{i}"));
        }
        text.push('\n');
        for m in 0..rows {
            text.push_str(&format!("{},{}", m as i64 * 60_000, 100.0 + m as f64));
            for i in 0..FEATURES {
                text.push_str(&format!(",{}", ((m * 7 + i * 3) % 11) as f32 / 5.0 - 1.0));
            }
            text.push('\n');
        }
        let data = Dataset::from_csv(&text).unwrap();
        let standardizer = Standardizer::fit(&data, 0..rows).unwrap();
        let features = Features::new(&data, &standardizer, config);
        let picks: Vec<usize> = (0..n).map(|i| 20 + i).collect();
        Inputs::new(&features.state(&picks, config), positions, config, device)
    }

    #[test]
    fn band_widths_shrink_with_frequency_and_stay_in_range() {
        let config = config();
        for bins in [3, 5, 15] {
            let widths = band_widths(bins, &config);
            assert!(
                widths[0] >= widths[1] && widths[1] >= widths[2],
                "{widths:?}"
            );
            assert!(widths
                .iter()
                .all(|&w| (config.r_min..=config.r_max).contains(&w)));
        }
        // 15 bins: bands [0,5), [5,10), [10,15), centres 2.5, 7.5, 12.5 -> 32 * (1 - c/15) + 8.
        assert_eq!(band_widths(15, &config), [28, 20, 12]);
        assert_eq!(band_bounds(5), [(0, 1), (1, 3), (3, 5)]);
    }

    #[test]
    fn the_dft_matrices_match_a_naive_transform() {
        // A pure cosine of frequency 1 over T = 5 steps puts its energy in bins 1 and 4.
        let device = Device::flex();
        let t = 5usize;
        let x: Vec<f32> = (0..t)
            .map(|j| (2.0 * std::f64::consts::PI * j as f64 / t as f64).cos() as f32)
            .collect();
        let mut data = vec![0.0f32; t * BLOCK];
        for j in 0..t {
            data[j * BLOCK] = x[j];
        }
        let x = Tensor::<3>::from_data(TensorData::new(data, [1, t, BLOCK]), &device);
        // Run the same two products the encoder does.
        let (mut cos, mut sin) = (Vec::new(), Vec::new());
        for k in 0..t {
            for j in 0..t {
                let angle = 2.0 * std::f64::consts::PI * ((k * j) % t) as f64 / t as f64;
                cos.push(angle.cos() as f32);
                sin.push(-angle.sin() as f32);
            }
        }
        let cos = Tensor::<2>::from_data(TensorData::new(cos, [t, t]), &device);
        let flat = x.swap_dims(0, 1).reshape([t, BLOCK]);
        let real: Vec<f32> = cos.matmul(flat).into_data().try_to_vec::<f32>().unwrap();
        let column: Vec<f32> = (0..t).map(|k| real[k * BLOCK]).collect();
        assert!((column[0]).abs() < 1e-5);
        assert!(
            (column[1] - 2.5).abs() < 1e-4 && (column[4] - 2.5).abs() < 1e-4,
            "{column:?}"
        );
    }

    #[test]
    fn shapes_and_gradients_flow_through_expert_and_manager() {
        let device = Device::flex().autodiff();
        let config = config();
        let n = 4;
        let input = inputs(n, &[0.0, 1.0, 0.0, 1.0], &config, &device);
        let expert = Expert::new(&config, &device);
        let q = expert.forward(&input);
        assert_eq!(q.dims(), [n, 2]);
        let manager = Manager::new(&config, &device);
        let (weights, latent) = manager.forward(&input);
        assert_eq!(weights.dims(), [n, EXPERTS]);
        assert_eq!(latent.dims(), [n, config.hidden]);
        let sums: Vec<f32> = weights
            .clone()
            .sum_dim(1)
            .into_data()
            .try_to_vec::<f32>()
            .unwrap();
        assert!(sums.iter().all(|s| (s - 1.0).abs() < 1e-4));
        let stacked = Tensor::cat(vec![q.clone().unsqueeze_dim::<3>(1); EXPERTS], 1);
        let meta = meta_q(weights, stacked);
        assert_eq!(meta.dims(), [n, 2]);
        // Equal experts: the meta value equals each expert's value.
        let (a, b): (Vec<f32>, Vec<f32>) = (
            meta.clone().into_data().try_to_vec::<f32>().unwrap(),
            q.clone().into_data().try_to_vec::<f32>().unwrap(),
        );
        for (x, y) in a.iter().zip(&b) {
            assert!((x - y).abs() < 1e-4);
        }
        let grads = q.sum().backward();
        let _ = grads; // backward ran without panicking
    }

    #[test]
    fn without_the_observer_the_values_are_still_finite() {
        let device = Device::flex();
        let mut off = config();
        off.use_observer = false;
        let input = inputs(2, &[0.0, 0.0], &off, &device);
        let a: Vec<f32> = Expert::new(&off, &device)
            .forward(&input)
            .into_data()
            .try_to_vec::<f32>()
            .unwrap();
        assert!(a.iter().all(|v| v.is_finite()));
    }
}
