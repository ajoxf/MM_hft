# OKX trading connector

Status: built and unit-tested against sample payloads shaped like the OKX v5 docs. **Not yet
run against OKX** (no keys in the build sandbox). Run it on demo first (`OKX_DEMO_MODE=true`).

Code: `crates/mm-exchange/src/okx/`

| File | Role |
|---|---|
| `auth.rs` | `Credentials` from env, HMAC-SHA256/base64 signing, REST headers, WS login frame |
| `convert.rs` | instId lookup, contracts/base ↔ lots, ticks ↔ price strings |
| `rest_private.rs` | `OkxPrivateRest`: key check, balance, positions, open orders, fees, cancel-all-after, batch cancel, `account_state`, instIdCodes |
| `ws_trade.rs` | `OkxTradeProto`: order-entry session (login, place/cancel/amend, batches, op-level rejects) |
| `ws_private.rs` | `OkxPrivateProto`: `orders` → `ExecEvent`; `positions`/`account` → shared snapshot |
| `trading.rs` | `OkxTrading::start`, `TradeHandle`, `KillHandle`, cancel-all-after refresher |

`ws.rs` gained a type parameter: `WsProtocol<E = MarketEvent>` / `WsLink<E = MarketEvent>`, so
the same reconnecting loop runs the market-data feeds (unchanged, `E` defaults) and the trading
sockets (`E = ExecEvent`).

## Credentials

Environment only: `OKX_API_KEY`, `OKX_SECRET_KEY`, `OKX_PASSPHRASE`, `OKX_DEMO_MODE`.
`OKX_DEMO_MODE` must be exactly `true`, `false`, `1` or `0`; anything else, or missing, stops
start-up (never guess demo vs live). `Credentials` has no public fields, no `Display`, and a
`Debug` that redacts everything including the mode. Errors name the variable, never its value.

At start-up `OkxTrading::start` calls `GET /api/v5/account/config` and **refuses** a key whose
`perm` contains `withdraw`, a key without `trade`, and an account in `long_short_mode` (the
engine works in signed net positions).

## Wiring (engine side)

```rust
let creds = Credentials::from_env()?;                       // AuthError → ExchangeError
let okx = OkxTrading::start(&venues.okx, OkxTradingCfg::default(), creds,
                            instruments /* Arc<HashMap<Symbol, Instrument>> */, shutdown_rx).await?;
okx.wait_ready(Duration::from_secs(15)).await?;
let (caa_task, caa_status) =
    spawn_cancel_all_after_refresher(okx.kill.clone(), 30, Duration::from_secs(5), shutdown_rx2)?;

okx.trade.send(actions)?;           // Err(SendError { actions, reason }) → mark NotSent
while let Some(ev) = okx.events.recv().await { oms.on_exec(&ev, now()); }
okx.private.watch();                // false = private feed down → pull quotes (§5.8)
okx.kill.cancel_all().await;        // REST, own client, works if the engine is wedged
okx.rest.account_state(&[InstrumentKind::Swap, InstrumentKind::Spot]).await?;  // reconcile
```

## Behaviour

* **Single source of truth.** `Accepted`, `Filled`, `Cancelled`, `Amended` come only from the
  private `orders` channel. Op responses on the trade sockets only produce `Rejected` /
  `CancelRejected` / `AmendRejected` (non-zero `sCode`, or a whole-request error) and the
  round-trip time (`TradeHealth::rtt_*`).
* **Routing.** `TradeHandle::send` sends a batch to one logged-in session, round-robin, failing
  over to the next when one is down or its queue is full. Inside a batch: cancels, then
  amends, then places; ≤ 20 per op (`batch-orders`, `batch-cancel-orders`,
  `batch-amend-orders`; single items use `order` / `cancel-order` / `amend-order`).
* **`CancelAll`** never goes to a socket: the facade spawns the REST kill path
  (`orders-pending` all pages → `cancel-batch-orders` by `ordId`, chunks of 20). It cancels
  orders on unknown instruments and orders without our clOrdId too.
* **Stale commands.** Places/amends queued longer than `max_queue_age` (500 ms) are refused as
  `NotSent` when the session gets to them. Cancels are always sent. Places/amends carry
  `expTime = now + 5 s` (OKX drops the request after it; needs the clock gate).
* **Before login / disconnect.** Commands reaching a session that is not logged in are refused
  as `NotSent` / `CancelRejected` / `AmendRejected` (code 0). On a socket drop, in-flight cancels
  and amends become `CancelRejected` / `AmendRejected` (code 0) so the OMS re-sends; in-flight
  **places get no event** (they may be live): the private feed or reconciliation settles them.
  The OMS must therefore time out `PendingNew` orders via `account_state` reconciliation.
* **Post-only that would cross.** OKX accepts it and cancels it with `cancelSource = 31`; the
  private feed turns that into `Rejected { PostOnlyCross, code: 0 }` (not counted as an error).
  An amend that would make a post-only order take is refused with `sCode 51511` →
  `AmendRejected { code: 51511 }`.
* **Fills.** `fillSz`/`sz`/`accFillSz` are contracts (SWAP) or base (SPOT) = the instrument's
  native unit, converted exactly to lots; `leaves = sz − accFillSz`. `fillFee` is flipped
  (OKX negative = charged; our `Fill.fee` positive = paid) and multiplied by `fillPx` when the
  fee currency is the base asset (spot buys). `execType` M/T → maker/taker. An off-grid
  fill value is rounded to nearest and logged at error level rather than dropped.
* **sCode → RejectReason.** 50011, 50061 → `RateLimited`; 51008 (incl. `51008_*` sub-codes) →
  `InsufficientMargin`; 51000/51001/51005/51006/51007/51016/51020/51116/51120/51121/51137/
  51138/60013 → `InvalidOrder`; everything else → `Other`. The numeric `code` is kept.
