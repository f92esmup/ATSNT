# Plan: `xgb_gate`, a GBDT classifier of long-only trade viability (hourly)

Source of truth for the strategy. Written 2026-12-08 after the owner's decisions below.

## Decisions (owner, 2026-12-08)

- Engine: `forust-ml` 0.8.1 (pure Rust GBDT) behind a `Classifier` trait; plan B is an own GBDT.
- Repository: keep the infrastructure, retire the swarm (done: P1).
- Examples: three presets per hourly candle, one example each, long only.
- Presets (starting point; A was widened on 2026-12-08, see P4): A SL 1.0 / TP 4 ATR, 24 h;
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

## P2 done (2026-12-08): triple-barrier labelling

- `domain::label_long` (`crates/domain/src/labeling.rs`) replays one long candidate on the tick
  tape under the venue's own rules: entry at the first buyer-initiated print after the latency,
  barriers armed by the first print that crosses them, exit at the first seller-initiated print
  after the latency, take profit at its limit with the maker fee. The result is per unit of
  notional, so it does not depend on sizing. A trade the tape cannot finish is `Unresolved`, and an
  entry with no buyer print before the deadline is `Unfilled`; neither carries a label.
- `OrderIntent::barriers_from_fill` (opt-in, default off, so existing goldens are untouched)
  re-bases the stop and take profit onto the real entry fill in the session and the bar engine.
- `crates/backtest/tests/labeler_engine_parity.rs` is the realism guarantee: on 24 simulated
  trades (8 stop, 7 take profit, 9 time barrier) the label and the tick simulation agree on entry
  and exit time and price, on the exit reason and on the net return.
- Known limits: the label assumes one print fills the order (true for BTCUSDT at this size, to be
  rechecked if the size grows); the funding paid during the hold is not in the label (it is small
  against the 0.4 % / 0.8 % fees at 24 to 96 h, and will be added as a feature or a cost in P4).

## P3 done (2026-12-08): causal features

Decisions (owner): a compact set of 18 features; no calendar features in the pilot; funding is a
cost in the label, not a feature; no discrete candle patterns (pin bar, engulfing, inside bar):
the continuous candle and range features carry that information and the pilot has too few
candles for rare binary flags.

Code: `domain::analytics::candle_features` (`HourlyBarBuilder`, `FeatureEngine`, `FeatureRow`).
It lives in `domain`, not in a new crate as first planned: it is pure fixed-point math, so R5, R7
and R11 already cover it and the architecture contract needs no change. `ml` (P5) will be a crate.

The 18 features: returns in ATR at 1, 6, 24 and 72 h; position in the 24 h and 168 h range;
distance to the 24 h and 168 h EMA in ATR; candle close-location, body and range in ATR; volume
over the median of the previous 24 h and signed distance to the 24 h VWAP; ATR over price and
ATR over its 72 h mean; aggressor imbalance of the hour and of the last 24 h; trades over the
median of the previous 24 h. Each dataset row also carries the three preset parameters.

A row needs 168 closed candles: the pilot downloads about a week before 2026-09-01 as warm-up
(features only, no labels). Tested: no row before the warm-up, a row never changes when the
future is truncated or rewritten, hand-computed candle features, bounds, flat markets give no
row, the builder cuts at the hour and splits volume by aggressor.

## P4 done (2026-12-08): dataset builder

- `domain::DatasetBuilder` streams the tape once and emits one row per hourly candle and preset
  (18 causal features, the preset's three parameters, the triple-barrier outcome charged with the
  funding the long would have paid). A candle is labelled only once the tape has run past its
  horizon; the same rows come out whether the tape continues or stops (tested).
- `build_dataset` (`crates/backtest/src/bin/build_dataset.rs`) writes a CSV and a manifest with the
  SHA-256 of the CSV, the settings and the counts. The format is CSV rather than the Parquet first
  planned: the pilot has a few thousand rows, and a text file hashes the same on every machine.
  Tested end to end on a synthetic tape (`tests/build_dataset_cli.rs`), byte-identical on a rerun.
- Data: Binance USD-M BTCUSDT aggTrades, 22 to 31 August (warm-up only), September, October and
  November 2026 (139.7 M trades), and the monthly funding history. Files live in `data/`
  (git-ignored); the build is reproducible from `fetch_data` plus the funding CSVs.
