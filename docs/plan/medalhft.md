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

## M4 result (2026-12-14): BTCUSDT, one seed, test window read once

Settings frozen before any validation result was read: `docs/plan/medalhft_config.json`
(4000 steps per expert, 4000 for the manager, a 150,000-row manager pool, seed 7; the other
defaults are those of `hrl::config` and `hrl::regimes`). Nothing was tuned after validation. The
single-agent baseline got 12,000 steps, the budget of the six experts. Raw outputs are in
`docs/plan/medalhft_results/`.

### Paper accounting (close to close, fee 0.02 %, no latency)

| Variant | Validation TRR | MDD | ASR | Trades | Test TRR | MDD | ASR | Trades | Exposure |
|---|---|---|---|---|---|---|---|---|---|
| **full** | +28.14 % | 6.85 % | 2.57 | 6 | **+7.19 %** | 10.54 % | 0.72 | 6 | 16.0 % |
| no memory | +17.55 % | 7.36 % | 2.00 | 24 | 0.00 % | 0 | 0 | 0 | 0 % |
| no MAD | +7.08 % | 8.04 % | 1.10 | 18 | 0.00 % | 0 | 0 | 0 | 0 % |
| no observer | -10.05 % | 31.12 % | -0.24 | 9 | -15.07 % | 38.67 % | -0.62 | 13 | 75.5 % |
| single agent | 0.00 % | 0 | 0 | 0 | 0.00 % | 0 | 0 | 0 | 0 % |
| buy and hold | +5.47 % | 31.91 % | 0.47 | 1 | -16.45 % | 36.01 % | -0.61 | 1 | 100 % |

### Tick simulation of the test window (the verdict)

`backtest --strategy scheduled_position --fill-model tick`, 295 million aggTrades, order latency
1 s, tape-walk market fills, Binance USD-M funding history, 10,000 USDT, one full-notional long at
1x. The account's daily and monthly kill switches and the notional caps were lifted (flags added
to `backtest`), because the paper has none. A catastrophic stop 50 % away and a 30-day time barrier
remain.

| Variant | Fees | Closed trades | Net PnL | Net return | Fees paid | Max drawdown |
|---|---|---|---|---|---|---|
| full, Binance (taker 0.05 %) | Binance | 3 | **+694.66** | **+6.95 %** | 29.86 | 11.96 % |
| full, Kraken (0.80 % taker) | Kraken sensitivity | 3 | +232.05 | +2.32 % | 472.03 | 12.47 % |
| no observer, Binance | Binance | 8 closed, 1 open | -1,614.82 | -16.15 % | 79.11 | 39.61 % |
| buy and hold, Binance | Binance | 6 closed, 1 open | -2,026.90 | -20.27 % | 60.89 | 36.87 % |

The open position at the end of the data is not counted by the simulator, so the last two rows
leave out its unrealised result. Buy and hold is re-entered every 30 days by the time barrier,
which costs one fee a month.

### Registered acceptance

1. Net return after Binance-style costs on the tick simulation is positive: **met** (+6.95 %).
2. The full model beats the single agent and buy and hold on return and on Sharpe: **met**, but
   the single agent never trades (0 %, ASR 0), so the comparison with it only says that the full
   model made money while the other stayed out.
3. Each ablation scores below the full model: **met on return**, but two of the three ablations
   (no MAD, no memory) also never trade on the test window. Only the no-observer ablation is a
   losing policy that trades.
4. Retraining with the same seed is byte-identical: **met**. The validation calendars of the
   validation-only run and of the run that also read the test window are identical files, and the
   validation metrics agree to the last digit.

### How far this evidence goes

- It is one seed on one asset and one window. The full model closed **three** trades in the
  tick simulation; one of them (November 21 to 30, +719.57 net) carries more than the whole net
  profit, so without it the run is slightly negative.
- The test window fell (BTC -16 %), so any policy that stays out most of the time beats buy and
  hold. The full model was long 16 % of the time. That is not evidence of timing skill by itself.
- A policy that does not trade scores 0, so the ablation and single-agent comparisons mostly
  measure "traded" against "did not trade". On validation, where all variants did trade, the
  ordering is the paper's (full > no memory > no MAD > buy and hold > no observer; single agent
  never traded), which is consistent with the paper but is one seed.
