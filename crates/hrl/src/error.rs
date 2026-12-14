//! Errors of the hierarchical agents.

use thiserror::Error;

/// Everything that can go wrong in dataset parsing, regime detection and training.
#[derive(Debug, Error)]
pub enum HrlError {
    /// A dataset file that is not what the builder writes.
    #[error("invalid dataset: {0}")]
    Dataset(String),
    /// A setting that makes no sense.
    #[error("invalid configuration: {0}")]
    Config(String),
    /// Not enough data for what was asked.
    #[error("not enough data: {0}")]
    Insufficient(String),
    /// A model file that cannot be read or written.
    #[error("model file: {0}")]
    Model(String),
}