- Superseded hashes (built with the first preset A, see the update below):
  - training, decisions 2026-09-01 to 2026-11-01, 4,392 rows:
    `3ef59dc8ab2457fcf7a910c40c3c26986ba8d647a1882632508ba272c870bbc6`
  - validation, decisions in November, 2,160 rows:
    `6628741884685f1b76fdc8bac48a275e1d2d13b0c12a1e98708cfb91d61add2b`.
    Its statistics have **not** been read. Its labels reach into December only as far as the
    tape goes: the last days' rows are `unresolved` and carry no label.
- Training-set facts (inspected, as they are the data the model learns from). Share of viable
  trades after fees and funding: A 0.75 % (11 of 1,464), B 23.4 %, C 21.9 %. Exits: A took profit
  in 40 % of the trades, yet the take profit (1.5 ATR, about 0.5 % of price) does not cover the
  1.2 % round-trip cost (0.8 % taker entry plus 0.4 % maker exit); B and C only pay when the move
  is large. The average net return per trade is about -1.4 % for every preset: **a trader that
  bought every candle would have lost money, so any edge must come from selecting the candles.**
- Consequence for the design: preset A is nearly never viable at these costs, so a classifier
  trained on it learns "never". Whether to widen it is an open decision of the owner (see the
  conversation of 2026-12-08); changing it counts as one more trial in the deflated statistics.

### P4 update (2026-12-08): preset A widened, Binance-cost sensitivity set

Owner's decision after the training facts above: preset A became **SL 1.0 / TP 4 ATR, 24 h**
(a take profit near 3.5 ATR is the least that can clear 1.2 % of cost). It was changed after
reading the training data and before reading the validation data; it counts as one extra trial
in the deflated statistics. The datasets were rebuilt, and a sensitivity set with Binance costs
(taker 0.05 %, maker 0.02 %) was built next to the Kraken-cost one. The decision stays on the
Kraken costs.

Pre-registered hashes (SHA-256 of the CSV, 2026-12-08):

| Dataset | Rows | SHA-256 |
|---|---|---|
| train Kraken costs, Sep-Oct | 4,392 | `c7aafd4cf1e94ee8b55f998c48d18b7df3270c5d862563f6c895201905690b2b` |
| validation Kraken costs, Nov | 2,160 | `eaaa683a57a31a97d06b2998fe7a27537f4f46f128e92c0fc862f971d133dea2` |
| train Binance costs, Sep-Oct | 4,392 | `b808ae786ace067b8e235bd1220a721610cd5e809e421f4a3fd27129f0ee1cdf` |
| validation Binance costs, Nov | 2,160 | `824ba5f25690adad9be4c71d51b7a4b3015c94bf43a89efa75bf64cc9ac12ef9` |

The validation sets have not been read. Training facts (viable share after fees and funding;
mean net return per trade after funding):

| Preset | Kraken costs: viable | mean net | Binance costs: viable | mean net |
|---|---|---|---|---|
| A | 11.7 % | -1.55 % | 28.6 % | -0.10 % |
| B | 23.4 % | -1.46 % | 37.0 % | -0.08 % |
| C | 21.9 % | -1.60 % | 25.3 % | -0.19 % |

Buying every candle loses money under both cost sets (the market had no free lunch in
September and October). The question for P5 and P6 is whether the features can pick the candles
whose net result is positive, and whether that survives a purge, an embargo and November.

## P5 done (2026-12-08): training, determinism, decimal inference

- `domain::tree_model`: `TreeEnsemble` evaluated in `Decimal` (split `value < threshold` goes left,
  as in the trainer; sigmoid via `MathematicalOps`; trees validated on load: children after parents,
  indices and feature counts in range).
- Crate `ml` (depends only on `domain`; the only crate with `forust-ml` and floats, rule R12):
  `dataset` (CSV text to column-major rows, `labeled` only, header checked), `model` (`GbdtParams`,
  single-threaded and seeded `train`, `ModelFile`), `export` (forust trees to Decimal, rounded to
  15 significant digits once), `metrics` (logloss, AUC, Brier, reliability).
- `train` binary: checks the dataset against its manifest SHA-256; early stopping on the last 20 %
  of the period with a 96 h purge; writes `model.json` and `report.json`. Calibration is measured,
  not corrected.
- Tests: byte-identical training, seed effect, decimal vs float probability within 1e-9 (also on
  unseen rows), AUC > 0.9 on a synthetic rule, AUC about 0.5 on shuffled labels, early stopping,
  model-file round trip and refusal of inconsistent trees.

