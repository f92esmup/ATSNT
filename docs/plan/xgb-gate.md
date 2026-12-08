# Plan: `xgb_gate`, a GBDT classifier of long-only trade viability (hourly)

Source of truth for the strategy. Written 2026-12-08 after the owner's decisions below.

## Decisions (owner, 2026-12-08)

- Engine: `forust-ml` 0.8.1 (pure Rust GBDT) behind a `Classifier` trait; plan B is an own GBDT.
- Repository: keep the infrastructure, retire the swarm (done: P1).
- Examples: three presets per hourly candle, one example each, long only.
- Presets (starting point, frozen before any result is seen): A SL 1.0 / TP 1.5 ATR, 24 h;
  B SL 1.5 / TP 3 ATR, 48 h; C SL 2 / TP 6 ATR, 96 h.
- Entry: market order at the first trade at or after close + 1 s (latency sensitivity 0.5 to 5 s).
  SL and TP are set on the real fill price: TP a limit (maker), SL a market stop (taker).
- Target: `viable = 1` when the simulated trade's net PnL after costs is positive. Labels come from
  the tick tape, never from bar closes.
- Decision: a probability threshold. The model scores each preset of the candle and the strategy
  enters the best one at or above the threshold. The threshold is chosen on training folds only.
- One position at a time. Risk per trade 1 % (`EntryGate`).
- Costs: Kraken Pro entry tier, 0.40 % maker / 0.80 % taker.
- Data: BTCUSDT perpetual (Binance). **Pilot:** train on September and October 2026, validate on
  November 2026.

## Pilot caveats (must appear in every report)

- Two months are about 1,460 candles (4,400 rows): a smoke test of the pipeline, not evidence of edge.
- September 2026 was already inside the window used to judge the swarm, so it is not virgin.
- Presets reach 96 h ahead: purge the last 96 h of training labels and embargo the first 96 h of
  November from the first validation fold, or the labels overlap.
- Validation on November is used once, after the threshold and hyper-parameters are frozen.

## Phases

P0 baseline (done: fmt, clippy, 610 tests green). P1 retire the swarm, re-anchor the goldens on
`reference_breakout` (done). P2 triple-barrier labelling in `domain` with the tick-tape rule.
P3 causal features. P4 dataset builder. P5 `ml` crate (f64 confined there, rule R12). P6 validation
harness: purged walk-forward, baselines (buy every candle, permuted labels, random with the same
rate), calibration, leakage tests. P7 register `xgb_gate`. P8 pilot report.

Acceptance and the full methodology are in the approved planning notes; the key tests are
`labeler_engine_parity` (a label's PnL equals the tick simulation's PnL for the same trade), a
feature-causality test (truncating the future changes no feature) and bit-exact retraining.
