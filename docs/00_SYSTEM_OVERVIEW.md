# 00 · System Overview

MM_hft is a two-sided market-making desk in Rust that quotes under-served crypto order books on
OKX (mid-cap USDT perpetuals first), earns the bid-ask spread, keeps inventory near flat and
hedges what it cannot shed. Binance and Bybit **public** data serve only as a fair-value
reference. This document is the map; later numbered docs cover each part in depth.

Status: **Phase 0**. Built: core types, order book, configuration, OKX public connector,
Binance/Bybit reference feeds, tick recorder. Not built: anything that sends orders.

## 1. Architecture

```
                         Tokyo host (AWS ap-northeast-1), one process per role
 ┌───────────────────────────────────────────────────────────────────────────────────────┐
 │                                                                                       │
 │  I/O tasks (tokio)                         ENGINE TASK (single owner of all state;    │
 │  ─────────────────                         no locks, no allocation per tick)          │
 │  OKX public WS  ── books/trades ──┐        ┌─────────────────────────────────────┐    │
 │  (seqId chain, resync)            │        │ mm-book     L2 books, seq checks    │    │
 │                                   │        │ mm-strategy fair value · σ · regime │    │
 │  Binance pub WS ── bookTicker ────┼──────► │             Avellaneda–Stoikov      │    │
 │  Bybit pub WS   ── orderbook.50 ──┤ bounded│             quote differ            │    │
 │  (reference only, no keys)        │ mpsc   │ mm-risk     pre-trade gate ─────────┼──┐ │
 │                                   │        │ mm-oms      order states, buckets   │  │ │
 │  OKX private WS ── fills/pos ─────┘        │ mm-hedger   skew→passive→aggressive │  │ │
 │  OKX trade WS ×2 ◄── place/cancel/amend ◄──┤ mm-analytics markouts, journal      │  │ │
 │   (Phase 2)        cancels before news     └──────┬──────────────┬───────────────┘  │ │
 │                                                   │ watch 4 Hz   │ mpsc             │ │
 │  KILL SWITCH task: own connector handles,         ▼              ▼                  │ │
 │  cancel-all even if the engine is wedged    mm-monitor     mm-storage writer        │ │
 │  ◄──────────────── operator: dashboard POST / Telegram /halt ──────────────────────┘ │
 │                                             (axum, 127.0.0.1) (SQLite WAL, zstd)      │
 └───────────────────────────────────────────────────────────────────────────────────────┘

 Offline: mm-recorder ──► data/ticks/*.mmt.zst ──► mm-backtest (same parsers, same strategy,
          same OMS and risk code as live) ──► same analytics as live and paper
```

Rules the layout enforces:

- **Connectors never hold strategy logic.** They parse, normalise (contracts → lots, reference
  prices → OKX units) and hand events over bounded channels.
- **One engine task owns all trading state.** It `select!`s over market events, execution
  events, a 10 ms timer and operator commands. Disk, monitor and AI never block it.
- **The backtester runs the live code.** Recorded files hold raw venue messages, so replay
  goes through the same `okx::parse` the live engine uses.

## 2. Crates

| Crate | Responsibility | State |
|---|---|---|
| `mm-core` | Venue, Symbol, Instrument, `Px`/`Qty` fixed-point with direction-aware rounding, ClOrdId, orders, fills, events, clock, typed config | **Done** |
| `mm-book` | L2 book: snapshot/delta with sequence rules, crossed/stale detection, microprice, imbalance, depth | **Done**, property-tested |
| `mm-exchange` | OKX public REST + WS; Binance/Bybit public feeds; reconnecting WS loop | **Public data done**; trading Phase 2 |
| `mm-storage` | Hourly zstd tick files; SQLite journals | **Tick files done**; journals Phase 2 |
| `mm-scanner` | Universe filter (done), pair scoring, new-listing watcher | Phase 1 |
| `mm-strategy`, `mm-oms`, `mm-risk`, `mm-hedger`, `mm-analytics`, `mm-backtest`, `mm-monitor` | See brief §5, §7 | Skeletons |

Binaries: `mm-recorder` (done), `mm-engine` (config check and live gate only), `mm-scan`,
`mm-probe`, `mm-backtest` (Phase 1).

## 3. Numbers on the order path

Prices are `Px` (integer ticks) and sizes `Qty` (integer lots). One lot is `lotSz × ctVal ×
ctMult` base units, so the engine reasons in base units and never in contracts. Exchange strings
are parsed exactly (`Dec`) and must land on the grid (`Rounding::Exact`); model output (`f64`)
is snapped with an explicit rounding: bids `Down`, asks `Up`, sizes `Down`. A bid can never be
rounded into the spread.

## 4. Market-data integrity

