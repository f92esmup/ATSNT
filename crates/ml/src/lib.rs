//! Training of the boosted-tree gate.
//!
//! This is the only crate that touches floating point and the only one that knows the training
//! library. It reads a dataset built by `build_dataset`, trains deterministically, and exports
//! the model as a [`domain::TreeEnsemble`], which a strategy evaluates in fixed-point decimal.
//! No file or network I/O happens here: callers pass text in and take text out.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod dataset;
pub mod error;
pub mod export;
pub mod harness;
pub mod metrics;
pub mod model;
pub mod pbo;
pub mod rng;
pub mod selection;
pub mod validation;

pub use dataset::{TrainingSet, MODEL_FEATURE_COUNT, MODEL_FEATURE_NAMES};
pub use error::MlError;
pub use export::export_ensemble;
pub use metrics::{auc, brier, logloss, reliability, ReliabilityBin};
pub use model::{train, GbdtParams, ModelFile, TrainedModel};
