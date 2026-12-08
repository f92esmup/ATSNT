//! ATSNT Domain Engine - Pure financial accounting models and quantitative analytics.
//!
//! Enforces zero I/O, zero network dependencies, and 100% deterministic arithmetic.

// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod accounting;
pub mod analytics;
pub mod book;
pub mod dataset;
pub mod decision;
pub mod error;
pub mod futures;
pub mod gate;
pub mod instrument;
pub mod labeling;
pub mod market;
pub mod metrics;
pub mod order;
pub mod position;
pub mod risk;
pub mod trade;
pub mod tree_model;

// Re-exports of core domain and analytical types
pub use analytics::{
    AlmaSlope, AtrRatio, BarAggregator, BarInput, FeedBar, RangeBarAggregator, RollingZScore,
    TickBarAggregator, TimeBarAggregator, VolumeBarAggregator, VwapDeviation, WilderAtr, WilderRsi,
    ZScoreResult,
};
pub use book::{Book, BookEntry, PortfolioLimits};
pub use dataset::{funding_cost, DatasetBuilder, DatasetConfig, DatasetRow, RowOutcome, RowStatus};
pub use decision::{
    Decision, InstrumentPosition, MarketEvent, PositionView, ProtectiveExits, StrategyView,
    SIGNAL_EXIT,
};
pub use error::DomainError;
pub use gate::{AccountState, EntryGate, EntryRefusal, MarginRule};
pub use instrument::{InstrumentId, InstrumentSpec, UNNAMED_INSTRUMENT};
pub use labeling::{label_long, ExitKind, LabelOutcome, LabelRules, LabeledTrade, TradePreset};
pub use market::MarketType;
pub use order::{Order, OrderIntent, OrderStatus, OrderType, TimeInForce};
pub use position::{Position, PositionSide};
pub use risk::{RiskError, RiskPolicy};
pub use trade::{Side, Trade};
pub use tree_model::{sigmoid, Tree, TreeEnsemble, TreeNode};
