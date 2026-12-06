# 09 · Trading Monitor: plan additions

Brief §7 is the full specification for the monitor (Dashboard, Analysis, Settings, Order Tests).
This file records panels the operator added after the brief. The full monitor documentation
replaces this file when the monitor is built (Phase 2a).

## Fee Tier panel (Dashboard, docked under Account Summary)

**Purpose:** show where the account stands on OKX's VIP fee ladder, how far the next tier is,
and what it would be worth. The panel is information only and never changes quoting. Every pair
must stay profitable at the fees we actually pay; a better tier is upside (brief §3.1,
anti-pattern #3).

### Grid

One row per product (Futures now; Spot once spot quoting starts):

| Column | Source | Example |
|---|---|---|
| Product | — | `SWAP` |
| Current tier | OKX API (account fee-rate endpoint, verified in Phase 2) | `VIP 4` |
| Maker / taker now | OKX API, per fee group | `0.80 / 2.70 bps` |
| 30-day volume | Our fill journal, rolling 30 days, USD | `$212.4M` |
| Next tier | `venues.yaml` tier table | `VIP 5` |
| Volume needed | Next tier threshold − 30-day volume | `$375.6M` |
| Progress | Bar plus percentage, label always shown | `36.1%` |
| Pace | 7-day average daily volume | `$9.8M/day` |
| Days to next tier at pace | Volume needed ÷ pace; `—` if pace ≤ 0 | `38 d` |
| Next-tier saving | (maker now − maker next) × 30-day maker volume + same for taker | `+$6,372 / 30 d` |
| Assets route | Next tier's asset threshold vs equity on OKX | `$20.4M vs $48k` |
| Status | See below | `OK` |

### Status rules

| Status | Condition | Why it matters |
|---|---|---|
| OK | 30-day volume ≥ 110% of the current tier's floor | — |
| WARN `TIER AT RISK` | 30-day volume < 110% of the current tier's floor | A downgrade raises maker fees, so every quote's minimum half-spread widens; Telegram alert |
| HALT-style red `FEE MISMATCH` | API fee rate ≠ the rate the quoter is using | The cost model is wrong; the quoter must always use the API rate. Telegram alert |

Colours follow §7.0, and every status also carries its word (`OK`, `TIER AT RISK`,
`FEE MISMATCH`).

### Data and config needed

- `venues.yaml` gets the tier table as structured data instead of today's comments: per
  product, tier name, asset threshold, 30-day volume threshold, maker/taker, and the currency the
  thresholds are quoted in (`AED` on okx.com/en-ae) with the AED→USD rate used.
- Each fill journal row already carries notional and liquidity (maker/taker), so 30-day volume
  is a query, not a new data stream.
- The OKX fee rate is refreshed at start-up and every hour (OKX re-evaluates tiers daily).

### Analysis page

The Performance Summary gains two rows: **fees paid at actual tier** and **fees at next tier
(what-if)**, so the value of a tier upgrade can be weighed against the adverse selection that
chasing extra volume would add.