| Check | Where | On failure |
|---|---|---|
| OKX `prevSeqId` must equal our last `seqId` | `mm-book` `SeqRule::PrevEquals` | Book dropped → resubscribe → fresh snapshot |
| Bybit `u` must be last + 1 (`strict_seq`) | `SeqRule::Consecutive` | Same |
| Binance `bookTicker` id must increase | feed | Older message ignored |
| Crossed book, negative size, off-grid price | `mm-book`, parser | Book dropped and resynced |
| No frame for `ws_idle_timeout_secs` | WS loop | Reconnect; all its books marked stale |
| OKX notice 64008 (upgrade) | OKX protocol | Reconnect immediately |

The OKX CRC32 checksum is **not** verified. It is defined over OKX's original price and size
strings, which the parser does not keep. Sequence chaining plus the crossed-book check guard
integrity instead. Phase 2 can add checksum verification on the tick-by-tick channel if replay
ever finds a silent divergence.

Resyncs respect OKX's per-connection subscribe budget (480/h, we use 80%). If the budget runs
out, the connection is rebuilt, which resnapshots every instrument on it.

## 5. Latency: what we control and what we don't

| Stage | Target | Owner |
|---|---|---|
| OKX event → our socket | 1–4 ms | Network (host choice) |
| Parse + book + fair value + quote decision | < 20 µs p99 | **Us** |
| Risk gate + OMS + serialise | < 10 µs p99 | **Us** |
| Socket → OKX gateway → ack | 5–15 ms typical | Network + OKX |

Our controllable part is microseconds; the rest is network and OKX's gateway, identical for
every participant on the public endpoint. This is low-latency market making on a cloud
exchange, not microsecond HFT. Hot-path optimisation (pinned threads, SPSC rings, pre-built
order JSON) comes after selection is proven (Gate 3), per the brief's anti-pattern #2.

## 6. Tick files

`data/ticks/<venue>/<YYYY-MM-DD>/<venue>-<YYYYMMDD>T<HH>.mmt.zst`: one file per venue per UTC
hour. Each file is a sequence of independent zstd frames (one every `flush_secs` or
`flush_bytes`), so a crash loses at most a few seconds and the file stays readable. Records:
`len u32 | recv_ns i64 | venue u8 | kind u8 | conn u16 | payload` (raw venue text). A reader
reports a cut-off final frame as truncated instead of treating it as a clean end.

`data/meta/<date>/` holds the instrument lists, tickers and the recorder's selection, saved at
start-up, so offline tools parse old data with the instrument grids that applied at the time.

Measured in a build-sandbox run (5 OKX perps, `books` + `trades`): about 1 KB/s per instrument
compressed, so 50 instruments is about 4.4 GB/day and about 60 GB for the 2 weeks Gate 1 needs.

## 7. Decisions that differ from the brief (and why)

| Brief | Built | Reason |
|---|---|---|
| ClOrdId `"{strategy}-{pair}-{epoch_ms}-{seq}"` | Same fields, fixed-width base-36, no separators (`mm01` + `00a` + 9 + 6 chars) | OKX `clOrdId` allows only alphanumerics, max 32 |
| Universe: USDT perps by volume | Also requires OKX `instCategory = 1` (crypto) | OKX now lists tokenised stocks (category 3) and commodities (4) as USDT perps; they topped the first auto-selection. They follow their underlying's market hours and news, and Binance/Bybit have no reference for them |
| `rustls` webpki roots | Native OS roots | Uses the host's CA store (`ca-certificates`); also needed behind an inspecting proxy |
| — | `MM_WS_PROXY` (opt-in HTTPS CONNECT for WebSockets) | Lets the recorder run from a sandbox with an egress proxy. Never set it in production; a warning is logged when used |
| `Connector` trait now | Declared with the order path in Phase 2 | No placeholder code on the order path |

## 8. Operational notes

- **Geo-blocking:** Binance (HTTP 451) and Bybit (HTTP 403) refuse some regions, including the
  US cloud region the build sandbox ran in. The recorder then disables that reference for the
  run and keeps recording OKX. A Tokyo host should be accepted; check that the start-up log
  shows `Binance reference mapping mapped=…`.
- **Ports:** OKX documents `wss://ws.okx.com:8443`; port 443 also accepts WebSocket upgrades.
  Keep 8443 in production unless a network path only allows 443.
- **Clock:** the recorder logs its offset to OKX at start-up and warns above
  `risk.warn_clock_offset_ms`. Run chrony on the Amazon Time Sync Service.
- **Fees:** `config/venues.yaml` holds the operator's VIP 4 rates from the brief. Fees depend on
  the account's OKX entity and fee group; the engine reads the account's real rates from the API
  at start-up (Phase 2) and alerts if they differ.
