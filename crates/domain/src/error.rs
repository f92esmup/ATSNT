use thiserror::Error;

/// Domain errors representing financial or state invariant violations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DomainError {
    #[error("threshold must be strictly positive, got: {0}")]
    InvalidThreshold(String),
    #[error("price must be strictly positive, got: {0}")]
    InvalidPrice(String),
    #[error("quantity must be strictly positive, got: {0}")]
    InvalidQuantity(String),
    #[error("window size must be at least 2, got: {0}")]
    InvalidWindowSize(usize),
    #[error("invalid order state transition from {from} to {to}")]
    InvalidStateTransition { from: String, to: String },
    #[error("fill quantity exceeds remaining order quantity")]
    OverfillError,
    #[error("not enough data: {0}")]
    InsufficientData(String),
    #[error("invalid target position: {0}")]
    InvalidTarget(String),
    /// An instrument name that is empty or holds characters an exchange symbol never has.
    #[error("invalid instrument name: {0:?}")]
    InvalidInstrument(String),
    /// A time barrier that does not end after the decision.
    #[error("the time barrier must end after the decision: hold of {0} ms")]
    InvalidTimeBarrier(i64),
    /// A tree model that is malformed or is given rows of the wrong width.
    #[error("invalid tree model: {0}")]
    InvalidModel(String),
}