### First training run (Kraken costs, September to October 2026 only; November untouched)

Two runs give the same `model.json` (sha256 `431995175c9e...a00`). Defaults: depth 3, rate 0.05,
L2 10, subsample 0.8, early stopping 30.

| Set | Rows | Base rate | Logloss | AUC | Brier |
|---|---|---|---|---|---|
| Trained (to 19 Oct, minus purge) | 3 225 | 0.202 | 0.492 | 0.785 | 0.157 |
| Early stopping (last 20 %) | 879 | 0.180 | 0.475 | 0.427 | 0.149 |

Reading: the early-stopping set stops the boosting at 2 trees and its AUC is below 0.5, so there
is no out-of-sample ranking skill yet. The 0.785 training AUC comes mostly from the preset columns
(preset A is viable far less often than B and C), not from candle features. This is the expected
outcome for a 4.4 k-row pilot; P6 judges it properly with purged walk-forward folds and baselines.

## P6 done (2026-12-09): validation harness and first verdict

Built in `ml` (`validation`, `selection`, `pbo`, `rng`, `harness`) and the `validate` binary:
purged walk-forward (21 days of history, 5 test blocks) and CPCV (6 groups, choose 2), both with a
96 h purge/embargo that drops every training row whose look-ahead window, widened by the embargo,
meets a test interval; a threshold chosen from a fixed grid (0.20 to 0.70) on inner out-of-fold
predictions of the fold's own training rows; one-position-at-a-time simulation over the dataset
rows (likeliest preset of a candle first); baselines (buy every candle per preset, presets-only
booster, shuffled labels, random picks as frequent as the model, constant base rate); pooled
calibration; PBO by CSCV over 9 configurations (depth 2/3/4 x rate 0.03/0.05/0.1, 100 trees) using
the CPCV groups; DSR from `backtest::optimization` with 99 trials (9 configurations x 11
thresholds). The primary configuration (depth 3, rate 0.05) was fixed before any result.
`validate` refuses the validation month by file name and by manifest period (tested).

Tests: fold property tests (no train window meets a test row, presets never split, 15 CPCV splits
with each group tested 5 times), simulation hand cases, threshold unaffected by scrambled test
labels, PBO hand-checked and noise cases, synthetic signal passes the model checks and noise
fails, byte-identical reports across runs.

### Verdict on September to October 2026: FAIL (negative result, nothing retuned)

Acceptance list as fixed before the run, report SHA-256 `43b4c7b4...cfcc` (Kraken costs; two runs
identical):

| Check | Kraken costs | Binance costs (sensitivity) |
|---|---|---|
| Mean OOS AUC > 0.55 | pass (0.565) | fail (0.517) |
| Mean AUC > presets-only baseline | fail (0.565 vs 0.577) | fail (0.517 vs 0.582) |
| Mean net return > 0 in at least 4 of 5 blocks | fail (no trades) | fail (1 block) |
| At least 30 OOS trades | fail (0) | pass (43) |
| DSR p < 0.05 | fail (no trades) | fail (0.979) |
| PBO < 0.5 | n/a (no trades) | fail (0.65) |
| Shuffled labels AUC 0.5 +/- 0.05 | fail (0.607) | fail (0.552) |

What it means:
- Under Kraken costs no threshold ever earned a positive mean on the inner out-of-fold predictions,
  so the policy never traded. Buying every candle loses about 1.6 % per trade for each preset.
- Under Binance costs the policy trades 43 times and loses on average; AUC is not above the
  presets-only baseline, which captures nothing but each preset's base rate.
- The shuffled-label null is wide: over 20 shuffles the AUC of a model with no signal has a
  standard deviation of 0.06 to 0.11 per block (clustered, autocorrelated candles), so a block AUC
  of 0.35 to 0.69 is within chance. The pre-registered band of +/- 0.05 is tighter than this data
  can support; it failed and is reported as failed. If a different test is wanted it must be
  fixed in writing before the validation month is read, and not tuned on these results.
- The only comfortably satisfied check is the mean AUC under Kraken costs, and it does not beat
  the presets-only model, so it is not evidence of candle-level signal.

Conclusion: with 4.4 k rows and these 18 features the gate shows no tradable edge. P7 (the strategy
wired through the registry with bar/tick parity) can still be built as machinery, but P8 should not
be expected to reverse this verdict, and the November month stays unread until then.
