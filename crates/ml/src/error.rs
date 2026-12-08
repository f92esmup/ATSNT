//! Errors of the training crate.

use thiserror::Error;

/// What can go wrong while loading data, training or exporting.
#[derive(Debug, Error)]
pub enum MlError {
    /// The dataset text is not what `build_dataset` writes.
    #[error("invalid dataset: {0}")]
    Dataset(String),
    /// The training library refused the data or the parameters.
    #[error("training failed: {0}")]
    Training(String),
    /// The trained trees cannot be expressed as a decimal model.
    #[error("export failed: {0}")]
    Export(String),
    /// A model file that cannot be read or is inconsistent.
    #[error("invalid model file: {0}")]
    ModelFile(String),
    /// The decimal model rejected the trees.
    #[error(transparent)]
    Domain(#[from] domain::DomainError),
}
