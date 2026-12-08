//! Training of the gate: a boosted-tree classifier on the labelled dataset.

use domain::TreeEnsemble;
use forust_ml::gradientbooster::ImportanceMethod;
use forust_ml::metric::Metric;
use forust_ml::objective::ObjectiveType;
use forust_ml::sampler::SampleMethod;
use forust_ml::{GradientBooster, Matrix};
use serde::{Deserialize, Serialize};

use crate::dataset::{TrainingSet, MODEL_FEATURE_COUNT, MODEL_FEATURE_NAMES};
use crate::error::MlError;
use crate::export::export_ensemble;

/// The knobs of the booster. The defaults are conservative for a few thousand rows: shallow trees,
/// a small step, strong regularisation and early stopping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GbdtParams {
    /// Most trees to grow.
    pub iterations: usize,
    /// Depth of each tree.
    pub max_depth: usize,
    /// Step each tree takes.
    pub learning_rate: f64,
    /// L2 penalty on leaf weights.
    pub l2: f64,
    /// Least hessian weight a leaf must hold.
    pub min_leaf_weight: f64,
    /// Smallest loss reduction that justifies a split.
    pub gamma: f64,
    /// Share of the rows each tree sees.
    pub subsample: f64,
    /// Share of the columns each tree sees.
    pub colsample_bytree: f64,
    /// Histogram bins per column.
    pub nbins: u16,
    /// Seed of the random sampling.
    pub seed: u64,
    /// Stop when the early-stopping set's logloss has not improved for this many trees.
    pub early_stopping_rounds: Option<usize>,
}

impl Default for GbdtParams {
    fn default() -> Self {
        Self {
            iterations: 300,
            max_depth: 3,
            learning_rate: 0.05,
            l2: 10.0,
            min_leaf_weight: 5.0,
            gamma: 0.0,
            subsample: 0.8,
            colsample_bytree: 0.8,
            nbins: 64,
            seed: 42,
            early_stopping_rounds: Some(30),
        }
    }
}

/// A trained model and what produced it.
pub struct TrainedModel {
    /// The booster as the library holds it (floating point).
    pub booster: GradientBooster,
    /// The same trees as a decimal model.
    pub ensemble: TreeEnsemble,
    /// The parameters used.
    pub params: GbdtParams,
    /// Rows the trees were fit on.
    pub train_rows: usize,
    /// Mean split gain per feature, by column, in [`MODEL_FEATURE_NAMES`] order; 0 if unused.
    pub gain: Vec<f64>,
}

impl TrainedModel {
    /// Probability of the positive class for each row of the set, from the floating-point booster.
    pub fn predict_probabilities(&self, set: &TrainingSet) -> Vec<f64> {
        let matrix = Matrix::new(&set.x, set.rows, MODEL_FEATURE_COUNT);
        self.booster
            .predict(&matrix, false)
            .into_iter()
            .map(|margin| 1.0 / (1.0 + (-margin).exp()))
            .collect()
    }

    /// The model as the file the strategy loads. `dataset_sha256` ties it to its training data.
    pub fn to_file(&self, dataset_sha256: &str) -> ModelFile {
        ModelFile {
            feature_names: MODEL_FEATURE_NAMES
                .iter()
                .map(ToString::to_string)
                .collect(),
            params: self.params.clone(),
            dataset_sha256: dataset_sha256.to_string(),
            train_rows: self.train_rows,
            ensemble: self.ensemble.clone(),
        }
    }
}

/// The stored model: the decimal trees, the column names they read and where they came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelFile {
    /// Names of the columns, in the order the trees read them.
    pub feature_names: Vec<String>,
    /// How it was trained.
    pub params: GbdtParams,
    /// SHA-256 of the training CSV.
    pub dataset_sha256: String,
    /// Rows it was trained on.
    pub train_rows: usize,
    /// The trees.
    pub ensemble: TreeEnsemble,
}

impl ModelFile {
    /// The file as JSON text.
    pub fn to_json(&self) -> Result<String, MlError> {
        serde_json::to_string_pretty(self).map_err(|e| MlError::ModelFile(e.to_string()))
    }

    /// Reads and checks a model file: the trees are validated while parsing, and the columns must
    /// be the ones this build feeds the model.
    pub fn from_json(text: &str) -> Result<Self, MlError> {
        let file: Self =
            serde_json::from_str(text).map_err(|e| MlError::ModelFile(e.to_string()))?;
        let names_match = file.feature_names.len() == MODEL_FEATURE_NAMES.len()
            && file
                .feature_names
                .iter()
                .zip(MODEL_FEATURE_NAMES.iter())
                .all(|(a, b)| a == b);
        if !names_match || file.ensemble.n_features() != MODEL_FEATURE_COUNT {
            return Err(MlError::ModelFile(
                "the model reads other columns than this build provides".to_string(),
            ));
        }
        Ok(file)
    }
}

/// Trains on `set`. With `early_stopping_set` the number of trees is cut at the best logloss on
/// it; that set must be later than, and purged from, the training rows (the caller's duty).
///
/// Always single-threaded with a fixed seed: the same inputs give the same model, bit for bit.
pub fn train(
    set: &TrainingSet,
    params: &GbdtParams,
    early_stopping_set: Option<&TrainingSet>,
) -> Result<TrainedModel, MlError> {
    if set.rows == 0 {
        return Err(MlError::Training("no rows".to_string()));
    }
    let sample_method = if params.subsample < 1.0 {
        SampleMethod::Random
    } else {
        SampleMethod::None
    };
    let mut booster = GradientBooster::default()
        .set_objective_type(ObjectiveType::LogLoss)
        .set_iterations(params.iterations)
        .set_max_depth(params.max_depth)
        .set_learning_rate(params.learning_rate as f32)
        .set_l2(params.l2 as f32)
        .set_min_leaf_weight(params.min_leaf_weight as f32)
        .set_gamma(params.gamma as f32)
        .set_subsample(params.subsample as f32)
        .set_sample_method(sample_method)
        .set_colsample_bytree(params.colsample_bytree)
        .set_nbins(params.nbins)
        .set_seed(params.seed)
        .set_parallel(false)
        .set_initialize_base_score(true)
        .set_evaluation_metric(Some(Metric::LogLoss))
        .set_early_stopping_rounds(early_stopping_set.and(params.early_stopping_rounds));

    let matrix = Matrix::new(&set.x, set.rows, MODEL_FEATURE_COUNT);
    let weights = vec![1.0; set.rows];
    let eval_weights = early_stopping_set.map(|e| vec![1.0; e.rows]);
    let evaluation = match (early_stopping_set, eval_weights.as_ref()) {
        (Some(e), Some(w)) if e.rows > 0 => Some(vec![(
            Matrix::new(&e.x, e.rows, MODEL_FEATURE_COUNT),
            e.y.as_slice(),
            w.as_slice(),
        )]),
        _ => None,
    };
    booster
        .fit(&matrix, &set.y, &weights, evaluation)
        .map_err(|e| MlError::Training(e.to_string()))?;

    let ensemble = export_ensemble(&booster)?;
    let mut gain = vec![0.0; MODEL_FEATURE_COUNT];
    for (feature, value) in booster.calculate_feature_importance(ImportanceMethod::Gain, false) {
        if let Some(slot) = gain.get_mut(feature) {
            *slot = f64::from(value);
        }
    }
    Ok(TrainedModel {
        booster,
        ensemble,
        params: params.clone(),
        train_rows: set.rows,
        gain,
    })
}