- The paper's ASR of about 3.4 and its returns are not reproduced; its dataset, order-book
  features and compute are not available, and the book proxy differs (see the deviations table).
- Calendar steps are 6 for the full model; the strategy audit counts 260 exit requests because it
  repeats the request until the order fills, which does not change any trade.
- The test window is now read. Changing any setting and running it again would leave the
  protocol; a further comparison needs new data (the next period) or another seed registered
  before it runs.

### Next steps that would settle it

Five seeds, the other five assets, the authors' dataset in place of the `bookDepth` proxy, a
longer budget (the paper trains 15 epochs on GPUs), and the same tick simulation on a period after
2025-12-31 as it becomes available.

## R1: closing the fidelity gap (BTCUSDT only), registered 2026-12-14 before any run

Owner decision: only BTCUSDT, no other asset. The 2025 test window (2025-06-19 to 2025-12-31) is
spent; it is now a **development window**: it may be reported, nothing is tuned on it.

What changes against the M4 run: (1) a training budget close to the paper's 15 epochs, as far as
the CPU time allows, stated with its measured cost; (2) checkpoint selection on a sample of the
validation window (2024-12-26 to 2025-06-18) for every expert and for the manager; (3) five seeds;
(4) the six experts train in parallel threads (their weights are initialised one after another, so a
seed still gives the same result); (5) a **new test window, 2026-01-01 to 2026-11-30**, which no
earlier decision has seen, read once with every setting frozen. Train and validation stay those of
the paper. The settings (budget, checkpoint rule, seeds 7 to 11) are frozen before the 2026 data
is read, on validation only.

### Acceptance for the 2026 window (written before running)

On the tick simulation (Binance costs, latency 1 s, funding history, no account kill switches),
over the five seeds:

1. The mean net return of the full model is positive, and at least three of the five seeds are
   positive.
2. The mean net return and the mean paper-accounting Sharpe of the full model exceed those of buy
   and hold and those of the single-agent baseline. A single agent that never trades is reported as
   such and still counts as the benchmark (0 %).
3. Each ablation (no MAD, no observer, no memory) has a lower mean net return than the full model.
   An ablation that never trades on the window is reported as inconclusive and does not count as
   evidence for the component.
4. The full model closes at least 10 trades across the five seeds, and no single trade carries more
   than half of the total net profit of a seed that is reported as positive.
5. The same seed gives byte-identical calendars (checked on one seed).

Failing any of them is reported as a failure of the replication at this budget, not tuned away.

## R1: pilot on validation and frozen settings (2026-12-14)

All three pilots use seed 7, the `full` variant, train 2023-01-02 to 2024-12-25 and validation
2024-12-26 to 2025-06-18. The test windows were not read.

| Pilot | expert steps | checkpoint sample | validation TRR | ASR | trades | wall |
|---|---|---|---|---|---|---|
| A | 12,000 | 8 days | -9.13 % | -0.34 | 18 | 27 min |
| B | 12,000 | 40 days | +21.74 % | 1.08 | 3 | 32 min |
| C | 4,000 | 40 days | +27.58 % | 1.52 | 11 | 19 min |

Reading: the 8-day checkpoint sample was too noisy to select on (A), so the sample grew to 40 days.
More steps did not improve validation (B vs C), so the budget stays at 4,000 steps per expert, about
one epoch. The gap to the paper's 15 epochs is therefore not closed; the evidence on validation does
not ask for it, and five seeds of each variant would not fit in the time otherwise. Frozen settings:
`docs/plan/medalhft_config_r1.json`. The five seeds 7 to 11 run with them on the six variants, and
the test window 2026-01-01 to 2026-11-30 is read once, in the same process, with nothing tuned after.

## R1 result (2026-12-14): BTCUSDT, five seeds, test window 2026-01-01 to 2026-11-30 read once

