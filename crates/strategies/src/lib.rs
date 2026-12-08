// AGENTS.md: no unwrap or expect in production code; test builds keep them.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

// Test-only: the generic strategy contract suite, run by the registry tests. Its panics are
// assertions, so it is never compiled into production code.
#[cfg(test)]
mod contract;
pub mod reference_breakout;
pub mod registry;
pub mod strategy;
pub mod swarm_consensus;

pub use reference_breakout::{
    BreakoutConfig, BreakoutExtractor, BreakoutSample, BreakoutShared, BreakoutSpace,
    ReferenceBreakout,
};
pub use registry::{
    canonical_id, dispatch, dispatch_all, strategy_ids, strategy_names, unknown_strategy_message,
    StrategyVisitor,
};
pub use strategy::{
    Decision, FeatureExtractor, HyperparameterSpace, MarketEvent, MarketType, OptimizableStrategy,
    PositionView, Strategy, StrategyScope, StrategyView,
};
pub use swarm_consensus::{
    Agent, FeedVote, FeedWeights, FeedWeightsError, PolicyConfig, PriorParam, SwarmConfig,
    SwarmConsensusStrategy, SwarmEnsemble, SwarmPolicySpace, SwarmPriorsConfig,
};
