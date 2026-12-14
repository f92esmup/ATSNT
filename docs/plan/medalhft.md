# Plan: MedalHFT replication in Rust (arXiv 2612.16415), BTCUSDT first

Source of truth for this strategy line. Written 2026-12-14 after the owner's decisions below.
The paper: *Multi-Scale Frequency Domain Learning for High-Frequency Trading via Hierarchical
Reinforcement Learning* (Liu et al., v1, 10 Dec 2026). Neither its code nor its dataset is public.

## Decisions (owner, 2026-12-14)

- Scope: phased, BTCUSDT first. The other five assets and five seeds come later.
- Costs: the replication verdict uses the paper's Binance-style costs (taker 0.05 %, maker 0.02 %,
  slippage from latency on the tick tape). Kraken costs (0.40 % / 0.80 %) are a sensitivity column.
- Order book: the paper's top-5-level features are replaced by a proxy built from Binance
  `bookDepth` (aggregated depth at +-1 to 5 % of mid) until the authors release their dataset.
- Branch: `claude/bold-mccarthy-3g8eir`, from `main` (f04f34e). The other remote branches were
  already merged into `main`; their deletion was requested by the owner (see the ledger below).

## Method (what is built)

1. **MAD** (`hrl::mad`): Butterworth low-pass (offline, non-causal, used only to label training
   subsets), PELT with an L1, L2 or RBF segment cost, greedy merge of adjacent segments by mean and
   slope. Run on trend, volatility and liquidity series. Six regime subsets: bull, bear, high vol,
   low vol, strong liquidity, weak liquidity.
2. **Market observer** (`hrl::observer`): DFT of 1-, 3- and 5-minute sequences as fixed sine and
   cosine matrices, `[real || imag]`, Linear + GELU, three bands, bottleneck width
   `r_k = floor(r_min + (r_max - r_min)(1 - f_k/F)^p)`, LayerNorm, cross-scale fusion per band,
   softmax band gate.
3. **Experts** (`hrl::expert`): six dueling double-DQN agents with AdaLN conditioned on position,
   a learnable fusion gate with the observer, and a TD + KL loss towards a dynamic-programming
   demonstration policy (`hrl::demo`).
4. **Manager** (`hrl::manager`, `hrl::memory`): softmax weights over six frozen expert Q-vectors,
   dual memory (FIFO short-term, priority + diversity long-term), loss `TD + mem + KL + coord`.

## Deviations from the paper (declared up front)

| Paper | Here | Why |
|---|---|---|
| Top-5 LOB levels (wap, spread, per-level depth) | `bookDepth` proxy: depth at +-1..5 %, imbalance, depth slope, depth-weighted level. `wap_1`, `wap_2`, `price_spread` dropped | No free level-2 history; the repo has no book data (WP-10) |
| MAD on every minute | MAD on a 15-minute subsample, labels projected back to minutes | RBF-cost PELT on about 1 M points does not fit in memory |
| 15 epochs, 8 GPUs, 5 seeds | CPU only (4 cores), epochs set from a measured time budget, one seed first | Hardware |
| Reward on close-to-close, fee 0.02 % | Same for training and for the "paper accounting" column; the verdict is the tick simulation | Orders must never fill on bar closes (AGENTS.md) |
| Six assets | BTCUSDT only | Phased scope |

## Ambiguities resolved (fixed before reading validation)

- Observer windows: "15-minute look-back" read as T1 = 15, T3 = 5, T5 = 3 steps. Configurable.
- Hidden size 64 (paper). Position size m = 1 notional unit.
- Not defined by the paper: memory confidences `c_s`, `c_l`, `c_mem`, priority `p` (|TD error|),
  manager state `s_h`, `alpha`, the `lambda` weights, `beta_b`, top-k. Defaults are written in
  `hrl::config` and frozen before validation is read.
- The paper's CR formula (`E[r]/|MDD|`) is used as printed for the comparison column; the usual
  annualised-return / MDD version is reported next to it.
- Table 8 of the paper (Pearson near 0 against Spearman 0.2 to 0.4) is not reproduced as a claim.

## Acceptance, registered before any run

On the BTCUSDT test window (2025-06-19 to 2025-12-31), read once, with every setting frozen on
train and validation (2023-01-01 to 2024-12-25, and 2024-12-26 to 2025-06-18):

1. Net return after Binance-style costs on the tick simulation is positive.
2. The full model beats the single-agent DDQN and buy-and-hold on return and on Sharpe.
3. Each ablation (no MAD, no observer, no dual memory) scores below the full model.
4. Retraining with the same seed is byte-identical.

Failing any of them is reported as a failure of the replication, not tuned away. Kraken-cost
results are reported next to these and do not change the verdict.

## Phases

M0 plan and branches. M1 data (1-minute klines, bookDepth), causal minute features, dataset
builder. M2 `hrl` crate. M3 `scheduled_position` strategy and tick execution. M4 experiments and
report.

## Ledger

- 2026-12-14: remote branch deletion (`claude/eloquent-dirac-nb5uph`, `claude/upbeat-albattani-sg5vr7`,
  `claude/zen-mayer-keab4c`; all with no commits outside `main`, no open PR) was requested by the
  owner. The push was refused with HTTP 403 and the REST attempt was denied by the permission
  classifier, so the branches still exist. The owner can delete them from GitHub.

## M1 done (2026-12-14): data and minute features

- `adapters::binance_minute_archive` and the `fetch_minute_data` binary download monthly 1-minute
  klines and daily `bookDepth` archives (SHA-256 checked, files kept under `data/minute/`, which
  is git-ignored). BTCUSDT 2023-01 to 2025-12: 36 kline months and 1,092 of 1,096 book-depth days
  (Binance has no archive for 2023-02-08, 2023-02-09, 2023-09-02 and 2024-04-18; the last
  snapshot carries over them).
- `domain::analytics::minute_features`: 40 causal features per minute (see its module doc), tested
  for causality (truncating or rewriting the future changes no row), hand-computed candle and book
  values, and an exact rolling least-squares slope.
- `build_minute_dataset` wrote `btcusdt_2023_2025.csv`: 1,576,801 rows from 2023-01-02 to
  2026-01-01, no kline gaps, SHA-256
  `3a7c4f1ef15d84b37ea8952b8f70cb2be9363713453ccce73b54bd130b1427d8`.

## M2 and M3 done (2026-12-14)

- `hrl` (burn 0.22, CPU): MAD on a 15-minute subsample (Butterworth `filtfilt`, PELT with L1 and
  RBF-feature costs, greedy merge), observer, six experts, manager with dual memory, `pipeline`.
  30 unit and 2 integration tests, including a planted-signal market where the expert learns the
  signal and a second run with the same seed gives bit-identical values. Training that shares
  burn's process-wide seed is serialised in tests.
- Regime defaults (trend 2.0, volatility 15, liquidity 5 PELT penalties) give about 83, 563 and
  1289 segments on the training window. They were set on the training window's segment counts only
  (paper Fig. 8-9), before any validation result.
- Inference runs on the plain device with a gradient-free copy of the network. With autodiff on, the
  graph over 252,000 evaluation rows took 12 GB.
- `scheduled_position` (registered as `scheduled`): enters with a market order on the first trade
  at or after a calendar step, exits on a signal exit, one full-notional long at 1x leverage. The
  parity test on a synthetic tape checks entry and exit timing (latency plus one to three ticks),
  the exact taker fee on both legs and the notional.
- `medal` writes `<variant>_<window>.json` calendars; they are the `--shared-config` of
  `backtest --strategy scheduled_position --fill-model tick`.