* **Backpressure.** Every channel is bounded: engine → session (`cmd_buffer`, `try_send`),
  sessions/feed → engine (`event_buffer`, send with 2 s timeout in `ws.rs`; a dropped exec
  event is counted in `FeedCounters::dropped_events` and must be treated as a reconcile
  trigger). Every REST call has the 10 s client timeout; a whole cancel-all sweep is capped at
  30 s.
* **Dead man's switch.** `spawn_cancel_all_after_refresher(kill, timeout 10–120 s, every)`
  refreshes `POST /api/v5/trade/cancel-all-after`; `CaaStatus::consecutive_failures` feeds the
  kill switch. On shutdown the switch is left armed on purpose.

## Verified against current docs

Fetched https://www.okx.com/docs-v5/en/ on 2026-12-06 and checked:

* REST signing: `timestamp + METHOD + requestPath(+query) + body`, HMAC-SHA256, base64; ISO
  ms UTC timestamp; headers `OK-ACCESS-KEY/SIGN/TIMESTAMP/PASSPHRASE`; demo header
  `x-simulated-trading: 1`.
* WS login: `op: login`, args `apiKey`, `passphrase`, `timestamp` (Unix seconds), `sign` over
  `timestamp + "GET" + "/users/self/verify"`; success `{"event":"login","code":"0"}`, failure
  `{"event":"error","code":"60009"}`.
* WS ops `order`, `batch-orders`, `cancel-order`, `batch-cancel-orders`, `amend-order`,
  `batch-amend-orders`; `id` alphanumeric ≤ 32; `expTime`; place fields `tdMode`, `clOrdId`,
  `side`, `ordType` (`post_only`, `limit`, `ioc`, `market`), `sz`, `px`, `reduceOnly`
  (boolean), `tgtCcy`; amend fields `clOrdId`, `reqId`, `newSz` (total incl. filled), `newPx`;
  response `data[].sCode/sMsg/clOrdId`, top-level `code` (`1` all failed, `2` partial,
  `60013` invalid args), `inTime`/`outTime`.
* `orders` channel fields: `state` (`live`, `partially_filled`, `filled`, `canceled`,
  `mmp_canceled`), `fillSz`, `fillPx`, `tradeId`, `fillFee` (negative = charged),
  `fillFeeCcy`, `fillTime`, `execType` (T/M), `accFillSz`, `sz`, `px`, `amendResult`
  (`-1`, `0`, `1`, `2`), `reqId`, `code`, `msg`, `cancelSource` (31 = post-only would take).
* Error codes: 50011, 50061 (rate limits), 51008 (+ `_1000`… sub-codes), 51400/51401/51402/
  51410 (cancel: order gone), 51503 (amend: order gone), 51511 (amend: post-only), 51513
  (>3 amends in flight), 51019 is **not** post-only (options net-long), 51120 is minimum
  order amount.
* REST: `account/config` (`perm` = `read_only,trade,withdraw`, `posMode`, `acctLv`);
  `account/balance` (`totalEq`, `availEq`, `details[].availEq/availBal`);
  `account/positions` (`pos` signed in net mode, `posSide`); `trade/orders-pending`
  (`after` = ordId, `limit` ≤ 100); `account/trade-fee` (`instType`, `instFamily`/`instId`,
  `feeGroup[].maker/taker/groupId`, negative = charged); `trade/cancel-all-after`
  (`timeOut` 0 or 10–120, 1 req/s, returns `triggerTime`); `trade/cancel-batch-orders`
  (≤ 20, `instId` + `ordId`/`clOrdId`, cancel ack ≠ cancelled).
* Subscriptions: `orders` (`instType`), `positions` (`instType`), `account`;
  `channel-conn-count(-error)` events; 30 s silence closes a connection; `ping`/`pong`.

## Unverified against current docs

Write these down as checks for the first demo run:

1. **`instIdCode` vs `instId` on WS orders.** The current docs list `instIdCode` (integer,
   required) for WS place/cancel/amend and no `instId`. We send `instIdCode` when
   `/api/v5/public/instruments` gives one (fetched at start with the demo header in demo, since
   codes differ between demo and live) and fall back to `instId` otherwise. Unknown whether OKX
   still accepts `instId` on WS ops. If not, an instrument without a code cannot be traded.
2. **Post-only cross at the op level.** We rely on OKX accepting the order and cancelling it
   with `cancelSource 31`. If OKX instead refuses it with an `sCode`, put that code in
   `ws_trade::SCODES_POST_ONLY_CROSS_UNVERIFIED` (currently empty). Watch the first
   crossing post-only on demo.
3. Whether `orders` pushes a separate `live` update after a successful amend (we de-duplicate
   `Accepted` either way) and whether amend results with `amendResult = 1` are followed by a
   `canceled` push in the same or a later message (we handle both).
4. `account` channel push shape (we assume the same fields as `GET account/balance`) and the
   `positions` channel sending one item per instrument with `pos = "0"` when flat.
5. Whether an `error` event for a malformed op carries our `id` (we resolve it if present).
6. `expTime` behaviour when our clock is ahead of OKX (request silently dropped vs an error
   code); the clock gate must keep the offset well under 5 s.
7. Endpoints: the docs now show REST `https://openapi.okx.com` and WS URLs **without** `:8443`
   (`wss://ws.okx.com/ws/v5/private`, demo `wss://wspap.okx.com/ws/v5/private`).
   `config/venues.yaml` still has `https://www.okx.com` and `:8443`; both are believed to
   work, but re-check and update `verified_on`.
8. Fee-currency handling for spot sells (fee in quote) and rebates (`fillFee ≥ 0`, currency
   then means rebate currency) has only been checked against the field descriptions.
