//! Quantitative analytics: bar feeds and indicators.
//!
//! Implements mathematical and feature-engineering primitives following
//! Marcos López de Prado's *Advances in Financial Machine Learning* (AFML):
//! - Microstructural rolling statistics (Rolling Z-Score) in [`stats`].
//! - Time, tick, volume and range bar feeds in [`feeds`].
//! - Technical indicators (RSI, ATR, ATR ratio, ALMA slope, VWAP deviation) in
//!   [`indicators`].

pub mod candle_features;
pub mod feeds;
pub mod indicators;
pub mod minute_features;
pub mod stats;

pub use candle_features::{
    FeatureEngine, FeatureRow, HourlyBar, HourlyBarBuilder, FEATURE_COUNT, FEATURE_NAMES, HOUR_MS,
    WARM_UP_BARS,
};
pub use feeds::{
    BarAggregator, FeedBar, RangeBarAggregator, TickBarAggregator, TimeBarAggregator,
    VolumeBarAggregator,
};
pub use indicators::{AlmaSlope, AtrRatio, BarInput, VwapDeviation, WilderAtr, WilderRsi};
pub use minute_features::{
    DepthSnapshot, MinuteBar, MinuteFeatureEngine, MinuteRow, MINUTE_FEATURE_COUNT,
    MINUTE_FEATURE_NAMES, MINUTE_MS, MINUTE_WARM_UP,
};
pub use stats::{RollingZScore, ZScoreResult};
