//! Hierarchical reinforcement learning for minute-level trading (MedalHFT replication).
//!
//! Regime decomposition ([`mad`]), a frequency-domain market observer, six specialised dueling
//! double-DQN experts and a memory-augmented manager. The crate does no I/O: it takes dataset text
//! and returns models and action calendars. Floating point and the training library live here and
//! in `ml` only (rule R12); the engine sees the result as a schedule of target positions.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod config;
pub mod data;
pub mod demo;
pub mod error;
pub mod mad;
pub mod memory;
pub mod nets;
pub mod pipeline;
pub mod policy;
pub mod regimes;
pub mod train;

pub use config::HrlConfig;
pub use error::HrlError;