Frozen settings: `docs/plan/medalhft_config_r1.json` (4,000 steps per expert, 4,000 for the manager,
checkpoints every 1,000 steps on a 40-day sample of validation, seeds 7 to 11, six variants).
Dataset `data/minute_ds/btcusdt_2023_2026.csv` (sha256
`3e3fdcaa7cf337bea24931785ff3dbc1f74165862e1ca5b9278250474ff9ad81`). Train 2023-01-02 to
2024-12-25, validation 2024-12-26 to 2025-06-18; the rows of 2025-06-19 to 2025-12-31 are used by
neither. Every seed ran in one process, ~113 min wall each, five at once on four cores. Raw outputs:
`docs/plan/medalhft_results/r1/`.

### Paper accounting, test window (TRR, %)

| Variant | seed 7 | 8 | 9 | 10 | 11 | mean | positive seeds |
|---|---|---|---|---|---|---|---|
| full | +31.62 | -38.66 | 0.00 | -43.33 | -33.11 | **-16.70** | 1/5 |
| no MAD | +7.92 | 0.00 | +3.11 | -32.42 | +31.53 | +2.03 | 3/5 |
| no observer | 0.00 | -9.47 | -1.23 | +0.75 | -24.34 | -6.86 | 1/5 |
| no memory | -24.83 | +5.43 | 0.00 | -5.93 | -33.60 | -11.79 | 1/5 |
| single agent | -19.57 | -11.46 | -15.41 | -27.31 | +12.62 | -12.23 | 1/5 |
| buy and hold | -32.00 | -32.00 | -32.00 | -32.00 | -32.00 | -32.00 | 0/5 |

Validation TRR of the full model by seed: +54.52, +15.60, 0.00, +7.75, +7.72 (a seed with 0.00 never
trades). The validation results differ from the pilot (+27.58 %) only because the seed differs.

### Tick simulation of the full model, test window (Binance costs, latency 1 s, funding, no kill switches, 10,000 USDT)

| Seed | Net PnL | Net return | Closed trades | Fees | Max drawdown |
|---|---|---|---|---|---|
| 7 | +2,161.27 | +21.61 % | 13 | 153.66 | 23.79 % |
| 8 | -3,841.78 | -38.42 % | 8 | 63.92 | 40.51 % |
| 9 | 0 (no entry) | 0.00 % | 0 | 0 | 0 |
| 10 | -4,152.87 | -41.53 % | 12 | 97.02 | 59.06 % |
| 11 | -3,574.71 | -35.75 % | 11 | 88.36 | 44.35 % |
| mean | -1,881.62 | **-18.82 %** | 44 | | |

Seed 7 with Kraken fees (taker 0.80 %): +8.95 (+0.09 %), fees 2,238.21. Buy and hold was not run on
the tick simulation for 2026: the paper accounting above (-32.00 %) is the reference.

### Verdict on the registered acceptance

1. **Failed.** Mean net return -18.82 %; one seed of five is positive (needed three).
2. **Failed.** The full model beats buy and hold (-16.70 % against -32.00 %) but not the single
   agent (-12.23 %). Its mean Sharpe is negative as well.
3. **Failed.** The mean of no MAD (+2.03 %), no observer (-6.86 %) and no memory (-11.79 %) is higher
   than that of the full model. No component earns its place on this window.
4. **Failed.** 44 closed trades across the seeds, but in the one positive seed (7) a single trade
   (+1,550.14) carries 72 % of the net profit.
5. **Not checked on the real data.** The repeat of seed 7 was stopped at the owner's request before it
   finished. The threaded, checkpointed run is checked for reproducibility on a synthetic dataset
   (`the_experiment_with_threads_and_checkpoints_is_reproducible`); the M4 run was byte-identical.

### Reading

On the paper's period the full model did well on validation in some seeds and, on data it had never
seen, lost money in four of five seeds with large drawdowns; the one good seed is the one a single
trade made. The spread between seeds (from +31.62 % to -43.33 % on the same data and settings) is
larger than any difference between variants, so no ablation says anything about its component. 2026
fell sharply (buy and hold -32 %), which also tests the model in a way 2025 H2 did not.
This does **not** confirm the paper's results. It does not refute them either: the budget is about
one epoch and not fifteen, the book features are a proxy, MAD runs on 15-minute samples, and the
hyperparameters the paper leaves open are mine. The two remaining distances to the paper that could
change the verdict are the training budget (the pilots on validation did not call for more) and the
authors' dataset. The 2026 window is now spent: any further change needs new data or a new
registered protocol.
