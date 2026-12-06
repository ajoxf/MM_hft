# MM_hft: an opportunistic long-tail market-making desk (Rust, OKX)

**Status: Phase 0 (planning).** Workspace, core types, order book, configuration, OKX public
data connector, Binance/Bybit public reference feeds and the tick recorder are built. No order
path exists yet. Next step: run the recorder for 24 h and review one pair's book before any
more code (see "Next step" below).

## Mission

A two-sided market-making system that quotes bid and ask on **under-served crypto order
books** on OKX: mid-cap USDT perpetuals (spot later), new listings in their first week, and
books whose spreads blow out during volatility. It earns the **bid-ask spread**, keeps
inventory near flat, and hedges what it cannot shed.

At OKX VIP 4 we **pay** maker fees (perps 0.8 bps, spot 3.0 bps); there is no rebate. Every pair
must be profitable on spread income after fees, adverse selection and hedging. A future rebate
is upside, never the reason to quote.

## Positioning: we do not compete with the big firms

Jane Street, Citadel Securities, Wintermute, Jump and similar firms own BTC, ETH, SOL and the
other top ~20 pairs with microsecond latency and huge balance sheets. **We never fight them for
queue position there.** Our edge is selection and discipline, not speed:

| They optimise for | We optimise for |
|---|---|
| Microseconds on the most liquid books | Being present where they are not: $2M–$200M daily volume, 5–50 bps spreads |
| Constant presence everywhere | Opportunistic presence: new listings, volatility spikes, incentive programs |
| Volume and market share | Net P&L per unit of risk, after adverse selection |
| Kernel bypass, FPGAs, colocation | Clean Rust on cloud VMs in Tokyo; sub-ms internal latency |

So the code:

- **Never quotes the top-20 pairs by volume** (configurable denylist plus live ranking). They are
  used only as fair-value references and hedges.
- Treats the **pair scanner** as the most important strategy component: it decides where we
  can win; the quoter only decides how.
- **Measures adverse selection on every fill** (markouts) and drops a pair automatically when
  faster traders keep picking us off. If a book is toxic we leave; we do not try to be faster.
- Puts **safety before sophistication**: when a choice trades P&L for safety, it chooses safety.

## Phased plan (no phase is skipped)

| Phase | What | Gate to pass before moving on |
|---|---|---|
| 0 | Workspace, core types, order book, config, public connectors, recorder | Operator reviews 24 h of recorded data |
| 1 | Data, scanner, backtester, latency probe (no API keys) | **Gate 1:** on ≥ 2 weeks of data, backtest markout ratio < 50% of spread income on ≥ 10 pairs with positive net P&L after fees and hedging |
| 2a | Paper trading: full engine on live OKX data with simulated fills (2 weeks) | |
| 2b | OKX demo environment: real order path at zero risk (≥ 2 weeks); full order test suite | **Gate 2:** daily-P&L Sharpe > 2 over 4 weeks; zero unhandled panics; every kill switch tested by injection; paper markouts within 30% of backtest |
| 3 | Live pilot: $50k, 3–5 perp pairs, half limits for 2 weeks | **Gate 3:** net positive over 8 weeks; drawdown < 3%; markouts stable vs paper; reconciliation clean; loss budget untouched |
| 4 | Scale $50k → $250k → $1M, 4 weeks at each step meeting Gate 3 | |

A failed gate is information. Thresholds are never loosened to force a pass.

**Loss budget:** a cumulative loss limit for the whole experiment (default 10% of pilot
capital). If live losses reach it, the system halts and stays halted until the operator edits
the config. It is shown on the dashboard at all times.

## Repository layout

```
crates/
  mm-core       types: venues, instruments, fixed-point Px/Qty, orders, fills, events, clock, config
  mm-book       L2 order book with sequence checks, microprice, imbalance, depth (property-tested)
  mm-exchange   OKX public connector, Binance/Bybit public reference feeds (trading API: Phase 2)
  mm-storage    append-only zstd tick files (SQLite journals: Phase 2)
  mm-strategy, mm-oms, mm-risk, mm-hedger, mm-scanner, mm-analytics, mm-monitor, mm-backtest
                documented skeletons, filled in by the phase that needs them
bins/
  mm-recorder   records OKX books + trades and Binance/Bybit reference BBO + trades
  mm-engine     trading process (Phase 0: config validation and live gate only)
  mm-scan, mm-probe, mm-backtest   CLIs for Phase 1
config/         default.yaml, venues.yaml, pairs.yaml (every value explained inline)
docs/           00_SYSTEM_OVERVIEW.md …
```

## Building

```bash
cargo build --release
```

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

The toolchain is pinned in `rust-toolchain.toml`. Release builds use fat LTO, one codegen unit
and `panic = "abort"`; systemd restarts the process and startup always reconciles before quoting.

## Running the recorder

The recorder needs no API keys. On the Tokyo host:

```bash
./target/release/mm-recorder record --config config
```

It auto-selects 50 candidate USDT perpetuals (crypto only, live, not a major, not top-20 by
volume, 24 h volume $2M–$200M), maps each to its Binance and Bybit reference symbol, and writes raw
messages to `data/ticks/<venue>/<date>/<venue>-<date>T<hour>.mmt.zst`. Every 60 s it logs
message rates, sequence gaps and resyncs. To review one pair's book afterwards:

```bash
./target/release/mm-recorder stats --data data --inst ARB-USDT-SWAP
```

`stats` prints spread percentiles, depth within ±10 bps in USD, update and trade rates,
exchange-to-receive latency and data quality (gaps, parse errors, % of time the book was live).
Budget about 4.4 GB/day of disk for 50 instruments. Binance and Bybit refuse some regions
(HTTP 451/403); the recorder then records OKX only and says so in the log.

## Next step

Run the recorder for 24 hours, then review one pair's recorded book (spread, depth, update
rate) with `mm-recorder stats`. The operator wants real data before more code is written.

## Configuration and secrets

- All parameters live in `config/*.yaml`, each with a plain-English line on what it protects
  against. Override with `MM__section__key=value`. Unknown keys are refused at startup.
- Credentials live **only** in `.env` (see `.env.example`), never in config, the database or logs.
- Live orders require both `mode: live` and `MM_LIVE_CONFIRM=yes`.
- The monitor binds to loopback only; config validation refuses anything else.

## Regulatory note

The desk trades only its own capital (Dubai entity, VARA no-objection certificate for
proprietary trading). Nothing here serves third parties: no client accounts and no
token-issuer market-making services.
