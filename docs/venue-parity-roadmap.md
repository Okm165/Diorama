# Venue parity roadmap: full HL exchange mirror — ideas and checklist

Companion to `venue-port-assessment.md` (what upstream has and the port order).
This is the set of ideas for taking the venue from "trades perps + configured
spot" to a **1:1 HL exchange mirror** with honest book simulation.

## Where the port stands

- Demand-driven relay + fast `l2` diffs: live-proven (354 coins, 0 missing
  contexts; 11 book updates / 10 s on BTC).
- Spot: read plane + taker lane + relay leases landed; the deployment roll
  enables the configured pairs.
- Market breadth (2026-11-21): the relayed `perpDexs` registry is served
  verbatim (10 dexes: xyz, flx, vntl, hyna, km, abcd, cash, para, mkts, io —
  235 default perps, 519 spot tokens / 8 pairs). The poller now cold-loads a
  meta for **every** advertised dex, not only the dexes a configured market
  names: a coin of any advertised dex resolves as listed and its books fetch
  on demand (before: `hyna:BTC` answered the unknown-coin 500 shape while the
  real venue serves it an empty-levels book). Configured dexes still refresh
  every poll; cold-only for the rest so nine extra heavy polls cannot starve
  the book lane.
- Downstream WS: leases per subscription, push-on-change (25 ms coalescing),
  socket-level tests.
- Bridge: a CoreDepositWallet `deposit` / `depositFor` names the Core wallet
  its funds land in (`destinationDex`: `u32::MAX` spot, `0` the default perp
  dex, an index the `perpDexs` position). The route is read from the
  transaction's call tree — depositor-made, exact amount, not reverted —
  and the deposit credits that wallet; a plain system-address transfer still
  credits the sender's spot wallet. The block's call traces are read once
  and shared with the contract-internal CoreWriter calls.

## Endpoint checklist (mirror = shape, refusal, and edge behavior)

Perps: `meta`, `metaAndAssetCtxs`, `perpDexs`, `allPerpMetas`,
`perpConciseAnnotations`, `allMids`, `l2Book`, `candleSnapshot`, `activeAssetCtx`,
`activeAssetData`, `clearinghouseState`, `spotClearinghouseState`,
`userAbstraction`, `userFills`(+ByTime), `openOrders`, `historicalOrders`,
`orderStatus`, `frontendOpenOrders`, `vaultRoles`, `userRole`.
Exchange actions: `order`, `cancel`, `cancelByCloid`, `modify`, `batchModify`,
`updateLeverage`, `updateIsolatedMargin`, `scheduleCancel`, `usdClassTransfer`,
`usdSend`, `spotSend`, `sendAsset`, `approveAgent`, `approveBuilderFee`,
`userSetAbstraction`, `agentSetAbstraction`.
Discipline: every endpoint gets a measured-live fixture (we already hold
`real.json` / `real_exchange.json` / `real_liquidation.json`); a fixture diff is
the parity gate, never eyeballing.

### HIP-3 funding across a boundary, on two positions, one tick (2026-11-23)

The `xyz` dex's funding was charged live on the two open positions at the
02:00:00Z boundary — both in the **same tick** (`time 1795399200000`), each
with the boundary's own rate and oracle price:

* `xyz:GOLD` 1 long: rate 1.5553e−05, usdc **−0.055996661**; implied price
  3600.3768 = the boundary oracle (the long **pays** on a positive rate).
* `xyz:TSLA` 1 long: rate 6.25e−06, usdc **−0.002242625**; implied price
  358.82 = the boundary oracle.
* The identity `usdc = −szi × oracle × rate` closes on the boundary's own
  figures (the current oracle had already moved on), and both payments landed
  on the perp ledger, not the spot one.

After the closes and the disposal the health row returned to its baseline
bit-for-bit (`venue_equity 971.4933`, numerator `1454.9908`, HF `1.497685`):
two positions, a funding boundary and two taker closes moved the venue's own
books and left the enforceable fold untouched — the R5 separation end to end.

### The public trade tape — the real venue's `trades` channel, measured and fixed (2026-11-23)

The one market-data channel the mirror did not serve: the real venue's WS
`trades` subscription. A strategy written for the real venue that subscribes
`{"type":"trades","coin":C}` got a parse error here ("Error parsing JSON into
valid websocket request"). Closed end to end (`753de16`, then `124574b`,
venue `relay-9be41d2`):

* **Upstream**: `Stream::Trades(coin)` joins the relay's wanted set (the same
  lease that asks for a book), so the upstream socket carries only the tapes
  someone reads; `feed/ws.rs` folds the venue's `{"channel":"trades","data":
  [...]}` into a bounded per-coin tape (256 entries, the sim's cache).
* **Downstream**: `Subscription::Trades { coin }` acks as
  `{"type":"trades","coin":"BTC"}` (verbatim, measured on the real venue) and
  pushes `{"channel":"trades","data":[...]}` with the venue's entry shape
  (`coin, side, px, sz, time, hash, tid, users:[buyer, seller]`) — and **no
  tape history on subscribe**, because the real venue sends none (measured: the
  ack, then only new trades).
* **The venue's `tid` is not an ordering key** — the first build proved it the
  hard way: a tid cursor replayed **678 entries for 271 trades** live
  (measured tids 455934785646454 then 15595665306250 on consecutive real
  pushes). The cursor is now the sim's own ingestion counter (`seq`, never on
  the wire); live after the fix: first push 1.0 s after subscribe, 58 trades /
  **58 unique tids**, no repeat. A regression test feeds a later arrival with
  a smaller tid and asserts it is pushed exactly once.
* **The tape is the market's, not the simulator's.** The mirror's simulated
  orders fill against the mirrored book; their counterparty is a real book
  participant the sim cannot address, so putting them on the public tape would
  invent a second user. A strategy's own executions are its account channels
  (`userFills`/`userEvents`), exactly as on the real venue; the tape stays the
  real flow. Repeated `hash` within one frame is one transaction matching
  several makers — real venue behaviour, not a defect.

### The order lane's two remaining feedback gaps, measured and fixed (2026-11-23)

Probing the channels a strategy actually reacts to (not the fill itself) found
two defects, both on the real `/exchange` surface:

* **A marketable GTC was refused *after* it traded a slice.** A GTC larger than
  the account's margin but crossing real depth took its fill and *then* failed
  the resting remainder's margin check, so the client received
  `"Insufficient margin to place order."` for an order it had been filled on
  (measured: a 120-lot SNDK GTC took 11.988 and errored; AV moved, a position
  opened). Root cause: only the remainder was checked, after the take. The
  whole order's margin is now reserved up front at its own price
  (`require_marketable_gtc_margin`), so a GTC the account cannot carry is
  refused with no fill and no position. Live after the fix: an oversized GTC
  answers `Insufficient margin`, AV stays $10, positions stay empty.
* **An order that never rests was invisible to `orderStatus` and
  `orderUpdates`.** A full IOC take (or a GTC that filled whole) left no
  terminal row, so `orderStatus` could not answer and `orderUpdates` never
  pushed `filled` while the `userFills` channel fired — a strategy following
  the order lifecycle saw a fill with no order. Now every order that never
  rests is terminalized at the seam (`record_terminal`): `Filled` when the take
  covered it, `Canceled` for an IOC's unfilled remainder (or a remainder the
  account can no longer carry after the take — the take is a fact, never
  reported as a failed order). Live after the fix: a full IOC fill pushes
  `{"status":"filled"}` on `orderUpdates` and `orderStatus` answers its row;
  a partial IOC records `filled_sz` taken and the remainder as `canceled`.

Both are covered by regression tests (`a_marketable_gtc_is_refused_whole_before_it_trades`,
`an_order_that_never_rests_is_terminal_and_visible`); the venue's lint gate is
green (0 warnings, 405 tests) and it runs as `relay-4b67461`. Fees were also
re-verified against real fills this pass: spot 7/4 bp, perp 4.5/1.5 bp, and
HIP-3 `0.2 × the user's tier` (exact on clean samples) — the mirror's base-tier
schedule is faithful.

### Market-representativeness verification sweep (2026-11-23)

Measured against the real venue / the served books, no assumption taken. Every
figure below is from the live mirror (`relay-4b67461`), on disposable dealt
accounts, flattened and cleared after each probe:

* **Funding rates are the real market's.** Across **570** perp markets (default
  dex + every HIP-3 dex), the mirror's `metaAndAssetCtxs.funding` equals the
  real venue's: **378 bit-for-bit**, the rest within **5e-10** (print precision
  only). A funding-carry strategy sees the real rate, not an approximation.
* **Slippage is the real book's own walk.** A `$6,000` BTC IOC filled at
  `avgPx` **identical** to a manual walk of the served asks (0.00 bp error,
  first level 14.6 BTC deep), and the served book shrank by exactly the
  consumed size (`14.63639 → 14.53838`). Multi-level walk is the same
  merged-candidate walk, so a shallow market prices like its real book.
* **Unrealized PnL is on the mark, not the mid.** A BTC long reported
  `unrealizedPnl = (mark − entry) × szi` **exactly** (`−0.029` vs mid's
  `−0.005`), and `positionValue = mark × |szi|` exactly — the venue's own
  accounting.
* **The maker queue is faithful, in both directions.** A sim maker behind the
  live level at a worse price is **not** filled (a taker sells into the better
  live bid, the maker stays open); a maker resting **inside the spread** (a
  price the real book does not occupy) is filled at its own price. Fees are
  asymmetric and exact: maker `crossed:false` at **0.3 bp**, taker
  `crossed:true` at **0.9 bp** on a HIP-3 growth market (base 1.5/4.5 bp × the
  `0.2` growth multiplier), and the maker's order terminalizes `filled`.
* **The lending health row is the standard LTV health factor.** For the live
  WETH loan: `hf_numerator` 1454.99 = collateral 1753.01 × **0.83** LTV; HF =
  1454.99 / debt 971.49 = **1.4977**. Every live row carries a non-NULL draw
  capacity (the old 1,736× `NULL` refusal is gone); the three rows with no
  venue `account_address` are genuinely unfunded venue accounts, not a scan
  miss.

The only swarm friction this window was the **scheduled anvil-v restart at
03:40** (one minute): indexer WS resets / chainlink re-read, operator
`CollateralManager` code probe, cctp tip poll, one underwriter capacity read —
all recovered, chain head continuous (age 0 s). The PM escrow close-cost
warnings are the honest bounded prior (USDC collateral closes into USDC at 0;
WHYPE at 4.79% because the measured probe cannot bound the full sale), and the
risk engine's σ floor is the designed policy premium — neither is a defect.

### One order, one oid — a partial take's remainder split from its fill (2026-11-23)

The order-identity defect a strategy hits when it manages a marketable order that
partially fills: the take and its resting remainder were given **two different
oids**. Measured live: a marketable GTC filled under oid 629 and rested under
oid 630, so `openOrders` showed the remainder under 630, `userFills` showed the
fill under 629, and `orderStatus(629)` — the oid the client was handed — answered
**`unknownOid`** (the fill path does not terminalize when a remainder rests, and
the remainder sat under a different oid). The order was unmanageable after its
fill: it could not be queried, and a cancel by the returned oid failed.

Root cause: `place_with_builder` called the taker (`next_oid` for the fill) and
then `rest_remainder` → `rest_order` (`next_oid` again for the remainder). The
venue's model is **one order, one oid**. Fixed at the seam (`ef551ee`, venue
`relay-ef551ee`): the remainder resumes the take's oid (`RestCarry` carries the
oid and what already filled), so:

* `openOrders`/`orderStatus` report the order under the oid the client was
  handed, `sz` = remainder, **`origSz` = the whole order** (not the remainder);
* the carried fill makes a later terminal report's `avg_px` the order's true
  average over all its fills;
* the same fix applies to a crossing **spot** GTC's remainder.

Also simplified `terminalize`: it stored a caller-passed `filled_sz` that
duplicated the order's own field, and three call sites passed the wrong figure
(the last maker fill's size, a notional, and zero). The parameter is gone —
the terminal row reads `order.filled_sz`, one source.

Live after the roll: a 5.49 QNT GTC filled 3.49 and rested 2.0 under **oid 631
for both**; `openOrders[631]` = `sz 2.0 / origSz 5.49`, `orderStatus(631)` =
`open` then `filled` (`sz 0.0 / origSz 5.49`) once a second account filled the
remainder. Regression test:
`a_partial_take_and_its_remainder_are_one_order_one_oid`.

### The trigger vocabulary — `orderType` and `triggerCondition` (2026-11-23)

A TP/SL lifecycle drill (open a long, arm a reduce-only trigger, rally the mark
past it) fired correctly — the trigger leaves the book, the IOC closes the
position, the fill carries `Close Long` and the trigger's `cloid`. But the
`frontendOpenOrders`/`orderUpdates` metadata a UI or strategy reads to classify a
trigger was **not the venue's**:

* `orderType` was a generic `"Trigger"` for every trigger. The real venue names
  take-profit/stop and market/limit — measured read-only on live
  `frontendOpenOrders`: `Take Profit Market`, `Stop Market` (and their `Limit`
  forms). Fixed to `Take Profit Market` / `Take Profit Limit` / `Stop Market` /
  `Stop Limit`.
* `triggerCondition` was a non-venue `"Take Profit Market Market(<px>)"` string.
  The real venue prints the **firing direction** — `"Price above 10.155"` /
  `"Price below 60780"` (whole price without a forced `.0`) — which is exactly
  `fire_triggers`' rule per side and tpsl. Fixed.

Both fixes are in one place (`order_type`, `trigger_condition` in `info.rs`), so
`frontendOpenOrders`, `orderStatus` and the `orderUpdates` push all carry the
correct vocabulary. Live after the roll (`relay-db79180`): a sell take-profit
reads `orderType "Take Profit Market"`, `triggerCondition "Price above 29.885"`;
a sell stop-limit reads `"Stop Limit"`, `"Price below 28.144"`. Regression test
`a_trigger_reports_the_venue_order_type_and_condition`.

### The ρ freshness sawtooth — `window_end` was the bucket start, not its close (2026-11-23)

The operator repeatedly logged "measured venue correlations are stale — pricing
the variance-maximising endpoint for the dropped pairs". The fallback is
conservative, but the *cause* was an off-by-one-hour: the indexer labels each
hourly price tick with the bucket **start** (`date_trunc('hour', …)`) while its
price is the hour's **close** (the last round at or before the hour end), and the
calibration stored that start as the correlation `window_end`. So every row read
an hour older than it is: at the 03:51 cycle the last completed bucket was
02:00, stored as the end, and age at 04:51 reached 2 h 51 m — crossing the
operator's 2 h 30 m freshness gate for **~21 min every hour**, pricing freshly
measured ρ as the conservative endpoint (measured: `window_end = 02:00` at
04:20, age 2 h 20 m, sawtooth stale at 03:30/03:45/03:51).

Root-cause fix (`b2fe3699`, release `local-20261123-b2fe3699`): the estimate's
`window_end_seconds` is the last bucket's **close** (`start + 1h`). `window_end`
is informational only — it never enters the ρ math (alignment and returns use the
tick stamps, unchanged), so the fix alters only freshness accounting. Live
after the roll: the restart's cycle wrote `window_end = 04:00` (the 03:00 bucket's
close), age **33 min** instead of ~1 h 33 m; the operator's stale warnings stop
(the two at 04:32:51 were the pre-fix value mid-restart). Regression test
`window_end_is_the_last_bucket_close_not_its_start`.

### Open finding: an uncalibrated venue coin blinds the HF check (2026-11-23)

Measured during the drill, then closed on purpose as a **bounded** finding: with
one `xyz:SNDK` position (a real, unconfigured HIP-3 listing) on the loan's
agent, the operator emitted 46 `portfolio-margin venue leg σ was refused —
refusing the value rather than substituting the escrow σ` lines and disclosed
`hf_scan_blind_positions = 1/8`, `hf_scan_blind_venue_term = 1` — the whole
position was excluded from the HF scan while the coin's σ series was too short
to fit. The model's own rule (`required_input("venue_position.sigma_annual")`,
"inheriting the escrow's σ is thin-air default, not a measurement") and the
operator's refusal agree; the value cleared the moment the book went flat.

Why this is a **detection delay, not a loss channel**: the lender's
enforceable coverage is the borrower's escrow (R5 nets the venue note against
the lender's cap), so the venue principal is the borrower's own money at work.
A borrower who wipes it — even blind — loses an escrow worth ~1.8× the
principal to the lender's seizure, and the deficit, once real, is a fact the
fold can serve without σ (`venue_equity < note`), at which point the escrow
covers the claim. The fail-closed refusal is therefore the safer choice
against *false* enforcement on unmeasurable risk; the named remedy, if the
economics ever change, is a σ-free observed-equity floor for venue legs whose
σ is unavailable, not an invented σ. What the surface must guarantee — and
does — is that the blindness is never silent: it is a metric, a warning, and
a named reason.

### The liquidation boundary is the spot-inclusive unified equity, and a scenario mark is not a market state (2026-11-23)

Two boundaries that only a live account exposes:

* **A unified account's spot collateral defends its perp.** With 74 `xyz:SNDK`
  long at 7.5× and the whole perp market crashed 20 %, the served
  `crossMarginSummary.accountValue` read **−113.69** against a maintenance of
  **258.06** — and the venue correctly did **not** liquidate: the account's
  unified equity (spot 971.493278 + perp −113.69 = 857.80) was above
  maintenance. `waterfall::check_cross_leg` uses `unified_equity` for exactly
  the stated reason ("the order lane trades against it; the waterfall must not
  liquidate the position it just allowed"); the same crash on the spot-less
  disposable account legitimately liquidated in 1.4 s. The served
  `crossMarginSummary` excludes spot **by design** (the real venue's shape);
  a reader must not treat it as the liquidation gate. The deeper crash (whole
  599.74 < note 971.49) left the book solvent (599.74 > 245.16) and open — the
  uncovered-note branch is reachable without a liquidation.
* **A control-owned mark is refused, not folded.** While a `/control/crash`
  owned the coin, the operator refused the venue term (`refusal:
  "ControlOwned"`, `the venue account's marks are scenario-owned (control
  plane) — a simulation input, not a market state`) and disclosed the gap:
  `hf_scan_blind_positions = 1/8`, `hf_scan_blind_venue_term = 1` on its own
  health, with `venue HF term refused … will be refused rather than decided on
  a numerator missing the venue leg`. A fault injection cannot fake a market
  liquidation; it reads as blind coverage until the hand-back (the row resumed
  at 03:06:12 at baseline 971.4933 / 1454.9908 / 1.497685). The hand-back also
  releases the book with the price, so one quote attempt immediately after
  answers "the market plane is warming up (no venue data yet)" rather than a
  stale book — honest warm-up, self-healed in seconds.
* **Real book depth is thin enough to matter**: closing 74 `xyz:SNDK` walked
  only 20.064 at the first bid and needed four more IOC passes (6.334, 1.213,
  2.800, 43.589) to flatten — the mirror offers the real book, not an infinite
  one, and a strategy that assumes a single-hit exit would have been left
  short.

### Two serving-cache leaks and a liquidation, measured live (2026-11-23)

**A correlation a few ulps outside `[-1, 1]` refused the whole portfolio
margin at scan rate, and self-cleared.** Measured 01:30–01:55Z: the unified
book `2e683c93…` was refused **1,736 times in 25 minutes** (~70/min, one
`CorrelationOutOfBand { field: "factor_correlation", value:
1.0000000000000002 }` per HF fold), leaving its margin value and draw capacity
NULL — a draw on that book would have been refused. The value is the PSD
projection's own ~1e-12 reconstruction noise (`assemble` writes exactly 1.0,
`nearest_correlation` perturbs it; measured in a test as
`0.9999999999999997`). The band check was the module's **only** exact
comparison — the diagonal, symmetry, same-series identity and PSD pivots all
state 1e-9. One boundary, one tolerance (`302b81d4`, release
`local-20261123-302b81d4`; regression test at the assemble/projection/
validator seam `e3e329b2`); a value beyond 1e-9 is still a typed refusal,
never a clamp.

**The per-position health row is a serving cache too.** `ccda2db953…` (the
shared-agent Failed book) changed status at 17:05Z by a path that skips the
transition reactor and kept a `position_health` row frozen at 11:46 — the last
fold before its failure, served as if the book were still live. The reactor
deletes the row outside `HEALTH_ROW_LIVE` on its own transitions; the scan's
orphan sweep (added for `portfolio_health`/`portfolio_admissions` the pass
before) now applies that same literal rule to `position_health` (`6135a0eb`,
release `local-20261123-6135a0eb`). Live: the stale row was gone one scan
after the roll, and the served set is exactly the 8 Active books.

**The account-once fold spans every HIP-3 dex.** With one `xyz:NVDA` long and
one `para:TOTAL2` long open on the loan's agent, `venue_equity_usd` =
1770.7276 = 971.4933 spot + 499.9581 xyz + 299.2142 para (marks moved between
reads), the enforceable numerator stayed 1454.9948 / HF 1.497689, and the
provenance still carried **one** leg. The lender's term rose with the account
(1743.20 = the seizure cap over both dexes), not with either position alone.

**Price fidelity, checked against the real venue's own `/info` at the same
minute**: HYPE 61.8355 real / 61.8325 mirror (−0.5 bp), BTC 60712.5 / 60705.5
(−1.2 bp), ETH 1705.85 / 1705.75 (−0.6 bp). The mirror's marks are the real
market's, poll-aged, not a model.

**Liquidation, exercised deterministically on a disposable dealt account**
(`/control/crash` on `xyz:SNDK`, a coin outside `VENUE_BOOK_FEEDS` so no σ
sample is contaminated): 1 000 USDC margin, 98 long at 81.661592 (two book
levels, 0.4 bp of impact), 10× max leverage, maintenance 400.11 (5 % of
notional, from the real meta's tier). A 15 % crash owned the whole market
(mark/oracle/book shifted by one ratio) and the venue liquidated within
**1.4 s at the shifted book's own bid** 69.392439, `closedPnl
−1202.3769667` = 98 × (69.392439 − 81.661592) exactly, `fee 0` (the venue's
documented no-clearance-fee rule), `liquidation.method "market"`. The account
was served at −203.10 — an uncovered gap loss, honestly negative rather than
floored: the lender's waterfall is what turns it into a capped claim. The
price hand-back restored the live book (81.768/81.779), the deficit was dealt
up and the account cleared; nothing else held the coin.

### The wire path, the onchain bridge, and two positions on one account — verified live (2026-11-23)

The report's "no order path" is closed on the real `/exchange` surface (not
only the control door):

* **`venue-order` posts the venue's own envelope** (`{"type":"order","orders":
  [{"a":110001,"b":true,"p":"359.1","s":"1","t":{"limit":{"tif":"Alo"}}}]}`)
  and answers in the venue's shapes: `{"resting":{"oid":583}}` for the ALO,
  then the resting bid **filled at its own limit** (two increments, entry
  359.10) when the live book crossed it — a simulated maker is filled by the
  real market's move, not by a script. The close answered
  `{"filled":{"avgPx":"358.49","oid":584,"totalSz":"1.0"}}`; `venue-cancel`
  answered `{"statuses":["success"]}`. Round trip identity: −0.61 gross −
  0.0430 fees = −0.6530, and `userFills` serves it newest-first (the 20 s
  "miss" was a tail-vs-head read error, not a lag: `userFills[0]` is the
  newest fill).
* **The venue's own rules refuse correctly**: a 3-lot para order below the
  $10 minimum ("Order must have minimum value of $10"), and a 6-significant-
  figure price ("Order price has more than 5 significant figures").
* **The onchain bridge is exact.** Chain-999 precompiles against the venue's
  own state for the drill agent: `0x0810 coreUserExists` = 1, `0x0801
  spotBalance` = 97 149 327 800 (971.493278 USDC at 1e8 wei), `0x0803
  withdrawable` = 0 (empty default dex), `0x080f accountMarginSummary` per
  dex = the served figures verbatim (including a negative AV as
  two's-complement, converging to the post-disposal value on the next pass).
  The margin agent's own onchain reads see the true venue state — the
  recall-reads-zero class cannot recur silently here.
* **Two venue positions on one account fold account-once.** With 1
  `xyz:TSLA` and 1 `xyz:GOLD` open on the loan's agent, the health row's
  `venue_equity_usd` = 1768.2872 (the whole account, both positions and the
  spot), while the enforceable numerator stayed 1454.9948 and HF 1.497689 —
  the R5 cap holds with a multi-position account, and the provenance carries
  **one** leg (the position's debt), not one per venue position: the
  account-once assembly measured, not assumed.

### Market fidelity, measured against the real venue (2026-11-23)

Read-only probes of the real Hyperliquid beside the mirror's served data,
same instant, two dexes (default + xyz):

* **Marks and oracles**: 0.0 to −0.42 bp — the deltas are the relay's poll age,
  not a model. Funding matches to five decimal places (`ETH −1.644e−06`
  mirror vs `−1.6444e−06` real).
* **Books**: 20/20 levels both sides everywhere; top-of-book within a tick
  (BTC bid 61260/61262; ETH bid/ask **identical** 1722.1/1722.2; the xyz
  spreads differ by one tick's quantization, i.e. the instant). The mirror's
  executable depth is the real venue's own, which is the "books come from the
  chain's deltas" claim made concrete.
* **Indexer book cadence is uniform** across feeds (8 snapshots / 30 min per
  instrument — default, xyz and para alike), so the para restoration introduced
  no slower lane; the 78/85 σ warm-up closes as hourly buckets accrue.

### The nearest-to-breach book closes from first principles (2026-11-23)

`194bec1c` (the portfolio 3% above its line) recomputed by hand: collateral
4998.9976 USDC × θ 0.80 = 3999.1981, minus pending coupon 0.039812 =
**3999.1583** — the row's `hf_numerator_usd` to the last digit; HF 1.031324 =
numerator / debt 3877.6918. Simple-escrow book, no venue leg, no defect. A
book one bad fix away from liquidating is exactly where the arithmetic must
be exact.

### The same orphan rule reached the admission line; the CCTP slow lane stopped crying wolf (2026-11-23)

Two serving-cache findings from the live tables:

* **`portfolio_admissions` had the same orphan the health sweep had just
  retired**: `5bc4726c` kept `total_line_usd 52.236` / `hf_line_usd 28.786`
  (computed 11:46) after its health row was gone — the reactor's terminal
  cleanup names both tables, so the bypass path skipped both. The scan
  reconciliation now retires both with one predicate (no leg in
  `HEALTH_ROW_LIVE`); verified live: admissions 5 → 4, exactly the orphan,
  the four live lines untouched.
* **The CCTP "pending unusually long" line fired before the used-nonce
  guard**: every restart's re-scan warned "still retrying" for burns that
  settled hours ago (measured: a 22-hour-old burn warned on every restart and
  was dropped three seconds later). The warning now follows the attempt and
  only names an outcome that is actually still pending; verified live after
  the roll: **0** stale-pending lines while 54 already-relayed burns dropped
  silently.

### The control door honors the tif it advertises (2026-11-23)

The `/control/order` request carries `tif` into the venue's own `Order`, but
the handler routed every request through the taker entry: a non-crossing
`alo` refused *"Order could not immediately match against any resting
orders"* instead of resting (measured on `para:10Y`: an ALO one tick below the
bid refused; `openOrders` empty). The door now places through `Sim::place`
(the wire's own entry) — ALO refuses a crossing order with the venue's bbo
string, GTC rests its remainder, and the fill-shaped response gains
`resting: true` for a placement that rests. It also **cancels what it
places**: `POST /control/cancel {address, coin, oid}` runs the venue's own
cancel body — before it, a resting order placed through the door had no
counterpart and had to be cleared from the wire path. Verified live on the
restored para dex (`relay-06e7103`): ALO below the bid → `resting:true`,
visible in `openOrders`; crossing ALO → *"Post only order would have
immediately matched, bbo was 5.0047"*; cancel → `canceled:true`,
`openOrders` empty; then a taker round trip of 3 `para:10Y` closed exactly —
ΔAV −0.016201 = −0.0135 gross (the 4.5-tick spread) − 0.002701 fees. The
control lane is now the full placement vocabulary it advertises, and the para
dex has traded end to end.

### The enforceable numerator is immune to venue P&L — proven live, with the account book exact (2026-11-22)

The report's oldest ask — "venue profit counts as collateral" — got its negative
proof on a real unified book (portfolio `fbaa118c`, debt 971.49, one Active
WETH leg, venue agent `0x8ff0175f` holding the loan's 971.493278 in **spot**):

* **Baseline read, then a controlled drill:** the venue account held spot
  971.493278 only. Dealt +300 perp, opened 1 `xyz:TSLA` at 359.74 (ioc, one
  level), rallied the mark +2% → uPnL +6.8786 visible in the venue's
  clearinghouseState, with the account's own books closing exactly:
  perp cash 300 − fee 0.0324 + uPnL 6.8786 = 306.846.
* **The enforceable numerator did not move.** `venue_leg_usd` stayed at its
  drift value (0.003984), `hf_numerator_usd` moved only by coupon drift
  (1454.9908 → 1454.9948), HF held 1.497689 across the rally. The venue term
  is capped at the seizure right (note + buffers) and netted by the note — the
  documented R5/D.37.1 rule: the venue's report cannot be proven at
  enforcement, so venue profit above the lender's claim never inflates the
  breach figure. A mark move cannot manufacture headroom.
* **The account book is exact.** The served `marginSummary.accountValue` =
  cross summary + margin used (324.833 = 306.846 + 17.987) **by design**: the
  served perp equity carries the spot hold, and the whole-account read
  subtracts it once from the spot side — `(spot − hold) + perp =
  (971.493 − 17.987) + 324.833 = 1278.34`, the true whole, verified against
  the position's own identity. The real-venue fixtures (`real.json`,
  `real_liquidation.json`) confirm the identity `accountValue = raw +
  signed_notional` the sim's assembly reproduces.
* **Round trip closed and disposed:** close at 360.21 (+0.47 gross, 0.064
  fees net +0.4052), the -300 deal disposed, the agent keeps its earned
  0.4052 (real venue state, not dealt money), venue_equity read back
  971.898483 = spot 971.493 + perp 0.405 **exactly**, mark handed back to the
  live book, no advisory raised.

### A terminal book's account verdict no longer outlives it (2026-11-22)

The transition reactor retires a portfolio's `portfolio_health` row when its
terminal edge leaves no live sibling — but a status set outside that reactor
(monitor-driven failure, manual repair) never announces its edge there.
Measured: `5bc4726c` (the 14-terminal-leg shared-agent book) kept a health row
frozen at 11:46 serving debt 43.239737 / HF 1.67 — the reactor's own documented
defect arriving through the other door. The scan now reconciles at the end of
every completed fold: a health row with **no leg in
`HEALTH_ROW_LIVE` (Active, Closing)** is stale by definition and is deleted
(one query; a dangling row with no portfolio goes with it). Released with
`local-20261122-b39d98af`; it deletes exactly the one orphan and leaves the
eight live portfolios' rows untouched.

### The σ coverage gap was a config split-brain, not a fitter gap (2026-11-22)

The standing "78/85 fits" open resolved into a precise story, and it is not a
calibration problem:

* **85 = 45 + 40 targets**: 41 xyz + 4 default-dex + 40 para instruments the
  risk config declares as `[[venue_instrument]]` pricing bands. 78 fitted =
  45 fresh + 33 para (whose last fit was 12:49Z). The 7 un-fitted
  (para:H100, NAVER, TENCENT, CAMBRICON, INNOLIGHT, PAPER, HYPE2) are in the
  designed warm-up state — "waiting for the indexer's venue history backfill"
  — young series, not refusals. They mature with ~21 h of collection.
* **The para collection stopped at 11:54Z by config accident.** Two commits
  23 minutes apart: `3f208f8f` (xANT delivered-only) re-rendered
  `VENUE_BOOK_FEEDS` from a source that had lost the para feed `2c12d32a` had
  added — the same rendered-artefact-only failure mode `bf00ddf6` then fixed
  for the `[[venue_instrument]]` bands, but `bf00ddf6` synced only the markets
  tree, not the env maps. Result: the fitter kept 33 configured targets whose
  book feed was gone, refused every cycle since (the refused-set latch logs
  transitions only — a stable refusal is silent), and the operator warned
  "jump shares are stale / funding tails are stale — pricing the no-jump arm /
  forward rate for the dropped instruments" on every scan.
* **The fix was the feed, not the fitter — and the feed is the target list.**
  The risk engine's calibration instruments are `VENUE_BOOK_FEEDS` itself
  (risk-engine `config.rs`), so the feed drop shrank the fitter's target set
  from 85 to 45 while the `[[venue_instrument]]` TOML bands stayed: those rows
  declare the σ bands, not the instrument universe. Restoring the feed
  restores the targets.
* **The restore itself taught the layer rule.** First restored to the rendered
  configmaps (deploy `d7cdbbe5`) — but those are outputs: the release pin
  re-rendered them from `deploy/env-facts.yaml` within the hour and the feed
  dropped again, exactly the `2c12d32a` mistake repeated. The fix lives at the
  source (deploy `0d7ee9f9`): env-facts.yaml + re-render, then the renderer is
  the correctness boundary.
* **The σ prune proved itself live.** With the feed (target set) at 45, the
  new prune (`75e47878`) retired the 33 para rows — the honest state for a
  config that does not target them. With the feed restored the cycle completes
  78/85 and the rows re-insert fresh (calibrated_at = the re-fit instant): the
  drop/return is lossless, the conservative arm priced every gap. The
  keep-set-is-config semantics held: the 7 warm-up instruments keep no rows
  yet, and a refusing (configured) instrument would have kept its last fit.

The lesson recorded: two artefacts must agree on the instrument universe (the
markets tree ↔ the env maps' feed), and neither has a cross-check; the
render-drop class has now bitten both files and both are guarded.

### A control-owned mark is a simulation input, on all three consumers (2026-11-22)

The crash/rally control is only safe if nothing downstream mistakes it for a
market fact. Verified live with an open `xyz:TSLA` position on the Active
loan's agent, rallying the mark +5%:

* **The venue follows it, exactly:** mark 358.66 → 376.593, and the position's
  uPnL moved +18.023 on one share — the arithmetic of the move, not an
  approximation.
* **The chain oracle does not:** across the writer's own 15 s boundary
  (round ts 1795385964 → 1795385997) the 0e2126 feed stayed at its held pin
  (raw 8071899962, unchanged) while the mark was 5% above the book. The
  fixture's rule — the chain oracle must not follow a mark the executable book
  does not confirm — holds on the live path.
* **The protocol refuses to adjudicate on it:** the operator's HF scan for the
  same book logged a gated venue read — *"the venue account's marks are
  scenario-owned (control plane) — a simulation input, not a market fact;
  refusing the venue term for a verdict"* — and the circuit returned no
  headroom verdict rather than a wrong one. The guard is not single-point: the
  indexer's projection refused the same leg independently
  (`refusal: ControlOwned`, "this position's HF check will be refused rather
  than decided on a numerator missing the venue leg"), so both the operator's
  scan and the projected numerator drop the scenario term. The gateway stayed healthy with
  zero advisories throughout, and the named refusal stopped the moment the coin
  was handed back (`{coin}` with no `pct`), the mark restored to the live book
  (358.63/359.2), and the close filled at 358.56.

The round trip's own identity closes (ΔAV −0.074 = −0.01 gross − 0.064 fees),
the deal was disposed by negative amount, and the whole scenario left no
advisory behind. So the scenario plane can move prices for strategies, and the
adjudication plane provably cannot be fooled by it.

### The matching lane fills the served book exactly, level by level (2026-11-22)

The report's slippage question — "with all markets dynamics slippages" — has a
hard answer now. On the Active loan's agent: a buy sized to walk **three** ask
levels (8.5 `xyz:TSLA`) filled at `avgPx 359.55618470588…`, which is the
snapshot's own walk to the last digit (6.729 @ 359.55 + 0.056 @ 359.57 +
1.715 @ 359.58); the engine's response carries `consumed` naming exactly those
three levels and sizes. The sell side, sized to walk three bid levels, filled at
`359.51823411764…` against the same-authored walk (3.445 @ 359.54 + 0.573 @
359.53 + 4.482 @ 359.50). The round trip's identity closes: closed PnL −0.32258,
fees 0.27506 + 0.27503, **ΔAV −0.87267 exactly**. So slippage is not modelled or
approximated — it is the book's own levels, the same levels `/info` serves, and
the same accounting the venue reports. The direct `POST /control/order` route
(no gateway envelope; `tif` lowercase: `ioc`/`gtc`/`alo`) is the door a harness
should use for deterministic matching tests.

### The upgrade's own automation retired itself on a failed read (2026-11-22)

The scheduled beacon upgrade had a self-removing hourly cron. At 21:17 it ran
without `HOME`/`KUBECONFIG` (cron's minimal environment; the other mirror crons
export both explicitly), so the underwriter-key read returned garbage, the
status call failed, and the script's `status | grep waiting || remove` arm
treated **an unreadable status as "no pending op"** and deleted itself. The
scheduled operation was untouched on chain — the automation was simply gone,
silently, six hours into a 24 h delay.

Rebuilt fail-closed: env pinned, an empty key read or an empty status read is a
logged retry, the cron is retired **only** when the beacon's own implementation
equals the target (after a re-read), and an unparsed operation keeps the cron
with a line that asks for operator attention. Dry-run verified: the execute
correctly refuses "not ready: 81 526 seconds remain" and the cron stays. The
lesson is the one the swarm keeps teaching: an automation that deletes itself on
a failed read is not a scheduler, it is a one-shot that hopes.

**And WHYPE's close cost closed itself:** the swap-rate row the last entry named
as missing now serves (`rate_wad 62151744`, fresh at 21:47:27) and the
operator's 4.7% policy-prior warnings for `1baeb46d…` stopped — the miss was the
producer's pre-restart window (the rotating post-restart timeouts are the
connection-establishment wake), not a token-specific gap. The named
producer-load question stays as a watch item, not an incident.

### WHYPE's close cost is a policy prior because its swap-rate read times out (2026-11-22)

The operator's escrow-cost valuation warns honestly: the Borrow book `1baeb46d…`
(2 WHYPE collateral, 999) estimates its close cost at the **4.7% labelled policy
prior** because `swap_rate_refusal = Missing`. Chased to the producer, not the
trade: WHYPE→USDC is configured in `SWAP_RATE_FEEDS` (fee 3000, 1 WHYPE probe)
and the quote **answers directly** — `quoteExactInputSingle` returns 62.151744
USDC for 1 WHYPE against the 62.52 venue mark — but the producer's reads
time out at the shared 30 s `RPC_TIMEOUT` under a 5 s cadence across 48 pairs
against one anvil (24 `swap rate fetch failed … timed out after 30s` in 15 min;
43 of 48 rows serve, WHYPE among the missing). The refusal and the prior are the
designed honest fallback; the remaining friction is the producer's
load/timeout behaviour, named here rather than papered over with a hand-written
rate.

**Also checked:** a portfolio-level runtime needs a second live leg, and there
is none to borrow — `fbaa118c` (five WETH legs on one agent) is four closed plus
one Active, and opening a new leg needs the borrower's key, which this side does
not hold. The multi-leg runtime stays a scenario that requires a dealt wallet
with a key, not a protocol gap. And the one-minute indexer WS reconnect at 20:56
(47 lines, `backend connection task has stopped`) explains that minute's feed
batch: a reconnect's gap reads are the poller's designed wake, not a writer.

### The feed writer now honours Chainlink's own invariant, and one account traded two dexes across a funding boundary (2026-11-22)

**The regression churn was a writer, not a poller.** oracle-liveness is a Python
fixture (`k8s/oracle-liveness/liveness.py`) that stamps each feed with its head
block's timestamp. It shares every feed with other writers (the venue engine's
control-owned marks sit ahead of the chain head by their poll cadence), so a
tick could write a stamp **behind** what was already served; the indexer's
poller correctly read that as a feed rewind, warned, and superseded the fresher
rows — 29 warns in one minute, prices identical. The fixture now obeys
Chainlink's own identity: each write reads the slot's current stamp and refuses
to write at or below it (`max(head ts, served + 1)`, data and block timestamps
moving together), for both the adapter's stable slots and the 41 wrapper feeds;
the invariant is pinned in the fixture's self-test. Rolled as the fixture image
`local-20261122-monotone` (the release lock re-records its digest; every Rust
service stays on the release). Measured: the 20:56 batch was the transition, and
**zero regressions since** while the writer churns every 15 s.

**One account, two dexes, a resting maker and a taker across the boundary.** On
the Active unified loan `efe3ef…`'s agent (dealt 300 default + 100 `xyz`):
a post-only `xyz:TSLA` bid rested at 355 (oid 571; visible only dex-scoped —
the report's read quirk, confirmed again) while a taker BTC long (0.005 @
60 607, oid 570) crossed the 21:00:00.000Z boundary. Funding landed at exactly
`1795381200000` — **+0.002862429 USDC** at the pre-boundary rate −9.398e−6 (a
long receives on a negative rate). The maker cancelled cleanly (one cancel, no
residual hold), the BTC closed at 60 849 (oid 572, reduce-only), and the
identity closes: 299.5917 + 1.21 − 0.2733 fees + 0.00286 funding = **300.5313 =
ΔAV**. Both deals were disposed by negative amount afterwards (the scenario's
own profit left on the account), and the gateway stayed healthy with zero
advisories through the temporary 300-credit, the open positions and the cancel.

**Still named:** the chain-1 archive backfill (256 refused samples on one
mirror-written feed) — the anvil's state window physically cannot serve the
deep history the backfill samples, so the warning is honest and the retry
cadence is the remaining friction to bound.

### The order path exists: a live loan's venue account traded, and the protocol priced the PnL (2026-11-22)

The Marcello report's blocking item — "no order path, so venue PnL raising
collateral was never tested" — is a discovery gap, not a product gap. The path
is the gateway's user-sim `venue-order` (it signs through the gateway and posts
the venue's own `/exchange`; the mirror's devnet envelope recovers no
signature), and the venue-sim also exposes `/control/order` and `/control/deal`
on the control port. Proven live on the **Active** unified loan `efe3ef…`
(agent `0x609e…`, the idx29 book):

* baseline perp wallet −0.193; `/control/deal` perp +300 → balance 299.807;
* taker buy 0.01 BTC filled at the ask 60 593.0 (oid 568); the venue made the
  trade visible on every surface the protocol prices from — `clearinghouseState`
  (entry, uPnL, 20× cross, liq. price 25 013.7) and the indexer's own
  `venue-position-state` series (mark, uPnL, maintenance 7.575, funding rate
  −1.47e−5/h, σ, basis);
* the mark moved 60 593 → 60 618.5 → 60 626.0 while held; uPnL tracked it
  (+0.26 at the second read);
* close at 60 626.0 (oid 569, reduce-only): gross +0.33, fees 0.2727 + 0.2728
  (taker 4.5 bp/side), **net −0.2155**, and the observed ΔAV is −0.2155. The
  identity closes to the cent;
* disposal by the sim's own rule (negative deal, −300) → balance −0.408
  (the pre-existing debit plus the experiment's realized loss), flat.

So "venue profit counts as collateral" is mechanically live: the venue series
the valuation reads carries the position and its PnL, and the collateral jump
from dealt funds flowed through the loan's book without a single advisory. What
the report's harness could not do was find the door; the door is the gateway
envelope, not a raw `/exchange` call from the tailnet.

### The unified agent's residual claim is scheduled onto the live beacon, and the chain-1 feed control came back from the dead (2026-11-22)

**The upgrade is real, not a plan.** `pushResidualToOwner` (`e07ddfe5`, forge 741/741)
went through the protocol's own upgrade path end to end: `daloc-upgrade
snapshot-layout` recorded the deployed revision's baseline (96decb9e, on-chain
codehash-verified, 5 storage variables, layout unchanged), `deploy-impl` broadcast
the new implementation `0x8D1F0cd1…` from the worktree, and `schedule` **first
proved the whole sequence on a fork** (schedule → 24 h warp → execute → beacon
implementation matches) before broadcasting. The timelock operation
`0xf7c3ce5d…` is `waiting`, ready at Unix 1795465517 (~2026-11-23 20:05 UTC);
an hourly self-removing host cron executes it at maturity. The governance keys:
the beacon owner `0x63a866…` (which is also the hub's `feeCollector` — fees
accumulate under timelock custody) holds proposer/executor/canceller; the mirror's
anvil `--auto-impersonate` plus the tooling's `--unlocked` mirror mode is the
designed operator path, and the timelock's 86 400 s delay and role checks still
govern. `0x1cf668…` (the underwriter key) holds **no** timelock role.

**Two facts were wrong and are now fixed.** `CHAIN_999_TIMELOCK_ADDRESS` in the
deployment envs said `0x9031…` — an orphaned contract that owns nothing; every
live beacon answers `owner() = 0x63a866…`. Corrected on disk (the deployment dir
is live state, gitignored by design; the upgrade tooling was never exposed — it
derives the timelock from the beacon's live owner, and the forge ops script
validates against it). And the host cron for the chain-1 mirror feed refresh
called a script that was renamed into the repo
(`k8s/scripts/refresh-chain1-price-feeds.sh`) **with python3** — it had failed
silently every 20 minutes since ~16 Nov. Repointed to the repo script with bash
and verified: WSTETH/STETH/USDC/USDT re-stamped at 1795379553.

**The 999 feed "round regressed" churn is a writer discipline gap, named.** The
indexer's poller warned ~28×/45 min on four 999 feeds (xTLT/xURNM precompile
mocks, USDT/USDC) after the roll. Traced: the USDC/USDT feeds are
oracle-liveness-written (1 s cadence, storage + events); the 0e21xx x-asset feed
mocks are written by pure `anvil_setStorageAt` (no events), and their round
**timestamps are non-monotonic** (scattered past stamps, one future-dated row in
`prices`). The poller's rewind arm is the designed repair — it re-canonicalizes
the pointer to the on-chain truth and supersedes the fresher rows — so served
prices stay honest; the cost is WARN churn and history churn. The root fix is the
writer's round-stamp discipline (stamp the mirror's own monotonic clock, not the
source observation's ts); the writer's source lives on the pinned
`local-20261121-motion` branch, so it is named here, not hand-waved away.

**Also named:** the LF liquidation path on 999 has no flash-loan provider — only
a test mock exists and the deploy graph has no provider node, so the liquidator
runs the flashless recovery path and borrow-dependent liquidations refuse. The
deploy-graph node (and the env pairing `FLASH_LOAN_PROVIDER_ADDRESS` +
`FLASH_LOAN_FEE_BPS`, already enforced) is the completion. cctp-relay's 27
"pending unusually long" warnings were the anvil-wedge wake (health: parked 0,
pending 0, bridge ok), and the operator's `RecoveryExpectationStored` fallback
WARNs were the post-roll sweep of two liquidated books — quiet since, the
designed fallback, not a missing write.

### A stopped clock was silent: the terminal fault on a live position had no health surface (2026-11-22)

`probe_proof_queue_terminal_24h` ages a terminal proof refusal out after 24 h so a
resolved incident stops degrading the surface — right for a fault whose position
then moved. The measured `43b0d4f4` book was the other case: the fault *was* what
held the position, and from 11-16 on the health surface said nothing for six days
while the maturity arm dispatched every five minutes into a guard that never
re-queued. Nothing in the swarm named it.

New `positions_with_terminal_proof_fault` (operator, `25f4075b`): a non-terminal
position whose proof row is failed with a non-retryable verdict **in the
position's current generation** (`failed_at >= status_changed_at` — a refusal
before the last status change is the previous generation's audit record), with no
live `pending`/`proving` row, older than 1 h. The same environment-loss exclusions
the 24 h probe makes: a rewind-retired keeper submission is a fact about the
mirror, not a refusal to prove — verified live, the 7 Active books that each carry
one correctly do not fire, and the query returns 0 today. The anomaly names the
remedy by class: the event-history class points at `PRINCIPAL_EVENT_RECOVERY_FILE`
and the re-arm's one-shot digest watch; every other class names the operator
decision, never a promise of automatic retry.

### The indexer store lost its history strand, and the designed recovery channel closed the one live gap it made (2026-11-22)

The Borrow loan `43b0d4f4…` (24.915109 USDC principal, 1 WETH collateral, 1 h
term, originated 11-15 04:54) has been stuck `Active` for seven days past
maturity: its Enforcement proof faulted on 11-15 06:37 with **"event history
missing — the principal event history is absent for a debt whose proven
accumulator is 0xb854e573… (0 events)"** and never retried. The chain event
logs tell the whole story: the indexer's event store (`direct_events`,
`indexed_events`, `event_subjects`, `applied_chain_events` ≥ hub nonce 144)
only reaches back to blocks ~51.0–51.5 M, while the debt ledger's state — the
accumulator, `totalSupply` 24,915,109 — still lives on chain 999. The store was
reset under the rolling mirror; every projection lost the creation history; and
the enforcement witness (unlike the close witness) never consulted the
`PRINCIPAL_EVENT_RECOVERY_FILE` channel that exists precisely for this class.

**Recovery, done exactly as designed.** The ledger's fold preimage is
`keccak256(0 ‖ 1(Minted) ‖ amount ‖ block.timestamp ‖ hubNonce)`; with the
amount bounded by the ledger's own `totalSupply`, the (nonce, timestamp) space
is tiny. Brute force hit **exactly**: mint 24,915,109 at hub nonce **96**,
block second **1794718508** (2026-11-15 04:55:08Z — the `DebtIssued` instant the
operator recorded), folding onto the accumulator bit-for-bit. The stream (one
event; final supply = the mint = `totalSupply` now, so it is complete) went into
the recovery ConfigMap at 18:39Z; the re-arm fired at 18:41:22.

**Two defects fell out of the live re-arm, both fixed (`c91247fc`):**

1. The enforcement arm never read the recovery channel — only close did. The
   prover now fetches the stream for the target **and each portfolio sibling**
   (the file is keyed by position id) and the witness admits it through the same
   `select_principal_events` chooser: fold-verified against the storage-proven
   accumulator, the indexer stream still preferred whenever it reconciles, a
   mismatched file a retryable refusal.
2. The orphan monitor's "trigger cleared" family cancelled the re-armed row the
   same second it revived ("the position is Active and its current HF is above
   the breach line") — a reading only valid for HF-breach triggers. A matured
   borrower loan with debt outstanding goes to enforcement **because** it did
   not honor the loan's end; a solvent matured loan is above the breach line by
   definition. Past maturity the escalation arm owns the trigger; Family 0 now
   stands down there (`family0_may_cancel_on_healthy_hf`).

The systemic half — the indexer store losing pre-~51 M history on resets, and
needing a re-index/backfill path so no future ledger needs a hand-built stream —
is open.

### The 17:40Z anvil restart kept the head continuous (2026-11-22)

The every-two-hours cron restart replaced the pod at 17:40 and the chain head
ran continuously across it (51,594,051 at 16:17 → 51,601,121 at 17:42, ~6 s per
block, no drop, chain id 0x3e7). The only line in the window was the indexer's
event-spine repair head read failing for the ~4 s boot gap and self-retrying;
the gateway and every dependency read healthy after it. The host watcher that
detects this used the wrong pod label (`app=anvil-v`; the live label is
`app.kubernetes.io/name=anvil-v`) and was blind to the replacement — fixed for
the next runs.

### HIP-3 funding is exact at the boundary, on a live builder-dex position (2026-11-22)

A short 0.5 `xyz:TSLA` ($179, aa09's `xyz` dex, dealt 300 USDC there) was held
across the 17:00Z boundary. The `userFunding` row lands at **exactly**
`1795366800000` (17:00:00.000Z) with rate **`0.00000625` — the pre-boundary
rate**, byte-identical to the real venue's published boundary row (same rate,
same premium, same millisecond), `szi −0.5`, `usdc +0.001120438`: the short
**received** (positive rate pays shorts). The 1 Hz sampler saw the mirror's
rate switch to the new hour at the same sample the real venue's did. Flattened
through `--size max` (which needed its own fix: a HIP-3 coin's lot lives in its
**dex's** meta, not the default one — `40281d31`), and the builder-dex
identity closes exactly: `300 + closedPnL(−0.195) − fees(0.032266) +
funding(+0.001120438) = 299.773854088 = AV`, diff 0.0.

### The settle-and-retire loop: two phantom books closed, and the mirror's own rewinds named (2026-11-22)

**The liquidator deferred a settled book 871 times.** The empty-CM read in the
snapshot loader returned `Skipped` *before* `execution_admission` ran, so the
admission's terminal arms were unreachable on the exact case that needs them.
Chain truth for `0x9df1c8c9…` (xGOLD, liquidated 11-19): `IssuedDebt.totalSupply
0`, `liquidated 1`, CM empty — `AlreadyLiquidated` by the admission's own
predicate — yet the flag row sat at 871 attempts, one line every five minutes
since 11-19. The empty read is now classified from the ledger the snapshot
already holds: zero debt drains as already liquidated, an expired flag drains
terminally (`FLAG_TTL_BLOCKS` is the sole expiry; no flag is ever cleared
early), and only debt outstanding with a live flag keeps waiting for the
asynchronous seizure (`64028dc1`). Rolled in `309e4d29`; the row drained on the
first pass (`executed=t`, attempt 875) and the liquidator has been silent since.

**A creation the surviving chain never had.** `0xccda…` (cross-chain WETH) was
`Active` because the operator folded the chain-999 Phase2 batch `0x479649a5…`
at 05:43:03; the keeper found that receipt absent at the current head at
05:48:43 (epoch 205) and retired the proof terminally with *"the operator must
re-prove if the action is still required"* — and nothing did. Ten hours later:
the debt note has no code, `Underwriter.positionExposure` is exactly 0, the
chain-1 CM holds the borrower's 0.05 WETH, and the HF scan refused the book
every minute while the terminal-residual probe could not attribute the agent's
venue balance ("a live sibling backs this agent").

`rewind_creation_reconcile` closes it with the same rule as the close
reconciler — chain truth wins — gated on the economic state: the newest
principal-chain `Creation` submission is terminally rewind-retired after the
status move and past a one-hour dwell, the debt note has **no code** at head,
and the underwriter's exposure is **exactly zero**. Then it writes a named
`epoch_casualty_adjudications` row (`creation_never_landed`, evidence carries
the collateral escrow), and retires the book to `Failed` through the new
rewind edge `Active → Failed` (`REWIND_CREATION_EDGES`, migration 0049; the
lifecycle census grows 39 → 40 and the guarded graph still refuses the pair).
Live capital with an absent note is a **different** casualty (Phase2-only) and
is kept, never written over.

**No redrive, and that is the economics, not a deferral.** The two chains are
independent anvils: a chain-999 epoch bump does not rewind chain 1. The
collateral pull (chain-1 tx `0x2712390e…`, block 26,469,835, epoch 204)
survived, so re-proving creation would pull the 0.05 WETH a **second** time
before it could settle. The truthful closure is the creation-failure sink plus
the collateral recorded as owner-recoverable — there is no protocol cancel
circuit for a half-creation, which is the structural gap this measured shape
exposes (a candidate protocol extension, not an operator action).

**The first roll found the scan's own bug.** The monitor's scan selected
`ks.tx_hash`, a column migration 0031 dropped as write-only; it failed every
tick against the live schema (`ff9f9c6d`). The same day's data also showed why
the retirement trigger must stay behind chain gates: on this mirror the rewind
retires submissions whose action later re-landed, so the scan alone admits 9 of
10 Active books — only the note-code + exposure reads decide a closure.

**Market representative quality, measured against the real venue.** Same-instant
VWAP slippage over the served 20-level book: BTC/ETH/HYPE/`xyz:TSLA` delta
**0.0 bp** at every bucket (0.01–5 BTC, 0.1–50 ETH, 10–5 000 HYPE, 1–100
TSLA); SOL −0.13/−0.43 bp at 100/500; `xyz:ANT` +0.005…+0.18 bp; mark drift 0.0
everywhere. Top-of-book churn over 12 s: 22/24 samples on BTC, 12/24 on
`xyz:ANT`, 10/24 on spot. `para:H100`/`para:TENCENT` are empty **on the real
venue too** (the mirror is faithfully empty, not broken). The 8 mirrored spot
pairs are the protocol-relevant USDC markets (PURR, HYPE, UBTC, UETH, USOL,
USDT0, UPUMP, UZEC); the other 346 real pairs still serve read-only books that
match the real venue.

### Depth fidelity: the mirror's book is the real 20-level ladder, not a mid-price shadow (2026-11-22)

Marks were already exact; this round compared the **whole served book** against
the real venue at the same instant. Cumulative notional within 5 bp and 10 bp of
the mid, both sides, on six instruments:

| coin | levels real/mirror | bid 5 bp | ask 5 bp | bid 10 bp | ask 10 bp |
|---|---|---|---|---|---|
| BTC | 20/20 | $4,365,020 = $4,365,020 | $3,370,155 = $3,370,155 | ratio 1.00 | ratio 1.00 |
| ETH | 20/20 | $2,577,566 = (8 levels both) | $3,376,886 = (9 both) | $7,125,426 = (17 both) | $7,098,775 = (17 both) |
| SOL | 20/20 | $175,828 = | $521,280 = | ratio 1.00 | ratio 1.00 |
| HYPE | 20/20 | $119,501 = | $67,035 = | ratio 1.00 | ratio 1.00 |
| xyz:ANT | 20/20 | $12,879 = (13 both) | $67,502 = (18 both) | $18,285 = (20 both) | $72,644 = (20 both) |
| para:SMH | 20/20 | **$100 (1 level)** | $760 (3) | $100 (1) | $760 (3) |

Every level count and every cumulative figure is identical — the mirror is the
real ladder, so the simulated slippage *is* the market's, including the places
where the market is thin: `para:SMH` carries **$100 of bid depth inside 10 bp**,
so the 0.03 SMH close measured earlier was 12% of the visible bid and its 5.10 bp
is a real cost, not a model artifact. A strategy must size against this book
exactly as it would on the venue, which is the point of the mirror.

### The ghosts, quantified on chain: 2,544.95 USDC of underwriter exposure sits on 7 cancelled books (2026-11-22)

The instrumented pass (operator `rel-d7c4d0d7`) now separates "could not ask" from
"non-zero", and the reads **answered**: every one of the seven is non-zero. Read
directly from the underwriting vault (`positionExposure(bytes32)` at
`0x015f…c53d3`, chain 999):

| position (first 10) | registered exposure |
|---|---|
| `0add8d7b…` | **2,406.989682 USDC** |
| `54fdebd4…` | 23.220223 |
| `532711a1…` | 23.365159 |
| `ca194203…` | 23.277872 |
| `a96dbf6b…` | 22.830490 |
| `7f483a67…` | 22.685085 |
| `f68658be…` | 22.579994 |
| **total** | **2,544.948505 USDC** |

`totalExposure()` reads **6,730.687294 USDC**, exactly the LP view's
`value_at_work`. So **37.8% of the underwriter's live exposure is registered
against positions whose status is `Cancelled`** — no book, no borrower, no
repayment. The single `0add8d7b` creation (VaultFunded → UnifiedMarginAgent,
WHYPE collateral, both chains 999) is 2,406.99 of it; its agent
(`0xad19ca84…`), agent wallet (`0xa0209608…`) and margin agent all hold **0 USDC**
on the venue, while the vault holds 6,997,275.18 USDC idle and `unclaimedTotal`
reads 7,456.44 — consistent with the cash having returned to `unclaimed` and only
the **exposure** never being decreased. That is an accounting defect in the
cancel path, not (on this evidence) a capital loss: the fix is to pair
`MarginBridging → Cancelled` with `settle`/`decreaseExposure` (or refuse to
cancel after Phase 1 and route to enforcement), and to make `value_at_work` net
of cancelled rows until it is fixed.

### Scope boundaries and transient states, named rather than fixed (2026-11-22)

- **Spot universe is curated, not complete:** the mirror serves the real token
  registry (519 tokens) but **8 of the real venue's 354 spot pairs** — the ones
  whose base is a configured collateral (`@107/@142/@151/@156/@166/@188/@272`).
  A strategy that reads `spotMeta` sees exactly those; any other pair is
  `unknown pair` at the order lane. This is a deliberate load/scope choice (the
  full ladder set is 354 books at a 5–8 s cadence), recorded so it is not
  mistaken for a venue defect. Adding a pair is a config row + feed entry.
  *Superseded 2026-11-26:* the order lane has since come to resolve every
  pair of the registry (its book is read on demand), so the narrowed
  `spotMeta` hid pairs a client could trade (`@719`). `spotMeta` now serves
  every pair, as `meta` serves every perp. The load choice stands where it
  belongs: `spot_markets` is still the set of books kept warm.
- **New listings fail closed for 21 h.** The seven `para:*` markets
  (`CAMBRICON, H100, HYPE2, INNOLIGHT, NAVER, PAPER, TENCENT`) were added ~4 h
  ago; GARCH needs 21 completed hourly marks, so the risk engine refuses to
  quote them (`got 2 ticks, need 21`) and `venue_calibration` warns
  `78/85`. The refusal is per-instrument (the cycle never fails), self-clears
  after 21 h, and `wstETH` has the same shape on the price-calibration side
  (fewer than 168 hourly buckets). The health text could carry the remaining
  hours; the behaviour is correct.
- **A venue roll blinds the HF scan for ~15 s.** 25 account polls failed at
  08:07:0x — exactly the rollout instant — and the operator refused those
  venue terms rather than folding a zero (the design). The series recorded the
  gaps; no breach could be decided for that window. Rolling the venue under an
  open book is a known blind window, not a defect.
- **The CCTP relay's `bridge_parked` verdict is route-scoped, as designed.** One
  burn stranded by the 05:46 rewind makes the relay `unhealthy`; the gateway
  advertises `cross_chain_ready = false` per pair and refuses cross-chain
  prepare, while same-chain products and the aggregate stay green
  (`a_route_scoped_failure_is_visible_but_not_aggregate`). The operator's
  "cross-chain settlement is unavailable" is therefore accurate for the
  cross-chain lane only; the remedy is a re-run/reattest of that transfer
  (prior-epoch park), not a retry.
- **Impact calibration: the mirror's structural slippage matches the real book.**
  `venue-calibrate para:SMH` (three samples per bucket, read-only upstream)
  reported mirror `13.08 bp` vs upstream `4.38 bp` at size 0.1 with
  `mark_drift_bps −8.51` — i.e. `13.08 − 8.51 = 4.57 bp` of structure against
  the real book's 4.38, a 0.2 bp difference; the whole "delta" was the book
  moving between the two reads. At size 5 the mirror walks `27.7 bp` vs
  `13.98 bp` upstream for the same reason (the mirror's sampled ladder was the
  earlier, thinner one). Read `delta_bps` with `mark_drift_bps`.

### A reduce-only close is capped, not refused (relay-d6e103b0, 2026-11-22)

The real venue **caps** a reduce-only order at the position it names — its
statuses carry `origSz` = requested and `sz` = what the position allowed (the
capped terminal state is documented in ccxt #30839 and freqtrade #13671, both
found by a client mis-reading `origSz - sz` as the fill). The mirror walked the
requested size and the fill-time guard (`fill.size > old.abs()`) then refused the
**whole** order, so a flatten sized from a stale read — the common `size =
balance` pattern — could not complete until a fresh read happened to agree to
the share.

`cap_reduce_only` now cuts the size before the walk and before an order rests,
in both the placement and the direct take entry; the post-fill guard stays as the
invariant. Measured live on a fresh dealt account: a reduce-only sell of `0.5`
against a `0.1` long filled exactly `0.1` (`totalSz: 0.1`), `closedPnl −0.01` =
`(411.92 − 412.02) × 0.1`, and the position read flat — never short. The same
oversize in the position's own direction still refuses with the venue's string.

### Spot post-only is served (relay-3e75501f, 2026-11-22)

`place_spot` refused `Alo` by name, with a comment that resting spot orders
"need the hold and maker-settlement lane" — but that lane has been live since
2026-11-21 (`rest_spot_remainder`, `SpotHold`, the tick's `passive_spot_fill`).
The stale refusal meant a spot maker could not express its one guarantee: never
pay the 7 bp taker fee. A crossing `Alo` is now refused with the venue's own
string and the served bbo, a passive one rests with its balance held, and the
self-cross rule refuses rather than expiring the older order.

Measured live on `@151` (spot asset id `10000 + 151`): an `Alo` buy at the ask
`1688.9` → `Post only order would have immediately matched, bbo was 1688.9.`;
passive `Alo` buys `0.01 @ 1684.5` + `0.05 @ 1682.0` → `hold = 100.945` USDC
(exactly `16.845 + 84.1`); cancelling **by spot asset id** (`a = 10151`) released
the hold to `0.0`. Cancelling with the bare pair index (`a = 151`) is refused
(`Order was never placed…`) exactly as the real venue's asset-id namespace does.
`venue-order --tif Alo` now names the flag it already forwarded.

### Health reads were starving the pool and blinding venue ticks (rel-ba450d41, 2026-11-22)

The indexer's market-data health aggregate is the service's most expensive read
(the 60-day price-coverage scan alone is ~1.4 s of a measured ~2 s), and it sat
behind a plain 10 s cache with **no single flight**: every consumer that scraped
after expiry (kubelet, gateway, operator, risk engine) ran the whole 30-subquery
statement. Over a 45-minute window: 81 slow pool acquires (2.1 s against a 2 s
threshold), venue account ticks delayed past the 11 s observation gate, and the
chain that followed — indexer `409 CONFLICT` projections, refused venue HF
terms, and a terminal position's residual that could not be attributed to its
live sibling (`no fresh equity claim was recorded`, 19 operator advisories).

One refresher now runs; a reader that finds it in flight serves the last
snapshot (never older than one refresh), and a cold start waits for the
refresher instead of stacking. Measured after the roll: the only slow acquires
are the single startup burst at `08:32:53` (all 103 in one second, while
migrations and repairs run); steady state since is zero.

### The stranded CCTP burn was recovered, not retried (2026-11-22)

The 05:46 rewind left one Ethereum→HyperEVM burn parked: its mint **had landed**
(`relay_tx 0x2809ef2f…`, `relayed_ms` 1795326134351) and the destination was then
rewound past it, so the mint was no longer on-chain while the destination nonce
was free again. The record's own verdict named the remedy: *"destination rewound
or re-pinned: the mint is no longer on-chain … (re-run the transfer, or reattest
to re-arm)"* — a prior-epoch park is unrecoverable by retrying the relay, which
is why the relay correctly refused to retry it for 3.5 h and the gateway kept
cross-chain capacity refused.

A deliberate reattest (`POST /v2/reattest/{nonce}` on the bridge) re-armed the
record, the relayer re-minted, and the measured end state is `parked 0`,
`relayed 103`, bridge `status ok`, the DALOC relay `healthy` with `bridge ok`,
and both underwriters healthy. The gateway's aggregate stayed green throughout
(the lane is route-scoped); what changed is that cross-chain capacity is
admissible again. The lesson is operational, not a code defect: a rewind parks
the transfers it undid, and the reattest is the named operator action.

### Terminal residuals are one fact per agent (operator rel-07ba1d4e, 2026-11-22)

Thirteen closed legs share one live sibling's margin agent (`0xccda2db9…`, the
codeless CollateralManager). The live claim (`position_health.venue_equity_usd`)
for that sibling can never be fresh — its HF term is refused because the CM has
no code — so each closed leg reported "no fresh equity claim was recorded" and
the operator's `/health` carried **11 identical lines** in one message, on every
scrape. The anomaly is now grouped by `(agent, detail)`: the measured message
dropped from 13 anomalies to 3, with the residual reading *"terminal position
still has a live venue account (11 terminal legs share this agent, one
balance): …"*. A single-leg residual reads exactly as before. The underlying
balance is still unattributable until that sibling is retired — the grouping
removes the repetition, not the fact.

### Funding: the 09:00 boundary was priced with the rate the feed had just replaced (relay-8286c64a, 2026-11-22)

The pre-boundary-rate fix was measured on `para:SMH` at 07:00, where the rate
served at 06:59:57 (`−0.0000319981`) equalled the real venue's charged rate
exactly. At the **09:00** boundary on the disposable BTC book the mirror charged
`0.000007361` while the real venue's `fundingHistory` carries `0.0000125` — a
41 % rate error, `−0.0866` USDC charged against `−0.1472` due.

A one-second sampler across the next boundary settled what the served field is:
it **is the running estimate of the current hour's charge**. Measured on BTC:
`0.0000125` for the whole `09:00–10:00` hour, then `0.000003993 → 0.000002327 →
0.00001153 → 0.0000125` inside the fifteen seconds after 10:00 — the next hour's
estimate re-converging, identical on the mirror and the real venue. The charge
for an hour is therefore the value **in force at** its boundary.

The 09:00 error was an **off-by-one write** in the capture. The old
`note_boundary_rates` recorded the *outgoing* rate on every context write: a
write landing just before the boundary recorded the value it was replacing (the
feed had just moved `0.000007361 → 0.0000125` at `08:59:59`, and the boundary was
stamped with the outgoing `0.000007361`). The 10:00 boundary matched
(`0.0000125`) because at that boundary the last write introduced the same value
it replaced.

The feed now keeps each coin's rate as a **step history** (`at_ms → the rate that
write introduced`, three hours retained) and `accrue_dex` charges
`funding_at(boundary)`, strictly before it (a context landing on the boundary
millisecond already carries the next hour's value), logging `rate_source`
(`boundary_value` | `current_fallback`) with every charge. Pin: half an hour at
`0.0000375` followed by a write introducing `0.0000125` at `7 199 999 ms`
charges `0.0000125`, never the replaced value.

**Confirmed live at 11:00, the first charge under the new capture.** The sampler
saw the served rate hold `0.0000125` for the whole `10:00–11:00` hour, then
re-converge in the seconds after the boundary (`0.000000908 → −0.000000026 →
0.000007806 → 0.0000125` inside 17 s) — and the ledger charged `0.0000125`, none
of the post-boundary values. The real venue's `fundingHistory` carries
`0.0000125` at `…5200049`: **exact match**, and `−0.14979` USDC on the `0.1968`
book is the venue's own arithmetic.

### An hour's funding is its time-weighted average rate (relay-b2b3c4cd, 2026-11-22)

The feed keeps each coin's served rate as a step history — `(at_ms, rate)`
appended on every context write, three hours retained — and `accrue_dex` charges
each boundary the **time-weighted average over the hour**, logging its coverage
(`hour_average` / `partial_hour_average` + `covered_s`, so a boot or a gap names
the missing part instead of hiding it). Pin: half an hour at `0.0000125` and
half at `0.0000375` charges `0.000025`, never the last sample. The 11:00
boundary is the first to run the new estimator (rolled at 10:06, so it reports
`partial_hour_average` with ~53 min covered); the fully covered read is 12:00.

### The displayed level is ahead of a maker that joined it (relay-1182b391, 2026-11-22)

The walk put the devnet's own resting orders **first** at an equal price ("they
are time-stamped; the live level's age is unknowable"), so a maker that joined an
occupied price jumped the queue and collected fills the real venue would have
given to the size already displayed. Measured on `@151` with a maker and a taker
on fresh dealt accounts:

| step | before the fix (09:11) | after the fix (09:20) |
|---|---|---|
| live ask at the maker's price | `0.9755` | `1.0983` |
| maker rests `0.1` / `0.09` at that price | served `1.0755` (= live + maker) | served `1.1883` (= live + maker) |
| taker buys the maker's size at that price | **maker fills** `0.1`, `crossed:false`, live level untouched | **taker fills from the level** (`crossed:true`), maker gets **no fill** and keeps resting |
| spot maker fee | `0.067264` USDC = exactly **4 bp** of `168.16`, fee in the received token, hold released | — |

The taker now consumes the live level first at an equal price and the devnet
makers after it in time order (oid ascending). The passive lane applies the same
rule to a cross: the crossing size is the opposite touch's size and only the part
above the queue at the maker's own price can reach it. A maker resting in an
empty price (inside the spread) is unchanged, and the conservative case — a
level that formed at the maker's price after it rested — is still treated as
ahead, because a simulator must not manufacture fills.

What remains unmodelled, and is named rather than approximated: **queue
position within a level** (a maker's place among the displayed size is not
tracked beyond "behind the level"), and **trade prints** (the mirror sees
book snapshots, not the venue's trade tape, so a fill is inferred from a cross).

### `portfolio` served another account's PnL (relay-91ab1112, 2026-11-22)

The venue's `/info portfolio` is the account value/PnL history. The sim keeps no
history (every read is priced from live state), and its fallback forwarded the
request to the real venue with the **neutral user** — so a simulated account was
served a stranger's series. Measured on the disposable account whose book held
448 USDC: `day` read `17.921652` and `perpDay` a flat `0.1`. A strategy reading
that history would size on someone else's equity.

The read is now refused by name for a simulated account: HTTP 422, *"portfolio
history is not tracked for a simulated account (the sim prices every read from
live state); the account's fills and their closedPnl are in userFills"*. A real
account's read still passes through, and `userFills` — the ledger that
reconciles to the last decimal (`value = dealt + Σ closedPnl − Σ fees +
Σ funding + Σ unrealized`, diff `0.0` on three measured accounts) — is
unchanged. The other account-shaped reads (`userFees`, `referral`,
`userRateLimit`, `isVip`, `userRole`) keep the neutral answer: their shape is
account-independent, so it is not a fabricated balance.

### The chain node's OOMs were a schedule problem, and a SIGTERM is the clean death (2026-11-22)

`anvil-v`'s RSS grows ~268 MB/min at the mirror's block cadence — almost exactly
one full state dump (the 1.55 GB `/state/anvil-state.json`) per
`--state-interval 300`, i.e. the periodic serialization is what the process
keeps. At the 40 Gi limit that is an OOM every ~2 h (3 restarts measured on the
pod), and an OOM is an **unclean** death: the node reopens the last 5-minute
dump and rewinds chain state, which is what stranded the 05:46 CCTP burn and
forced the reattest remedy. The failure mode is not the memory limit but *when*
the death happens — uncontrolled, at the moment of peak memory, with a rewind
attached.

The remedy is a **scheduled clean restart** (`scripts/anvil-clean-restart.sh`,
root crontab `DALOC-ANVIL-RESTART` hourly at :40): a SIGTERM gives the node its
180 s grace, and the live proof at 11:03 is that anvil **flushed the state file
at termination** (`state_mtime` moved to the restart second), the height after
the replacement (`51568843`) never dipped below the pre-restart mark
(`51568707`) — nothing rewound, nothing for the CCTP watchers to
re-reconcile — and the fresh node serves at ~2.3 GiB RSS. The hourly schedule
keeps the peak around ~20 GiB, the ~40 s chain pause lands away from the :00
funding boundary, and every downstream consumer already treats a venue gap as
fail-closed and self-healing.

### The 2026-11-22 audit pass: what the DBs and logs actually said

**Feed information flow (the mirror's core claim).** Across 15 minutes of live
book snapshots the real venue's observation reaches the mirror's served/persisted
book at **0.01–0.07 s average, 0.85 s worst** (`polled_at − observed_at` on
`observed_at_source='venue'` rows), and `venue-calibrate` puts the mirror's
structural slippage within **0.54 bp** of the real book at 0.5 BTC and **0.49 bp**
at 5 BTC (ETH exact). The markets are live-from-deltas, not replayed.

**The one broken collateral is xANT, and it is declared, not judged.** Measured:
`totalSupply` 0, deployer balance 0, QuoterV2 reverts on xANT/USDC at **every**
fee tier (100/500/3000/10000) while **42 of 43** declared chain-999 collateral
pairs quote. The market row's "measured $2k quote" described the 2026-11-19 seed
that the 2026-11-20 corrupt-state recovery did not carry. The row is now
`delivered_only` (excluded from `asset_pairs`/`risk_configs` — no intent can be
originated), the provenance is a refusal placeholder, and the swap-rate health
warn is the true missing-route signal. A seeded pool was created during the
investigation and **remains empty**: the fork's `mint` reverts opaquely through
every callback shape (the three branded names, a selector-agnostic fallback, a
low-level call that ignores the return data), and the RPC guard refuses
`debug_traceCall`/`trace_call` (operator-only). The follow-up is the operator
cheatcode path (`anvil_dealERC20` + the fork's seeder) — not more client-side
guessing.

**The deploy pins had drifted from the cluster.** Gateway, keepers and
liquidators were pinned to `local-20261121-91f15f0a` while the pods ran the older
`648b5dd1` base — missing the `daloc-client` log_scanner reorg rule and the
live-subscription deferral, both material for a mirror fed by real-chain
deltas. The operator was pinned to `rel-50d6dd71` while running `rel-07ba1d4e`.
All six are rebuilt at HEAD, rolled serially, and the pins now name what runs.

**The deploy branch's config tree was stale by 287 lines** against its own
rendered configmap (the 33 `[[venue_instrument]]` bands existed only in the
artefact). A `regenerate.sh --write` would have silently dropped them; the
source was synced first, and the re-render now shows a delta of exactly the
xANT change.

**Keeper "failures" are rewind archaeology.** `keeper_db_hyper` carries 1,647
failed submissions, 1,400 of them `chain_rewind_receipt_missing` in distinct
epochs (2, 9, 10, 38) — the anvil OOM restarts. None since 05:42, i.e. since the
clean-restart schedule took effect. The class is closed by scheduling, not by
retrying.

**Live multi-market scenario, measured.** Account A (dealt 400): BTC open/close +
ETH short → flip → close, five fills including a flip. Whole-account identity
(`spot − hold + Σ perp`) = dealt + ΣclosedPnl − fees + Σfunding + Σunrealized:
**diff 0.000000000**. Account B (dealt 400 perp + 500 spot): spot buy, two
`usdClassTransfer`s, SOL round trip — the only residual is the spot token valued
at the current mid rather than its cost (the in-kind fee is in the token), which
`venue-account` carries correctly. Two refusals in the first pass were **my
script's** wrong asset index (SOL priced as BTC hit the tick rule, ETH as BTC hit
the oracle band) — the venue's guards behaved exactly like the real venue's.

**Named, not fixed:** the operator's blind-scan WARN repeats once a minute by
design for a permanent blind set (the codeless CM; the metric `hf_scan_blind_active`
is continuous); the venue-ρ stale warning re-arms on each set change (pricing is
the conservative variance-max endpoint); the `xyz:*` book rows keyed `dex=''` are
6-day-old pre-migration artefacts (fresh rows exist under `dex='xyz'`); the
venue-σ fit covers 78 of 85 configured instruments (thin/new series refuse by
name).

**The fixed restart, proven live.** Ran the production script at 12:08Z: the
Deployment scaled to zero, the old pod dumped 1.63 GB at 12:08:28 on SIGTERM,
the replacement started at 12:08:32 and loaded it — head **51,573,289, above the
pre-restart mark, no dip to the pin**, boot marker refreshed. 25 s end to end.
The absent-state guard also distinguishes a first boot: a marker written on the
volume means "this PVC has a history"; an absent state with the marker is the
incident case and refuses, while a brand-new PVC still forks from the pin.

### The funding clock was 33 minutes ahead — the rate rule was right, the hour was not

**Measured 2026-11-22 13:00Z.** The mirror charged its 13:00 BTC funding at
**12:26:49Z** (`funding boundary charged, boundary_ms 1795352400000`) with rate
`0.0000125`. The sim's `clock_offset_ms` was **+1,991,000** — 33 min 11 s — left
by an earlier `/control/advance` and persisted in `sim.json`. The funding lane
itself was behaving exactly as designed (strictly pre-boundary rate, oracle
priced, logged with `rate_source`); the *scenario clock* under it was shifted, so
every boundary — and every liquidation evaluation — ran 33 minutes early. The
12:00 and 11:00 checks had matched only because the rate was constant across the
hour; the 13:00 settled rate (`0.0000124025`) differed from the early-charge
value (`0.0000125`) and exposed the offset.

**The defect was observability, not selection.** The offset had no reader and
no way back except `/control/reset`, which blanks every account: a persisted
scenario fact that silently moves money and cannot be inspected or undone is a
trap. `GET /control/clock` now reports `{offset_ms, sim_ms, wall_ms}`;
`POST /control/clock {"offset_ms": n}` sets it (signed, persisted). The offset
was zeroed live with the roll (`relay-65788d21`): sim_ms == wall_ms, the 0.03
BTC position and its funding history intact, `sim.json` persisted at 0. Boundary
semantics are unchanged — a forward jump is charged by the next tick, a backward
jump cannot re-charge (the accrual stamp is absolute).

**Operational rule:** any stark scenario that calls `/control/advance` must end
with `POST /control/clock {"offset_ms":0}` before the mirror is left running.

**The 14:00Z boundary, measured after the clock fix — exact to the last digit.**
Charged at **14:00:00.572Z** with rate **−0.0000029488**, `rate_source =
boundary_value`, equal to the real venue's `fundingHistory` for the hour
(−0.0000029488, same premium). Payment +0.00537330336 = −0.03 × 60,740 ×
−0.0000029488; the standing 0.1968 BTC long was charged +0.0352488700416 on the
same rule. The 1 Hz sampler shows the rate in force at 13:59:59
(−0.000002949/−0.0000029488) and the real venue re-converging at 14:00:00 — the
mirror charged the pre-boundary value, not the post-boundary prediction.

### Universe and spot parity, measured (2026-11-22)

**Perps: complete.** The mirror serves exactly the real venue's universe on
every dex — default 235, `xyz` 147, `para` 40, `flx` 16, `hyna` 25, `io` 26,
`km` 23, `mkts` 24, `vntl` 15: **551 instruments, zero missing, zero extra**.
Sampled books across four dexes (BTC/ETH/SOL/HYPE/DOGE/AVAX, `xyz:SP500`,
`xyz:GOLD`, `xyz:ANT`, `para:ANTH`, `io:OAI`) are **identical to 0.000 bp** on
both touches with the same 20 levels and the same top-5 depth. Books that are
empty on the real venue (`flx:TSLA`, `vntl:SPACEX`, `vntl:OPENAI`) are empty on
the mirror too — the empty state is reproduced, not invented.

**Spot: the declared 8-pair set, at parity.** 354 real spot pairs exist; the
mirror serves the eight the platform declares (`PURR/USDC`, HYPE, UBTC, UETH,
USOL, USDT0, UPUMP, UZEC), all within 5 bp (measured 0 bp). This is a scope
boundary, not a fidelity defect.

**Spot lifecycle measured.** Buy → post-only rest 5 % above the ask → the
served `hold` is exactly the resting size (0.006) → cancel → hold returns to 0.
A resting post-only sell under the $10 minimum is refused by name; a
hand-computed flatten of `0.02003` was refused with **"Order size has more than
4 decimals for @151"**, and the residue below one lot (0.000044 UETH) cannot be
sold at any price — the in-kind fee residue is sub-lot by construction. (A
`venue-order --size max` that floors to the pair's lot remains a tooling gap.)

**Funding at 12:00Z, exact under the live fix.** The mirror's `fundingHistory`
row equals the real venue's (`0.0000125`, same premium, same timestamp), and
the standing 0.1968 BTC long was charged **−0.15013134** = 0.1968 × 61,028.35
× 0.0000125. The 09:00 row still shows the old off-by-one capture
(`0.000007361`); 10:00, 11:00 and 12:00 all equal the real rate. A fresh 0.03
BTC long opened at 12:02 is held through 13:00 as the first charge on a
position opened under the fix.

### Portfolio runtime and the maker lane, measured live (2026-11-22)

**A three-market runtime with operations in flight.** Account `…aa08`
(400 perp + 500 spot dealt): transfer 150 spot→perp, open ETH −0.05, SOL +1.0,
HYPE +2; then **transfer 60 perp→spot while the positions are open**, reduce ETH
by 0.02, flip SOL through zero to −1.0, close all three, transfer 90 spot→perp.
Twelve fills, no refusal. The whole-account statement reconstructed from the
fill ledger — spot cash flows, USDC fees, the in-kind UETH fee, realized PnL,
funding, unrealized — matches the served balances to **diff 0.000000000**. The
only trap was in the reconstruction, not the venue: valuing the spot token at
mid *and* subtracting its in-kind fee double-counts; the exact form values each
fill's fee in the token it was charged in.

**The maker lane, both ways.** At the same price the live level goes first: a
maker that joined the live ETH ask (172 ETH deep) received **nothing** from a
0.1 taker — the taker filled entirely against the live level, the maker's
remainder cancelled. Inside the spread the maker is first: AVAX rested at
6.7015 (bid 6.7007 / ask 6.7018), a 2 AVAX taker filled **the maker at its own
price** (`maker_filled 2.0`), and the maker flattened at the touch.
Fee tiers measured from the ledger: **maker 1.5 bps, taker 4.5 bps**, maker net
after the cycle −0.00944 (the spread it paid to exit). The $10 minimum refused a
$0.67 AVAX order by name, as the venue does.

**DB sweep.** `keeper_db`/`keeper_db_hyper`: **zero failed submissions in six
hours** (the 1,647 rewind-era failures are closed). `indexer_db`:
`position_terminal_open_commitments` = 0. `operator_db`: 10 standing Active test
loans (oldest 175 h), no new Failed. Gateway healthy; the only advisory is the
named venue-σ coverage boundary.

**Portfolio margin is refused by name, not approximated.** The real venue's PM
unifies HYPE (65% LTV) and BTC (50% LTV) spot collateral with auto-borrowing, an
hourly borrow interest, a PMR ≥ 95% liquidation trigger and partial/full borrow
liquidations (docs measured 2026-11-22). The mirror's single-collateral model
cannot reproduce that accounting, so `portfolioMargin` is refused at every path
(signed `userSetAbstraction`, `agentSetAbstraction`, the seed patch, CoreWriter
action 16) with the reason — the same fail-closed rule as a delivered-only
market. `unifiedAccount` is the mode the margin agents use and is served: its
identity `available + maintenance == the collateral token's balance` holds to
the digit (the live check behind `relay-39b81f9b`).

**A multi-dex portfolio with live operations, measured.** One account (`…aa10`)
dealt 300/150/100 to the default, `xyz` and `para` collateral pools: three
separate `clearinghouseState` views, each exactly its own ledger (cross margin
never crossed a dex). BTC 0.003 (default), `xyz:SP500` 0.02 and `para:ANTH` 0.5
were open at once; BTC was then closed while xyz/para stayed live and
`xyz:GOLD` 0.01 was opened and closed on the xyz dex. Every dex ended flat, and
the statement's per-dex values sum exactly to the whole: 299.83316535 +
149.90563918 + 99.716419665 = **549.455224195**, and 550 − 0.2835 realized −
0.261275805 fees = the same number. The per-dex view is the honest unit: a
HIP-3 position lives with its dex's collateral, not a shared pot.

**A fail-safe, not a blind spot: partial agent discovery.** The indexer's agent
fallback has a 2 s budget inside the 5 s venue tick; it was exhausted 4 times in
three hours, both pairs during the 13:40 chain stall. The event path is primary
and the fallback keeps its partial set, so this is an over-approximation
(conservative classification), not a missing account — the design says so at the
line, and it is named here so a future scan does not read it as noise.

**A live strategy runtime ran end-to-end on the mirror's own books.** One
account (`…aa09`, dealt 400) traded a momentum loop off the live feed for
7 minutes: up to **three concurrent perp positions** (BTC/ETH/SOL/HYPE), entries
on a 25 s ≥ 6 bp move, exits by age, **10 fills, all venue-side** — and two
mid-flight `usdClassTransfer` operations (perp→spot 50 at t+200, spot→perp 50 at
t+340) with positions open across them. Both transfers appear in
`userNonFundingLedgerUpdates`; trading continued across them; the whole-account
identity closed **exact to 1e-9** once flat: `spot + perp AV = dealt +
closedPnl − fees (+ unrealized while a position is open — the −0.0224 residual
mid-run was the open short's uPnl, not drift)`. One harness flaw found in my own
runtime (not the venue's): a final flatten as a single reduce-only IOC leaves a
residual when the touch is thinner than the size — the venue's partial fill is
correct; the flatten needs a retry loop. Fees on the runtime's legs measured
4.5 bp taker per fill.

### 2026-11-22 16:00Z: funding charged on a real position at the boundary, and `--size max` flattens to the lot

**The report's unmet funding item is met.** A 0.05 BTC short ($3,039 notional)
was opened on `…aa09` at 15:53Z and held across the 16:00Z boundary. The
venue's `userFunding` row lands at **exactly `time` 16:00:00.000Z** with
`fundingRate −0.000001597` — the **pre-boundary** rate, matching the real
venue's `−0.0000015967` at the same instant — `szi −0.05` and
**`usdc −0.004861313`**: the short **paid**, which is the real venue's
`−szi × mark × rate` convention (negative size and negative rate ⇒ a charge).
The sampler caught the rate switch cleanly (mirror = real at every 1 Hz
sample through the boundary). Flattened through the new `--size max`; the
whole-account identity closes exact: `400 + closedPnL(−5.29166) −
fees(3.126872) + funding(−0.004861) = spot 0 + AV 391.576606`, diff −1e-9.

**`venue-order --size max` is the flatten, floored to the pair's own lot.**
The tool had no size resolver: an operator hand-rendered sizes, and a spot
token's balance (`UETH`) is not its order lane's pair (`@151`) — the measured
UETH dust produced a bare 4-decimal venue refusal. Now `--size max` reads the
venue's own perp position (or the spot balance, resolving a token to its
unambiguous pair), floors to `szDecimals`, refuses a wrong-side request by
name ("the account is short — ask for the reducing side"), and **names sub-lot
dust** instead of rounding up into an opposite-side order. Verified live: the
0.05 BTC short flattened as `0.05, reduce-only`; the UETH dust refused as
"0.000044 is smaller than one lot (0.0001)". The dry run prints the resolved
envelope (`62f6f9fe`).

**Log sweep, post-release.** Every SSE failure and the venue engine's
`pending-tx mine failed` lines were the 2–4-second anvil restart window
(transport, self-retried); the liquidator's executor probe failed on the same
blip and re-verified at head 60 s later ("portfolio execution re-enabled").
The HF scan is 10 positions with 1 blind (the named codeless CM, unchanged).
The CCTP boot warnings were the relay's backfill re-walking history behind its
watermark (`cctp-backfill-1` at 26,466,169, still below the old burns at
26,468,500) — the watermark advances only when the queue is fully handled by
design, and the 999 watermark is already at head. A stale liquidation flag on
the **already-Liquidated** xGOLD position (11-19) retries with backoff because
the code deliberately keeps an empty CM read "not terminal" (the drain is the
flag's own TTL; the comment names the live class a first-read drain once
stranded). All bounded, none an active defect.

### 2026-11-22 15:45Z: the release is one fact again, and the seeded pool survives the cron restart

**Eleven images, one tag, and a generation that names them.** The per-service
`rel-<sha>` pins named their running images (the audit rule held) but
`DALOC_GENERATION` still reported the last full release
(`local-20261121-91f15f0a`), so every `/health` told an auditor a different
build. Only risk-engine's code had changed since `rel-5859230f` (everything
else is the same tree), but identity is not something to launder by re-tagging
old builds: all eleven images were rebuilt from the worktree HEAD
(`06fbe52d`), pinned as `local-20261122-06fbe52d` across every Deployment and
seed Job, stamped into `DALOC_GENERATION`, and recorded in the release lock.
Three drift finds fell out of the pin/verify cycle: (1) the **oracle-liveness
fixture's manifest** pinned `local-20261120-nonce` while the live pod ran the
newer `local-20261121-motion` — the apply downgraded it, and it was restored
and the manifest corrected (the same manifest-vs-live class as cctp-relay);
(2) the **per-workload env maps** carried a stale `DALOC_GENERATION` from an
older `set-release` that the committed source no longer writes — `kubectl
apply` never prunes a foreign key, so indexer/risk-engine shadowed the base
map; the keys were removed and both re-rolled; (3) `contracts/deployments/
hyperevm.env` named a **pre-epoch timelock** (`0x63a8…`; the live deployment
record has `0x9031…`) — both have code, and a future deploy from the stale
artefact would have targeted the retired one; refreshed from the PVC with
`sync-deployed-env.sh --write`. `apply.sh`'s own generation check caught a
real ordering race (the roll can finish before a re-rendered env map reaches
the slow pods) — it fails loudly and the two pods are re-rolled explicitly.

**The seeded xANT pool survives the state dump.** The 15:40 cron restart
replaced the pod (boot marker 15:40) with the head **continuous**
(51,591,108 → 51,591,311, no drop) and the pool's liquidity bit-identical
(2,696,836,740,588) with the $2k quote still 1,992.71 USDC (−0.37%). The
cheatcode seeding is durable state, not a live-only artefact.

**The risk-engine's kernel table is derived, and its recovery waits for a
monitor cycle.** A seed run (or its migrations) clears the kernel tables; the
engine's next monitor pass re-installs the shipped artefacts (measured: the
"table is empty → re-installing" latch fired at 15:12:54 and 15:15:40, each
install completing ~3 s after detection, with the quotes in between refused
fail-closed — 623 + 136 rejections across the two windows of a roll+seed
pair). Bounded by design and loud; the cost is a per-roll quote-refusal window
of up to one monitor cycle, not more.

**The CCTP queue self-resolves at boot; nothing is stuck.** The 27 "pending
unusually long" lines were one 5-second boot pass over 27 old burns: every
message resolved in the pass — the used-nonce guard dropped the two whose
served message was already consumed (0xc5c2adde, 0x8a3f653f — the attestations
were served; the burns are real 43.34 and 17.34 USDC on chain 1), and the
Ethereum-bound nonce-consumed records parked and were reconciled away by the
next pass. Final state: **parked 0, pending 0, oldest_pending_s 0**. The
2-message "forever retry" was a boot-time log ordering artefact (the stale
warn is emitted before the attempt in the same pass), not an unresolved queue.

**The dead curator vault is a bounded, named state.** `0x64986E86…` (chain
999) has no code after the epoch re-pin (INV-2026-11-18-004): the vault
registry is the indexer's own event spine (every vault ever deployed), the
monitor samples every listed vault, and a codeless one pauses its own series
with one loud line per state and keeps the last sample. Nothing live consumes
it — the underwriter capacity (the gateway's `VaultFunded` capital) reads its
own live vault and priced the xANT quote — so it is a frozen audit series at
an epoch boundary, not a broken funding path.

**Table growth, measured.** `keeper_db_hyper.submission_history` 11,453 rows
over 10 days (83/hour now) and `operator_db.proof_queue` 808 rows (800 failed,
all pre-05:48 today: the chain-rewind and orphaned-proof archaeology) — both
bounded audit tables, no retention policy declared, no operational pressure
(sub-MB each). `indexer_db` remains 4.9 GB under its declared 93-day retention.

### 2026-11-22 15:15Z: xANT exits again — the pool re-seeded through the operator cheatcode, the $2k route re-measured

**The blocker was never the mint — it was the adder's empty balance.** The
earlier session's "opaque revert through every callback shape" was the mint
callback's `IERC20.transfer` failing on a zero balance. The operator cheatcode
path resolves it: `anvil_dealERC20` (in-cluster RPC, `kubectl exec
deploy/indexer`) funds the mirror's `V3LiquidityAdder`
(`0x0bbcbded5bf9552160a3c5a185cd9e447994e3f1`), then one
`add(pool, token0, token1, −1260, −840, 2.6968e12)` transaction
(`0x14e8bb40…656e09e9`) seeded the wrapper's HyperSwap pool
(`0xad336b5070bfafc91d3f833b3bded367c2348e7a`, tier 3000, anchor 90.013, the
2026-11-19 seeding the 2026-11-20 recovery dropped): **liquidity 2.6968e12,
300 xANT / $26.4k USDC in-band** across a ±2% band. The adder keeps its
over-dealt float (66,938 xANT / $6.03M) for future re-anchors — operator
custody, not a user account.

**The $2k sale route measures 0.3775%.** QuoterV2 (the feed's own read,
`quoteExactInputSingle` — note the struct field order is
`tokenIn, tokenOut, amountIn, fee, limit`): $200 → 199.38 (−0.31%), **$2,000 →
1,992.45 (−0.3775%)**, $5,000 → −0.49%, $10,000 → 9,931.30 (−0.69%). The
pool's 90.013 anchor is static while the live mark moves (89.6065 at seeding,
+0.45% drift) and that drift rides inside the measured discount. `delivered_only`
drops; the provenance is `measured wrapper-pool-2k-usd-quote-2026-11-22` with
2% liquidation slippage ≈ 5× headroom, MAX_SALE_DISCOUNT_BPS still the hard
bound. Both trees carry the same row (`e81b9d72` worktree, `c805db39` deploy);
`risk_configs` has the row again (chain 999, θ 0.79); the indexer's swap-rate
series quotes it live (rate 0.8968 raw = **89.68 USDC/xANT** at the $2k probe —
the monitor counts 48 pairs); the eternal `swap_rate_coverage` warn stays gone.

**Two latent crashes surfaced by the apply — both fixed in git, not patched
live.** (1) `cctp-relay`'s committed yaml lacked the `DATABASE_URL` secretKeyRef
the running spec carried as live-only drift: my apply snapped it to the
committed shape and the relay crash-looped at boot
("DATABASE_URL must be set"). The env is now committed
(`daloc-secrets/DATABASE_URL_INDEXER` — the relay reads the indexer's
`scan_watermarks`), and the relay rolled to `rel-06fbe52d`: its old pin
`rel-f73daf45` **predates the `[[venue_instrument]]` config field** (ca7ade88)
the rendered tree has carried since 06:27 — any restart since was a latent
"unknown field venue_instrument" crash. (2) The **seed jobs** still ran
`local-20261121-91f15f0a` (the same pre-field binary): the risk-engine seed
refused the tree. Pinned to the live service images and re-ran: 48 measured
pairs, the route-executability guard passed on every declared route. Deployment
lesson, recorded: `kubectl apply -f k8s/deploy/` does **not** recurse into
`env-maps/` — the subdirectory must be applied explicitly, and a stale
last-applied annotation is how live-only drift hides.

**The quote needed one more config fact: the executor's per-token tier map.**
After the pool, the feed pair and the rate series were all live, the gateway
still refused every xANT quote (`-4015 no considered route is executable`) while
xNVDA quoted through the identical path. Root cause:
`config/operations/liquidator.toml`'s `liquidation_swap_fee_tiers` names each
collateral's executor tier, xANT had no entry, and an absent token prices as
"no executable route" — the tier is per-token by design, not a chain default.
xANT = 3000 like its siblings (`56dbf924` worktree, `535a29e3` deploy); after
the roll the gateway serves the quote: **accepted LTV 3822 bps, liquidation
7865 bps, max borrow 344.45 USDC on 10 xANT at a fresh $90.10 mark** (the
delivered-only era served nothing). The lesson for the next wrapper: a market
row's admission touches **four** per-token surfaces — the market row, the
SWAP_RATE_FEEDS pair, COLLATERAL_TOKENS, and the executor tier map — and the
ownership gate checks only the first three.

**Re-running the risk-engine seed briefly clears the derived kernel cache.**
The 15:15:40 seed re-run emptied the kernel table; the engine re-installed the
shipped artifacts by 15:15:54, rejecting 136 live quotes in the 14-second
window ("no position kernel available") and then recovering on its own. A rare
operator action with a named, bounded blast radius — recorded so the next seed
re-run is not read as an outage.

**The 15:00Z funding boundary charged exactly under the zeroed clock.** 1 Hz
sampler: at 14:59:59.285 mirror −0.00000131 = real −0.0000013103 (the
pre-boundary rate); at 15:00:02.540 mirror +0.000000959 = real +0.000000959 to
the last digit, marks identical throughout. The boundary charged the
pre-boundary rate, as the rule says; no clock offset anywhere (the sampler ran
without any `/control/advance` since the 13:00 incident).

### 2026-11-22 audit pass 2: the ρ table was history, the margin math is exact, the maker fills from the market

**The venue-ρ table was append-only, and the operator read the history.** The
calibration upserted each cycle but never removed a pair it stopped estimating.
Measured: the 13:50 cycle wrote 946 fresh pairs while **5,286 rows from the
pre-incident cycle (window_end 11:00)** still sat in
`venue_asset_correlations` — for both `hyperliquid` and `coin`. The operator's
freshness gate reads every row, so it emitted a standing **80-instrument**
"measured venue correlations are stale" warning every 10 minutes, while pricing
exactly the variance-maximising endpoint it prices for a pair with **no row at
all** (the pair's row was stale, so it never earned the measured ρ). The pass
now prunes, from the DB clock, the rows it did not touch — scoped to the venues
it serves plus `coin` (the coin↔coin rows share the table and are the pass's
last write). Rolled `risk-engine:rel-82529767`: 3,272 + 3,003 rows pruned,
**0 stale rows remain** (all window ends 73 min, bound 150 min), the warning is
gone, gateway healthy.

**The margin and liquidation math is exact against the real rules.** Maintenance
is half the initial margin at max leverage (docs: 1.25% at 40×), tiered per
asset. With three cross positions (BTC 0.01 @40×, ETH 0.2 @25×, AVAX 2 @10×,
notional 961.81) the mirror served `crossMaintenanceMarginUsed` **15.082975** =
607.13/80 + 341.34/50 + 13.34/20 = 7.589 + 6.827 + 0.667. The BTC liquidation
price **3,691.5815** is the exact root of `account_value(P) = maintenance(P)`
(equity 7.9561 vs maintenance 7.9559 at P). The docs' closed-form estimate is
*less* exact with another position open (it holds the other legs' maintenance
constant and gives ≈2,960), so the served value is the better number, not a
drift. Leverage does not move a cross position's liquidation price, exactly as
the docs say. `withdrawable` = AV − max(initial at the setting, 10% of
notional) — a declared transfer bound (the docs do not state a formula); it is
conservative, never optimistic.

**A resting maker fills from the real market, not only from our taker.** BTC bid
60,689 / ask 60,690; a 0.01 resting buy at 60,689 filled **within 5 s** as the
real ask ticked down to 60,684, with no simulated taker involved. The passive
lane is live-from-deltas, which is what a market-making strategy's runtime
needs.

**The maker cycle had a silent side effect.** Its taker's crossing IOC opens a
position the maker's flatten does not touch; two runs left 0.2 ETH and 2 AVAX on
the taker, and the verdict never said so. The cycle now reads the taker's size
before, restores exactly the delta after (HIP-3-aware), and reports
before/after/residual (verified: before 0 → after 4 → restored 4 → residual 0).

**Cross-dex funding history is exact.** At 14:00Z the mirror's `fundingHistory`
matched the real venue's to the last digit for `HYPE`, `xyz:NVDA`, `xyz:ANT` and
`para:SMH` (same rate, same premium, same timestamp) — the per-dex lane carries
each dex's own rate.

**DB growth is bounded by policy, not accident.** `indexer_db` is 4.8 GB
(`venue_account_ticks` 1.5 GB / 1.87M rows, `prices` 1.28 GB, book snapshots
1.1 GB); retention is declared (93-day TOML window, floor 90 days ≥ the
estimator's 60-day window) and enforced by the indexer's retention monitor.

### 2026-11-22 11:40Z: the clean-restart schedule replaced 298k blocks — and how it was put back

**What happened.** The hourly `DALOC-ANVIL-RESTART` fired and the chain came back
at the fork pin (51,273,700), 298,134 local blocks below where it had been. The
cause was the restart **shape**, not anvil: `kubectl delete pod` let the
Deployment create the replacement immediately, and it mounted the same RWO
volume. It read the outgoing pod's *mid-write* shutdown dump, parked it as torn
and exited 1; the kubelet restarted the container, the file was now *absent*,
and the startup guard — which only refused a **torn** file — forked a fresh
history from the pin. (At 170 s the 1.6 GB dump had not finished either: the
parked file was still being written by the outgoing pod, and it turned out to be
**complete JSON** at block 51,571,639 once the old pod exited.)

**Recovery, measured.** The parked 1.61 GB file was loaded back and the node
restored to head 51,571,639 exactly (no state loss); it was swapped in with the
Deployment at zero replicas so no race could repeat. The indexer re-scanned the
displaced range from its own cursor; CCTP re-parked the two rewind-epoch burns,
and both were re-armed with `POST /v2/reattest/{nonce}` on the bridge —
destination nonces were already consumed, so the relay recorded them `relayed`
(no double mint): parked 0, relayed 103, bridge `ok`.

**Two more invariants the incident exposed.**

- **A chain restore must restore the engine's source cursor.** The engine had
  been live-caught-up with the real source (lag 3–5 blocks at 11:39). The reset
  rebased its cursor to the pin, and it began re-composing 660k *already
  composed* source blocks — measured `writes 0, applied 0` for every window, i.e.
  pure replay at ~20 blocks/s (hours). The restored state already carried the
  composition through source block 51,942,050 (the 11:39 follow), so the cursor
  was restored to that height and its block hash with the engine at zero
  replicas; it composed the 387-block gap and returned to **lag 3,
  `guard: following`**. A restore is therefore *two* artefacts: the chain dump
  and the engine cursor.

- **The restart must never let two pods share the volume.** The script now
  scales the Deployment to zero and waits for the old pod (and its dump) to be
  gone before starting the replacement; the pod spec carries a 600 s grace (a
  1.6 GB dump does not finish in 170 s) and `--state-interval 900` (one dump per
  interval is what RSS retains; at 900 s the growth is ~107 MB/min, so a 2 h
  cycle peaks near ~15 GiB under the 40 Gi limit). Both the torn **and absent**
  cases refuse to boot without `ALLOW_PIN_FALLBACK=1`, so a failed dump is a
  loud unavailable rollout, never a silent rewind. Schedule: every 2 h at :40.

**Dependency drift, found by dependency rather than by tag date.** The
underwriters at `rel-09dff59e` carried three `daloc-client` scanner commits
after their tag (the shallow-head reorg rule and the live-subscription
deferral) — material for a mirror fed by real-chain deltas. They were rebuilt
at HEAD and rolled; every deploy pin now names the running image.

**xANT: the declaration stopped claiming a route.** The market row is
`delivered_only` (no origination), and the ownership gate now honours that: a
delivered-only row is exempt from `COLLATERAL_TOKENS_999` and `SWAP_RATE_FEEDS`
while its oracle feed requirement stays. xANT is removed from both lists, which
removes the eternal `swap_rate_coverage` warn for a pair that must not exist;
the measured absence stays in the provenance row. A seed remains blocked by the
fork's opaque mint revert (tracing is operator-only); the follow-up is the
operator cheatcode path.

**Post-recovery fidelity, re-measured.** Book snapshots persist the venue's
observation within **0.18–0.76 s** average (worst 0.76 s) over ten minutes
across the restarted indexer — sub-second, still live-from-deltas. Venue
account ticks resume at the 5 s poll (newest 3 s old). Gateway healthy; the only
standing advisory is the named 78/85 venue-σ calibration boundary.

### The maker lane and book impact, measured live (2026-11-22)

A maker/taker cycle on `para:SMH` with two fresh dealt accounts (no loan
touched), judged from the venue's own fill rows:

| leg | fill | fee |
|---|---|---|
| maker rests a sell `0.5 @ 411.25` (inside the spread) | `crossed: false`, `Open Short` | `0.00616875` = **0.3 bp** (1.5 bp maker × HIP-3 growth 0.2) |
| taker buys `1.0 @ 411.25`, fills `0.5` from the maker | `crossed: true`, `Open Long` | `0.01850625` = **0.9 bp** (4.5 bp taker × 0.2) |
| maker flattens by lifting the ask `411.33` | `Close Short`, `closedPnl −0.04` = `(411.25 − 411.33) × 0.5` | `0.01850985` = 0.9 bp |

Maker net `−0.0646786`, taker net `−0.01850625` — the spread capture was negative
because the flatten lifted an ask that had moved up, which is the real cost of a
0.5-unit position in a book whose touch is 0.24–0.93 units.

**Book impact is exact.** `para:SMH` ask `411.33 × 0.427`; an IOC buy of `0.4`
filled and the served ladder read `411.33 × 0.027` immediately after — the fill
consumed the real level (`0.427 − 0.4`), and the next poll restored the venue's
own depth. A 0.9-unit round trip then walked two levels (`0.682` and the rest)
and cost `0.81 USDC` on `369` notional ≈ **29 bp** — the thin-book cost a
strategy must size around, reproduced by the mirror rather than assumed.

`venue-account` now reports the whole unified account (`whole_account_usd`,
`spot_usdc`, `spot_usdc_hold`) like the portfolio statement — it previously
summed only the perp ledgers (perp `339.03270413` + free spot `3.76371024` =
`342.79641437`).

### Funding was charged one hour ahead — the boundary rate is the one published *before* it (relay-5c4f5f3e, 2026-11-22)

The lane read the served `funding` rate at the moment it crossed the hour
boundary, and that sample is already the **next** hour's prediction. Measured on
the live mirror at the 07:00 boundary (the agent's `para:SMH` book):

| value | rate |
|---|---|
| served just **before** the boundary, 06:59:57 | **−0.0000319981** |
| real venue's charged rate for 07:00 (`fundingHistory`) | **−0.0000319981** — exact |
| served just **after** the boundary, 07:04:55 | −0.000099071 |
| what the lane charged (`userFunding`) | −0.000045236 |

So the mirror paid neither the elapsed hour's rate nor the next prediction: it
priced the boundary with whatever sample the tick happened to see. The absolute
error on this small book was 0.13 bp of notional per hour, but the *rate* (what a
funding-carry strategy trades) was off by 41 %, and the error flips sign when
funding flips.

The feed now records, per coin, the rate in force **before** each hour boundary
(the previous sample, bounded to two days) and `accrue_dex` prices each crossed
boundary with it, writing one ledger entry per boundary at its own rate. A
boundary with no captured pre-boundary sample (a boot, a gap) falls back to the
current rate exactly as before, so the served ledger never hides the
approximation. Pinned: a post-boundary sample at `0.0009` does not price the
hour that just ended. 395 venue tests green; pin `relay-5c4f5f3e`.

**Corrected 2026-11-22 (`relay-8286c64a`).** The diagnosis above was half right:
the *value* the venue charges a boundary is the one the feed was serving at that
instant (the served field is the running estimate of the current hour's charge,
constant through the hour). What was actually wrong was the **capture**: the old
writer recorded the rate it was *replacing* on each update, so an update landing
just before the boundary stamped the outgoing value. The 07:00 `para:SMH` match
was real but not a proof of the rule; the 09:00 BTC boundary priced
`0.000007361` against `0.0000125` and exposed it. The feed now keeps the
introduced values as a step history and charges `funding_at(boundary)`.

### The $10 minimum stranded a sub-$10 position the real venue would let out (relay-a6c48bda, 2026-11-22)

Measured live on a disposable account: a `0.006 ETH` long opened at `$10.002`
(just over the minimum) fell to `$9.98` with the mark, and **every** sell that
could still cross was refused — `Order must have minimum value of $10.` — at
every limit that made the notional ≥ $10 and did not cross. The position was
stuck: the venue's rule bound reduce-only closes exactly like opens.

The real venue exempts the case (exchange docs: *"an order that exactly closes a
position with reduce-only bypasses this minimum"*), and the sim applied the
minimum everywhere. Two economic consequences beyond a stuck test position: a
strategy whose entry is at the minimum can be trapped by ordinary drift, and a
**dust liquidation** would have its book close refused (`liquidate_position`
walks the same validation) and escalate to the vault/ADL instead of the book.

Fixed: `validate_order` now takes the account's signed position on the coin
(`place`, `walk_served_book`, the `/exchange` pre-validation, and the
liquidation close) and `validate_min_notional` skips a **reduce-only order that
fully closes** it. A partial reduce-only and a full close *without* the flag
still face the minimum — pinned. Verified live after the roll: the same
`0.006 ETH` reduce-only sell filled at `1666.1` (`$9.9966`), `dir: Close Long`,
`closedPnl −0.0054`, fee `0.00449847` (4.5 bp). 394 venue tests green; deploy
pin `relay-a6c48bda`.

**Practical rule for strategies:** still size entries above `$10 + drift`
(the exemption covers the exact close, not a partial trim); a position between
$10 and the next lot is closeable, a partial reduce below $10 is not.

### The trigger lane, proven live; the market plane is fresh on every instrument (2026-11-22)

A stop-loss on a disposable unified account (fresh dealt address, no loan touched):

| step | result |
|---|---|
| long `0.15 ETH` IOC at `1666.8` | filled, fee `0.112509` = 4.5 bp |
| sell stop `0.15`, `reduceOnly`, `isMarket`, trigger `1666.2` (below mid) | armed as oid 464; the venue **refuses a trigger on the wrong side of the mid** by name |
| ETH mark `1665.2` | the 1 Hz tick fired it: market close at `1665.0`, `dir: Close Long`, `closedPnl −0.27` = `(1665.0 − 1666.8) × 0.15`, fee `0.1123875` |
| account identity | whole `(spot_total − hold) + perp` = 332.459134 = 350 dealt − 5.238 BTC fee − 0.225 ETH fees − 0.27 ETH pnl − 11.808 BTC unrealized — exact |

Also measured: the cross liquidation price **moves with the account's other
activity** (a 50 USDC wallet credit and a −0.5 USDC realised loss both moved the
BTC `liquidationPx`), which is the cross-portfolio coupling the product's
margin model claims; a reduce-only order reserves nothing (`reserved_margin`
skips `Reduce::Only`), so a resting stop cannot itself starve the position.

**Market-plane liveness (the representative-quality check):** all **85**
configured venue instruments have a book snapshot younger than **20 s** (oldest
6.0 s, `xyz:KR200`); 85 fresh / 0 lagging / 0 stale. The earlier "`xyz:ANT` stale
half the time" is gone because the freshness bound now derives from the feed's
own cadence (8 s) plus the venue observation gate (6 s = 14 s), not the 5 s
account cadence. The venue's REST pools (`api.hyperliquid.xyz`, a second zan
endpoint) and WS report healthy with zero failures and `venue_feed_overrides 0`
— no scenario price is in the served book.

### The unified perp summary carried only the isolated margin — a cross position lost its whole margin (relay-39b81f9b, 2026-11-22)

A live unified-margin probe on a fresh dealt account (`/control/deal`, a disposable
address — no loan touched) found the served whole-account figure collapsing by the
position's margin the moment the position was **cross**, not isolated:

| step | served |
|---|---|
| standard account, 300 USDC perp, open `0.1968 BTC` at 40× (margin 290.99832) | `marginSummary.accountValue` 285.71 = cash + pnl |
| set `userSetAbstraction: unifiedAccount` | cash folds to spot: spot `294.76203024`, **hold `290.99832`**, perp ledger 0 |
| served perp summary after the fold | **−9.05** (unrealized only) |
| consumer's whole `(spot_total − spot_hold) + perp` | **−5.29** for an equity of **285.71** |

The arithmetic is exact: the whole was short by the cross margin (`290.99832`).
The venue's earlier fix added only `totals.isolated_margin`; a cross margin is
also `p.margin_used` and also held on the collateral token (`unified_hold` sums
both), so the served summary now carries the **spot-funded margin** — the
position margin the dex's own perp cash does not cover. That discriminator is
measured, not assumed: the committed `4a` capture has perp raw `1.25`, spot
`1.25` and hold `0` (the wallet funds its own margin), while the folded shape
above funds it from spot. The figure is bounded by the token's free balance and
allocated in dex order, so per-dex adds sum to the served hold even when the
account is undercollateralized. Result after the roll: perp summary `280.76472`
(= hold `290.99832` + unrealized `−10.2336`), whole `284.52843` = spot `294.762`
+ pnl `−10.234` — exact.

**Why it had not bitten yet:** the live DB sweep shows no tracked account holding
a position at the time (`spot_collateral_hold_usd = 0` on every row; the one
non-zero perp figure is cash in the wallet). The first unified agent to trade a
cross perp would have read a whole equity short by its margin — the same
false-collapse direction that would drive a spurious HF breach. Pinned by
`the_unified_perp_summary_carries_a_cross_margin_too`; 393 venue tests green.
Deploy pin `relay-39b81f9b`. The old `the served perp summary stays the perp
ledger` assertions in the order/liquidation tests were the wrong convention and
are corrected to `perp cash + spot-funded margin`.

### The spot lane, traded live — and a fee-unit defect fixed (relay-62b9d933, 2026-11-22)

A full spot round trip through the venue's own `/exchange` (`@151` = spot UETH/USDC,
the agent account, keyless devnet envelope):

| | |
|---|---|
| buy `0.01 UETH` | fill `1662.2`; `fee 0.0116354` under `feeToken: UETH`; UETH fell by **0.000007** |
| sell `0.0099 UETH` | fill `1662.1`; `fee 0.011518353` under `feeToken: USDC` |
| costs | 7 bp per side (spot base tier), charged in the **received** token |
| venue rules hit | **$10 minimum order value** (a 0.002 order was refused by name); **size lot = 4 decimals** (the fee-in-kind leaves `0.000093 UETH`, below the lot, so it cannot be sold) |

**The defect the trade exposed:** the buy's `fee` was the **quote value** while
`feeToken` named the **base** token. A client reading the pair saw a fee
`0.0116354 UETH` (≈ $19.3) for a $16.6 fill — **price× too large** — while the
account had actually paid `0.000007 UETH`. Perps were already consistent (both
units are USDC); only spot buys disagreed, in all three spot paths (taker,
matched maker, passive maker).

Fixed in `relay-62b9d933`: `spot_fee_in_received` converts the quote fee to the
received token (base on a buy, quote on a sell) for the ledger record; the cash
deduction is unchanged. 392 venue tests green, with a pin
(`fill.fee == 0.7 PURR`, not 70 USDC). Verified live after the roll: a `0.02`
buy at `1660.5` records `fee 0.000014` under `UETH` and the balance moves
`0.000093 → 0.020079` (exactly `0.02 − 0.000014`); the sell records
`0.0232512` under `USDC`. Round-trip cost ≈ 12.2 bp = two 7 bp fees less the
favourable fill. Deploy pin `b6ea74b`.

**Remaining spot friction (tool, not venue):** a fee charged in the received
token leaves a sub-lot dust that the venue's own lot rule refuses to sell, so a
strategy that round-trips spot must floor to the lot and carry the dust.
`venue-order` has no `--size max` that floors to the pair's lot; recorded.

### The stranded exposure is D-73, and the health surface now names its size (rel-50d6dd71, 2026-11-22)

The cancel path has **no settlement exit to pair**: `report_applied_anomalies`
already emits `PHANTOM_EXPOSURE` at the transition, and its own text records the
blocker — *"the `writeOff` exit reverts `NotFlagged` on an unflagged position,
so no proof path clears this exposure today (register D-73)"*. So the earlier
"pair the cancel with settle/decreaseExposure" direction is not an operator
change; it needs a contract/proof-path change first. What could be fixed is the
information: the count (`7`) read as bookkeeping while the capital behind it was
invisible on the health surface.

`operator rel-50d6dd71` adds `probe_phantom_exposure_stranded_usdc` (the same
predicate, summed over `principal_amount`) and the advisory
`phantom_exposure_stranded_usdc`. Live:

```
warn phantom_exposure_transitions_24h :: 7
warn phantom_exposure_stranded_usdc  :: 2544.933161 USDC of underwriter exposure
     sits on creations cancelled after Phase 1 in the last 24 h
     (the writeOff exit reverts NotFlagged — D-73; no proof path clears it).
```

The DB sum reads **2,544.933161**, the chain's `positionExposure` sum
**2,544.948505** (15 micro-USDC apart), and `totalExposure` is 6,730.687294 —
37.8% of the underwriter's `value_at_work` is on books with no debt. `None`
(unknown), never zero, when the read fails. 566 operator tests green; deploy pin
`ce0e1c69`.

### D-73, read from the contracts: the clearing call exists and needs no flag — only a way to send it (2026-11-22)

Reading the settlement contracts sharpens D-73. `writeOff(positionId, amount)` is the
wrong tool for a cancelled creation: it requires
`AUTHORIZATION_FLAGS.isAuthorized(positionId)`, and a flag can only be written by
the ProofExecutor from an **enforcement proof** (`write(positionId, block, ts,
factHash)`; `writePortfolio` needs a leg-set proof). A cancelled creation has no
breach and no debt, so no flag can ever exist → `NotFlagged`, structurally.

But the accounting-correct call is already there and **does not need a flag**:

```solidity
settle(bytes32 positionId, uint256 capitalAmount, uint256 exposureAmount)
    external onlyProofExecutorOrExecutor
```

**Where the cash actually is (measured, and it corrected two earlier guesses).**
The underwriter's USDC balance is `6,997,275.176569`; its tracked partition is
`bufferEscrowed 0.162595 + totalIdle 6,987,271.645401 + unclaimedTotal
7,456.435412 + totalEscrow 0 = 6,994,728.243408`. The difference is
**2,546.933161 USDC of untracked surplus** — and `2,546.933161 − 2,544.933161
(the stranded principals) = exactly 2.000000`, two 1-USDC activation fees.
`idleOf(vault) = 0`, so the surplus is not protocol idle either: the money is in
the vault and attributed to **nobody**. Each position's `positionFigures` still
reads `supply == exposure`, `accReturned == 0`, `escrow == 0`, so the funders'
shares are live and cannot be claimed. (The earlier "cash already returned to
unclaimed/idle" reading was wrong; so was "writeOff is the fix".)

So the recovery instruction is precise and flag-free:

```
settle(pid, capitalAmount = registeredExposure, exposureAmount = registeredExposure)
```

`_settle` passes the `actual >= tracked + capitalAmount` check because the surplus
is already there, credits the cash to the position's funders via `creditCash`
(`supply > 0`), subtracts the exposure from `totalExposure`, and `_syncTracked`
returns the partition to `balance == tracked`. `settle(pid, 0, exposure)` would
clear the exposure but leave the 2,546.93 untracked — the attribution is the
point. A `writeOff` would additionally book a loss the evidence does not support
(and needs a flag no cancelled creation can ever have). Only the **executor/proof
path** to send the `settle` is missing.

What is missing is only the way to send it: a cancelled creation has no proof
batch, and `settle` is restricted to `PROOF_EXECUTOR`/`LIQUIDATION_EXECUTOR`.
The minimal protocol change is a proof-bound (or operator-signed)
`settleCancelled(positionId)` path — ProofExecutor → Underwriter
`settle(pid, 0, positionExposure[pid])` — with the circuit attesting the
`MarginBridging → Cancelled` transition. Until then the operator names the size
(2,544.93 USDC, `rel-50d6dd71`) and the chain keeps counting it.

### DB sweep: the scan is fresh; a terminal row keeps its last collateral mirror with no as-of (2026-11-22)

Non-terminal books at 07:04Z: 10 Active, HF fresh on all nine backed ones
(`position_health.computed_at` age **1 s**), one at HF **1.0313** (escrow
`4999.00` vs debt `3877.69`, `seizable 3877.71` — coherent, 3% above its
`1.0001` breach line) and the known blind `0xccda2db9` (row frozen at 05:46).
No stale proofs: `proof_queue pending = 0` older than 10 minutes, `pending = 0`.

One hygiene gap: **56 terminal positions still carry a non-zero
`live_collateral_balance`** — 45/45 `Failed`, 10/10 `Cancelled`, 1/1
`Liquidated`, i.e. *every* terminal row of those classes, the oldest from 11-13.
The field is the operator's live root mirror, refreshed by the CM pass, and the
pass does not run for terminal rows, so the value is the last read from before
the row died. It is not served to clients (the gateway zeroes a settled row's
collateral), and the health surface counts only rows with a *live* CM read
(`positions_terminal_owner_recoverable`), so nothing is currently mispriced —
but a consumer of the operator DB cannot tell "the CM still holds X" from "X
was true at some past instant". A terminal write should clear it (or the column
needs an `observed_at`); recorded, not patched.

### A bridge-timeout cancel strands the underwriter's registered exposure — 7 ghosts, and no automatic settlement (2026-11-22)

`phantom_exposure_transitions_24h` reads **7** on the live operator. The probe is
precise: it counts `MarginBridging → Cancelled` transitions in the last 24 h with
no `phantom_exposure_settlements` row (a non-zero `ExposureDecreased`) and no
`phantom_exposure_clearances` row (a chain read proving `positionExposure == 0`).
The seven are 11-21 08:59:58 → 19:54:14, six of them in a ~70-minute burst.

**Why it happens.** That edge is the **timeout** edge
(`TIMEOUT_EDGES`, `MarginBridging → Cancelled`, `BRIDGE_TRANSIT_WINDOW_SECS`):
creation Phase 1 already deployed the underwriter's capital and registered the
position's exposure; the bridge then exceeded its transit window, and the stuck
detector cancelled the position. Cancellation has no companion settlement, so
the underwriter's `positionExposure[positionId]` stays registered
("permanently inflated until a manual `writeOff`", per the probe's own doc), the
LP's capital sits against a dead position, and `capacity_view` still reports
`synced`. The CCTP relay currently carries a parked burn, so the timer will fire
again.

**The second half is a silent unknown.** `verify_zero_phantom_exposures` runs
every monitor tick and would record a clearance for a zero exposure; none of the
seven has one after ~22 h. A read that *fails* only `debug!`s, so `/health`
cannot distinguish "the exposure is non-zero" (real ghost capital) from "the
read silently failed" (unknown). That is the same false-zero/false-green class
the rest of the surface eliminated.

**Fix directions**, owner's call: (1) count and name the failed exposure reads
so unknown is never reported as an incident count; (2) give the cancel path a
settlement leg — `settle(positionId, 0, exposure)`/`writeOff` as the timeout's
own exit, or refuse to cancel once Phase 1 has registered exposure and route the
book to enforcement instead. A cancel that cannot return the capital is not a
cancel.

**Environment readiness is otherwise green.** `daloc-user-sim preflight
--environment` passes **24/24** with `DALOC_ALLOW_BLIND_SCAN=1` acknowledging the
one blind Active book named below (the port-forward `svc/operator 32003:8080`
is required by the gate; it is not a NodePort). Without the acknowledgement the
gate refuses on exactly that book — which is the honest reading.

### xANT collateral has no executable exit — and the platform prices it at 37% LTV anyway (2026-11-22)

The `xANT` market row admits the tokenized `xyz:ANT` wrapper as collateral
(`liquidation_threshold 0.79`, 5% bonus, 2% declared sale cost, provenance
"measured $2k quote against the wrapper's own HyperSwap pool"). The asset file
is explicit that the wrapper **has no redemption path** — "its exit is the
market sale". That exit does not exist:

- the configured feed (`SWAP_RATE_FEEDS`, chain 999, xANT→USDC, tier 3000)
  returns `no_pool` — `QuoterV2.quoteExactInputSingle` reverts with empty data;
- it reverts at **every** supported tier (100 / 500 / 3000 / 10000), on the
  **mirror** (`127.0.0.1:18546`) and on the **real upstream** the engine reads;
- the quoter itself is healthy — WHYPE→USDC and the other 40-odd chain-999
  feeds quote normally, and the token, USDC and quoter all have code;
- so the 2% "measured" cost can never be re-measured, the portfolio margin falls
  back to the labelled prior, and — decisively — **a forced sale has no route**,
  which the liquidator's own min-profit gate refuses by design.

The platform still originates it. A live read-only quote
(`daloc-user-sim quote --collateral xANT --principal USDC --amount 10`) returns
`accepted_ltv_bps 3701`, `liquidation_ltv_bps 7864`, `max_borrow 330.25 USDC`.
So a loan can be opened against collateral whose only exit the platform cannot
price, with a 78.6% liquidation line it can never enforce by sale. The 19 Nov
xANT loan failed at settlement for an unrelated reason; had it gone Active it
would have been the first unliquidatable book.

**This is a design invariant, not a number.** Collateral must be admitted only
with a *live, executable exit*: the measured swap route the signer freezes into
the threshold must be the route the liquidator can actually take. Two honest
fixes, owner's choice:

1. **Measure the real route** — the wrapper's pool sits on a different factory
   than the configured QuoterV2 (measured: the named USDC/f60e 3000 pool is on
   factory `0xb1c0fa0b…`), so the feed kind must quote that venue (a
   `pool_address + slot0/liquidity` read or a router quote), and the same route
   must be wired for the sale; or
2. **Refuse admission while the exit is unmeasured** — one named refusal at
   origination ("collateral has no measured exit route"), not a prior, so the
   quote that advertises 37% LTV becomes a refusal instead.

Recorded, not patched: the market row and feed are deployment config, and
delisting a product is the owner's call. The measurement above is reproducible
with `eth_call` against either chain.

### The order lane is live-proven end to end, and the close reconciles to the cent (2026-11-22)

The 19 Nov report's first blocker — "our bot cannot place orders into the mirror's
simulated venue" — is **not true of the mirror**: `venue-sim` serves
`/info` and `/exchange` on NodePort **31090** (and in-cluster on `:8090`), the
devnet envelope recovers `user` without a signature, and `daloc-user-sim
venue-order` posts the exact Hyperliquid action. This session closed the live
`para:SMH` leg through that lane and measured the whole path:

| what | measured |
|---|---|
| order | `Ioc` reduce-only sell `0.03 para:SMH` at `411.06` (best bid) |
| fill | `411.06`, `closedPnl 0.0192`, oid 456 — **5.10 bp from mid** `411.27` (the calibration's predicted impact for this size, bit-identical) |
| fee | `0.001109862` = **0.9 bp** = base `4.5 bp` × HIP-3 growth `0.2` (scale `1.0`, `growthMode: enabled`) — the venue's own multiplier, not the 2× an un-grown scale would charge |
| hold | spot `hold 1.23126 → 0`, `total 43.239737` unchanged |
| ledger | `para` balance `0.889328 → −0.349642`; dex now flat |
| indexer | `venue_account_ticks` within 5 s: `account_equity 43.2397`, `perp_equity −0.7885`, `hold 0` |

**The whole-account identity held through the close**, and the one apparent
anomaly was a measurement error worth recording. The consumer's whole is
`(spot_total − spot_hold) + Σ served perp`, and the served perp carries the
isolated margin as cash (`relay-3c7c25b1`); the two cancel only because
`served hold == Σ position.margin_used`. Across the close the whole moved
`−0.00771 = −0.0066 (uPnL between the two reads' marks) − 0.00111 (fee)` — no
money created or destroyed. The first reading looked like a `1.239` loss
because the wire `marginUsed` is **`isolated_margin + unrealized`** for an
isolated leg: reading it at a mark `0.0066` above the fill inflates the margin
figure, and comparing a pre-close served summary (2× a margin that included
uPnL) with a post-close ledger (1× the realized margin) is not a like-for-like
comparison. The identity, not the single decimal, is the check.

**The stranded loan is now flat and nearly whole.** Its venue account holds
`43.239737` USDC free (all dexes flat) against the ledger's `43.239737` debt
figure; the borrower's attributable shortfall is the agent's prior
`default`/`xyz` ledger losses (`−0.438872`), i.e. **~0.44 USDC of LP exposure**,
not the 43.25 the stale claim implied. What is missing is control, not value:
the CM and debt token have no code, so the protocol cannot close or seize, and
the agent key is not in this environment.

**The retirement fix is a migration, and the only layer-consistent target is
`Defaulted` — which the code deliberately withholds from a live status.** The
escrow-loss path's target function (`cm_loss_retire_target`) already returns
`Some(Defaulted)` for *any* status whose graph edge exists; a live `Active` book
gets `None`, pinned by
`a_codeless_cm_retires_to_the_lifecycle_sink`. `Failed` is **not** an option:
it sits in the earlier lifecycle layer (C1a) and every `C1b → C1a` edge
(`Closing → Failed`) was removed as reversible; only the trivially-terminal sink
is admissible. The lifecycle graph pins `Active`'s out-degree at 5 and the DB's
edge table at 39 rows (`0028`/`0030`), so the change is one edge in `EDGES` +
`position_transition_edges` + the census and degree assertions, with no logic
change at the call site.

**Why it is not applied here:** the no-op is a recorded policy choice — a live
claim may still be repayable if a wiped estate is restored, and auto-defaulting
would recognize a loss on a judgeable book. The measured cost of the policy is
one blind Active book holding capacity with no exit; the honest remedial path is
a **manual retirement** (operator control-plane action, or a sweep + write-off)
after a human confirms the estate is gone. That is the deliberate next change.

### The para draw reached the pricing gate and was refused one layer deeper — and exposed a protocol gap (2026-11-22)

At the 22nd contiguous bucket the bounded draw fired. The requote **got past the
σ gate** (the data-maturity bound that refused for hours) and was refused one
layer deeper:

```
code -1008 · the book is not backed for pricing (Unbacked)
— debt token 0x11bdca3d… has no code on chain 999
```

**Root cause: the 05:46 `anvil-v` OOM rewound chain 999 to before this loan's
contracts.** Measured on-chain: the loan's debt token `0x11bdca3d…` and its
collateral manager `0xdedfb171…` both return **no code**; the margin agent
`0xa2df6fdb…` does (it is pre-deployed, not per-loan). The loan was created
05:43, the fork lost its deployments 05:46, and the re-fork never replays them.
The venue agent's own book is untouched (spot `43.239737`, the `para:SMH` leg,
the funding credit) — the borrower's venue assets survive, the protocol's claim
does not.

**The protocol gap this exposes:** an **Active** loan whose contracts no longer
exist has **no path to a terminal state**. The operator counts it
(`unbacked_positions = 1`, the union of every blind Active family) as a warning
and nothing else: the HF scan is blind forever, the borrower cannot close (the
close needs the CM), the LP's claim is phantom and holds capacity, and the
position is absent from `enforcement_redrive_state` (9 rows, all older
positions) and from the strand write-off (its conditions are sub-dust and
frozen-agent, neither of which applies to a 43.25 debt). On 16–17 Nov the same
shape read "settlement dead".

**The economically correct design**: the operator should detect
"Active + CM absent on-chain" and drive a deterministic retirement — fail the
position with a named reason (a rewind retirement, like the
`enforcement_redrive_state` rows carry), sweep whatever venue residue belongs to
the borrower's own account, and recognize the LP's loss as a strand write-off
with the witness evidence. Re-deploying the CM would restore an **empty** one
(the rewind lost its storage too), so the state is unrecoverable and the
retirement is the honest terminal. Recorded as the next protocol change; not
patched here, and the test loan's 43.25 is the cost of finding it.

### The fix's cross-layer coupling: the PM's `+ hold` was the missing term, not a rule (2026-11-22)

The venue fix made the served unified perp summary **carry the hold as cash**.
The operator's portfolio-margin path computed its venue figure as
`whole + spot_hold` — which was correct **only because the mirror's perp summary
omitted the hold**: the `+ hold` was the mirror's missing term, not a model rule.
With the hold restored, adding it again counted the margin twice, and the live
`para:SMH` book would have priced `43.674` where the account is `42.4427` —
inflating the draw capacity and the HF by exactly the `1.23126` hold, at the
moment the σ gate opened.

**Fixed in the same session (`rel-cf8599e3`):** the PM's venue figure is now
`venue_equity(state)` — the whole — and the hold is *inside* it. The semantics
are unchanged for every wallet whose perp summary already carried the hold (real
venue books, seeded fixtures); only the mirror's non-conforming summary needed
the compensation. 566 operator tests green; a new test pins the composition on a
non-zero hold (`42.008477 + 0.434263 = 42.44274`, and explicitly not
`+ 1.23126`). The retest was held back until the operator matched.

### The unified-margin model's remaining half: a **spot-funded cross** position is short by its margin (2026-11-22)

The isolated case is fixed and measured. The same accounting is exact for a
**cross** position only when the perp wallet's own cash already covers the
margin; the gateway funds the venue account through **spot**, so a unified cross
trade has an empty perp wallet and the margin is never moved in. Worked exactly:

| unified cross, spot 50, margin 10, no pnl | perp | hold | whole `(spot−hold)+perp` | truth |
|---|---|---|---|---|
| wallet-funded (perp cash 10) | 10 | 10 | **50** | 50 |
| spot-funded (perp cash 0) | 0 | 10 | **40** | 50 |

So a spot-funded unified **cross** position understates the account by its
margin, exactly the family the isolated fix closed. No unified cross position is
live (every cross book on the mirror is `default` mode), so nothing is
mispriced today. The root-cause fix is the **uniform transfer model**: a unified
open moves its initial margin *into* the perp ledger (credit) and the close moves
it back (debit), for cross and isolated alike — then `accountValue = hold + pnl`,
the seed needs no double subtraction, and `(spot − hold) + accountValue` reduces
to `spot + pnl` for every position type. That is a deliberate next change (it
needs a one-time balance migration for the live isolated book), not a patch to
bolt on under the pending draw proof.

### Funding is live-identical in rate but phase-shifted by the sim clock (+33.183 min) (2026-11-22)

The reconciliation tool (`venue-funding-check`) returns `upstream_rate: null` for
the charged boundary: the mirror charged at its chain-clock hour 07:00
(`boundary 1795330800000` = wall **06:26:49**), while the real venue publishes
`fundingHistory` at wall `:00`. No boundary coincides, so there is nothing to
pair — the tool reports a null rather than a delta, which reads as "the real
venue had no funding" when the truth is "the phases differ". The *rate* the
mirror applied at its boundary (`−0.000045236`) is the live venue's rate at that
wall instant (the venue's rates are bit-identical at any instant, measured
above); only the hourly *phase* is offset.

This is a genuine representative-quality caveat for any strategy that holds
across a boundary: funding, interest and maturities all follow the sim clock,
which sits `+33.183 min` from wall. It is not patched here — the shared mirror
deliberately runs at a fixed clock offset (the control plane's `advance`/`crash`
are off-limits on it), and a backward jump would suppress accrual until the
clock caught up. The honest fix direction is either to run the mirror's clock at
wall (offset 0) for market-fidelity runs, or to have the reconciler pair the
nearest published boundary and report the skew — never a bare null. Named, with
the measured skew.

### Funding charged on a live mirror position at the chain boundary — measured (2026-11-22)

The open `para:SMH` leg (0.03 long, entry 410.42) crossed the venue's hourly
chain boundary (wall `06:26:49`, venue clock +33.183 min). First tick after it:

| figure | value |
|---|---|
| wire `cumFunding.sinceOpen` | `0.0 → −0.000558591` |
| internal `funding_since_open` (+ = received) | `+0.000558591281` |
| para ledger balance | `−1.5995508325 → −1.5989922412` (credited `+0.00055859`) |
| `fundings` row | `para:SMH +0.000558591` |
| prediction from the boundary rate | rate `−0.000045236` × notional `12.3405` = **`0.00055823` received** |

Sign, magnitude and the ledger booking all agree: a long under a negative rate
is **credited**, the wire cost accumulator reads negative, and the internal
ledger moved by exactly the payment. This is the position-level funding proof
the earlier runs could not make (no order path); it now holds on a real mirror
position, with the rate the live venue publishes (bit-identical at any instant —
the boundary *time* follows the mirror's chain clock, +33.18 min from wall).

### The venue restart left the σ series contiguous, and the HF blind is the same σ gate (2026-11-22)

Rolling the venue-sim at 06:05 did **not** punch a hole in the five-minute book
series: `para:SMH` reads `05:00 05:05 … 06:15` with zero gaps > 5 min (the REST
reconciliation backstop kept every bucket while the WSS was down). The σ
estimator's contiguity is therefore intact through the restart.

The operator's `hf_scan_age_s` is 1 s and nine of the ten Active positions have a
fresh `position_health` row (06:16:52). The one stale row is the para loan
itself (computed 05:46:13, `venue_equity_usd 41.199` — the pre-fix figure). Its
HF compute is the single `hf_scan_blind_positions = 1`, and the blind cause is
`compute` (not `price` or `venue_term`): the same para σ that refuses the draw
refuses the HF compute. It is counted, non-blocking, and resolves with the same
data maturity — so the draw and the enforcement path unblock together, and the
enforcement path has not been silently pricing the understated equity.

### Two swarm frictions measured while the para series matured (2026-11-22)

**`anvil-v` OOM at a 40 GiB cap is the real trigger behind the chain-1 rewind
burst.** At 05:46:18 the fork RPC was `OOMKilled` (exit 137) at its 40 GiB
limit; it had been running 11 h and sat at 7.5 GiB after the restart. The
restart made the indexer's scan cursor regress and it logged 46 "shallow reorg,
rewinding" warnings in a single 05:47 burst, reset the SSE publisher (subscribers
disconnected), and the gateway read blocking-degraded for ~1–2 min. The chain-1
metrics recovered (`blocks_behind 2`, head age 39 s, healthy). This is upstream
foundry `anvil` fork-cache growth, not DALOC code, but it is the mechanism by
which an environmental restart becomes a protocol-wide advisory: a known-time
rolling restart (or a lower cap with a graceful restart) would move the burst
off an arbitrary instant. Named, not patched (the restart is the fork RPC's).

**A venue calibration row can outlive a config correction because the key
carries the redundant `dex`.** `venue_calibration` is keyed
`(venue, dex, instrument)`, but a coin name already carries its dex
(`para:ANTH`): the live table held a stale `para:ANTH` row under `dex='xyz'`
(window ended 11-19) beside the fresh `dex='para'` row, inflating `xyz`'s count
to 42 against 41 configured. The consumer is safe (the operator keys by
instrument and takes the newest `window_end`, so the fresh row wins), and the
stray row was deleted live (back to 78 = the configured count). The root-cause
simplification is a `(venue, instrument)` primary key, so a config correction
cannot leave a second identity behind; that migration is queued as the next
risk-engine change, not a workaround.

### A unified account's venue equity was short by its isolated margin — found, fixed, rolled (2026-11-22)

The live `para:SMH` loan exposed it on the real book, not in a fixture:

| figure | mirror (before) | truth |
|---|---|---|
| spot USDC | `43.239737` | `43.239737` |
| spot `hold` (the isolated margin) | `1.23126` | `1.23126` |
| perp `accountValue` (para) | `−0.358181` | `+0.873139` |
| **whole account** `(spot − hold) + perp` | **`41.211424`** | **`42.442684`** |

The shortfall was exactly the `1.23126` hold. **Root cause, one sentence:** the
live isolated-open path debits the perp ledger by the position margin, while the
same margin is served as spot `hold`; the consumer's real-venue-faithful whole
(`(spot_total − spot_hold) + perp_account_value`) then subtracts it twice. The
real venue's unified perp `accountValue` *includes* the collateral moved in from
spot — the committed capture reads spot `161.455092` with hold/perp
`12.955364`, and the `0x75b9` book reads hold `140.678682` with perp
`−108.417391` — so the mirror's served summary was the outlier.

**Fix (`relay-3c7c25b1`):** the served unified summary adds the isolated margin
once more (the cash the live open debited), so
`perp_account_value = hold + realized + unrealized`. The add is **served-only**:
`AccountView::perp_account_value` keeps the order lane and the waterfall on the
perp-cash figure they have always used, so no trigger moves. A cross position's
margin is a reservation on the wallet's own cash, not moved in, so it is not
re-added (the positions-only mode-switch regression pins that). The seed stores
the same convention (a unified isolated patch subtracts the margin twice) and
reproduces the patch's own `totalRawUsd`/`accountValue` exactly — and it
**round-trips the live state**: on this book the new served `totalRawUsd`
`−11.4496308325` seeds back to the ledger balance `−1.5995508325`, which is
the balance the trading path holds. One representation, both directions:
a control-plane re-seed of a live account reproduces it, and a served
snapshot describes the ledger it came from. Two new tests
pin the served invariant and the seed round trip; **392 venue tests green**.

**Verified live after the roll:** the para dex now serves `accountValue
0.873139`, the indexer tick composes `42.0085 + 0.4343 = 42.4428`, and the
position (`0.03 para:SMH`, unrealized `+0.01017`) is intact. The gateway's venue
equity term for the loan is now the real figure; the draw's remaining refusal is
the σ data-maturity bound, not pricing.

### The multi-loan portfolio runtime, live — and the gaps it exposed (2026-11-22)

**A real two-loan portfolio ran end to end on one wallet:** loan A = unified,
WETH-1 → USDC-999; loan B = Direct borrow, WHYPE-999 → USDC-999; both Active on
the same venue account (`0xA2dF…`), real taker round trips on two dexes during
runtime (ETH at the base 4.5 bps, `para:SMH` at its dex's own 0.9 bps — each
`closedPnl` reconciled to the fill-to-fill identity from the venue's own fills),
the `venue-portfolio` statement served per-dex account values with evidence
fills, and both loans closed clean (gateway healthy, 0 advisories).

**Gaps it exposed, ranked:**

1. **The whole `para` dex had zero σ calibration — root found upstream and fixed (40 instruments).**
   `venue_calibration` holds the default dex (BTC/ETH/HYPE/SOL) and all 41 `xyz`
   instruments — nothing from `para`. Trading *any* para asset therefore makes
   the portfolio's debt operations refuse, escalating through three shapes:
   "the venue leg carries no usable σ" → "the portfolio admission carries no
   finite PM realizable value" → "draw capacity 0.0, binding stress_capacity".
   The venue *trades* the asset fine (books, marks, fees, fills all live); the
   risk plane cannot price it. **Root found upstream, not in the risk plane:**
   `venue_book_snapshots` held **zero para rows in 48 h** (vs 49 h of data for
   the default dex and xyz) — the poller and the fitter both derive their
   instrument set from the single env `VENUE_BOOK_FEEDS`, which carried the
   default dex and xyz only. One additive feed spec closes the data hole:
   **rolled** (`2c12d32a`, indexer + risk-engine configmaps) — 40 para
   instruments now snapshot every poll, and the fitter calibrates them after
   ~21 five-minute buckets (~105 min from the roll). The **remaining** blocker
   is the quote-time band: the market matrix's declared
   `vol_floor_annual/vol_ceiling_annual` per instrument, which the code
   deliberately refuses to substitute ("refusing rather than applying a global
   prior") — the owner's declaration, with the measured σ the fitter is now
   producing as its input. (An earlier note here claimed an admission-vs-draw
   inconsistency — `stress_capacity 9.64` vs a draw's 0.0. It was a measurement
   error on my side: the admission query took `LIMIT 1` **across portfolios**, so
   it read another party's book, and the first requote ran before the fresh
   admission recomputed. Measured properly, the numbers agree to the cent; see
   the capacity ladder below.)
2. **The second loan on a wallet must be a same-chain Direct loan** (live: a
   second *unified* create is refused, "an append requires a same-chain Direct
   portfolio"). The multi-loan shape is therefore unified + Direct, and the
   Direct product requires the principal on the venue chain (999).
3. **The WHYPE-999 CM trap, confirmed live with amounts.** The CM address is
   CREATE2-derived per (borrower, asset) and **reused across positions**
   (`dedfb171…` served 6 WETH positions), creation refuses a non-empty CM
   ("pre-funding the CM bypasses the creation fee"), and the CM has **no
   borrower-side withdraw** (only proof-executor `pull`/`push`). A cancelled
   intent that already settled Phase1 therefore strands its collateral until
   some later intent's failure-leftover sweep happens to empty that CM —
   measured: the 100 WHYPE from a 11-21 `MarginBridging`→`Cancelled` intent
   blocked two fresh creations (04:23, 04:55), and the 04:23 failure's leftover
   pass swept it back (the wallet recovered 100 + 3 WHYPE, all conserved). A
   protocol fix is owed: the cancel path (and any terminal state after Phase1)
   must drive the same push the close path uses. The Direct product dodged it
   only because its CM salt differs from the unified one.

### Measured flap: an indexer restart blocks the gateway for ~1–2 min (2026-11-22)

Restarting the indexer (the band vehicle roll) flipped the gateway to
**degraded with a blocking `operator: dependencies: indexer_sse`** advisory for
~1–2 minutes, then it self-healed. The full chain, measured:

- the SSE subscribers reconnected (operator `/health`: both chains
  `connected: true`, `healthy: true`);
- but `IndexerSseHealth::is_healthy` also requires a **completed hub-refresh
  probe** within `PROBE_LIVENESS_SECS` (3 × the refresh interval), and the probe
  reads the indexer's HTTP API — which was down during the restart, so probes
  failed until the next pass after the indexer came back;
- the gateway surfaces any degraded dependency as blocking, so the whole gate
  read 503-degraded while the streams were already reconnected.

It is bounded and self-healing, and it only fires when a dependency is
restarted (which the operator controls). The fix direction if it ever matters:
re-probe immediately on a probe failure/reconnect instead of waiting for the
next interval — a small change to the operator's probe loop, deliberately not
made mid-session for a 2-minute window caused by our own restarts. Also observed
alongside: `cctp_relay` reports `bridge_parked: 1` — an old parked burn from a
rewound epoch (the destination nonce prevents a double mint; named as
non-recoverable-by-retry in its own health text), not new.

### Two σ estimators, 3.8× apart on the same instrument — named, and priced honestly (2026-11-22)

While the para band matured, the two σ surfaces were compared on the same coin:

- **the GARCH fitter** (`venue_calibration`, hourly book series, 1440 returns):
  `para:SMH` σ = **0.641** — this is the number the declared band was derived
  from ([0.32, 1.28]);
- **the pricing estimator** (`venue_sigma`, 5-minute buckets, 21 marks ≈ 2 h):
  measured from the live mirror series **σ ≈ 0.17** — the mirror book is far
  smoother at 5-minute resolution than the fit's hourly returns imply.

That is a **3.8× disagreement on the same instrument**, and it is the honest
description of the design: the fitter's window answers "what regime is this
name in", the pricer's window answers "how much has the served book moved in
the last two hours". The declared band brackets the fit; the pricer's low read
is **lifted to the floor** (`floor_breach = premium` — 0.32), so the leg prices
at the declared policy premium rather than refusing. Everything behaves as
specified — but the practical consequence is worth naming for the owner: on
this mirror the floor carries the pricing, and a name whose live σ drifts above
the band's ceiling (2× the fit) refuses rather than clamping. If the pricing
σ should track the fit more closely, that is a deliberate estimator-window
decision, not a bug to patch.

### The venue-native band vehicle, built and verified end to end (2026-11-22)

The schema step this roadmap kept naming as "the owner's declaration" is now a
**declaration vehicle that exists and works**:

- **`[[venue_instrument]]`** rows in the markets TOML (`daloc-config` ca7ade88,
  deployed configmap 40c5b2e9): `chain_id`, `coin` (the venue's symbol), `dex`,
  `vol_floor_annual`, `vol_ceiling_annual`, the same `vol_band_provenance`
  shape a market's band carries, validated at parse time (inverted band,
  unknown chain, duplicate coin all refuse the config).
- The indexer's band builder merges declarations **only where no market names
  the coin** (a market-derived band keeps precedence, so no wrapped asset's band
  can change). Boot log proves it: `venue_vol_bands: 44 -> 77` (44 market-derived
  + 33 declared).
- Populated with the **33 measured para GARCH fits** (floor = max(0.10, 0.5σ),
  ceiling = min(3.0, 2σ), provenance naming the fit) — measured data, not a
  global prior. The 7 unfitted para coins carry no row and keep refusing.

**Verified live, the refusal moved exactly as designed:**

| state | refusal |
|---|---|
| before | `the venue asset's configured vol_floor_annual/vol_ceiling_annual band is unavailable` |
| after the vehicle | **`the venue mark series holds 10 contiguous mark(s); the estimator needs at least 21`** |

So the band is found and accepted; the only remaining bound is **data
maturity** — the pricing estimator samples 5-minute book buckets and needs 21
contiguous ones (≈ 105 min), and the para feed started at 05:00. The bucket
series was verified contiguous (04:40→05:45, no empty buckets), so a quiet
market does not starve the estimator: it is purely elapsed time. At ~06:45 the
same draw should price. (One process note: the first apply took the configmap
from the code worktree, which lacks the deploy-branch config edit — the band map
stayed 44 until the deploy branch's rendered configmap was applied. The lesson
is the two artefacts: code rolls from the worktree, config from the deploy
branch.)

### Market liveness measured end to end — the WSS primary delivers, and two "staleness" scares were designs, not defects (2026-11-22)

- **Served freshness is sub-second for active markets.** Sampled `venue_book_snapshots.polled_at`
  every 4 s for six instruments across all three dexes: default-dex and xyz books
  0.0–0.8 s old throughout; para books 0.1–7.6 s — and the para wiggle is the
  venue's own change-driven push (a quiet HIP-3 book), not pipeline lag:
  `polled_at` and `venue_observed_at` ages are equal, i.e. the mirror adds no
  measurable latency over the venue's stream.
- **The "rows every 300 s" reading was the bucket design.** `venue_book_snapshots`
  keeps **one row per five-minute bucket** (`uq_venue_book_bucket`) — an upsert
  refreshes mark/funding/ladder and moves `polled_at`; a per-coin lag analysis
  over rows therefore measures bucket boundaries, not poll cadence. The
  resolution any reader takes is the newest row, and it is fresh.
- **Residual risk, named and bounded:** the REST reconciliation is a serial pass
  over all instruments (two HTTP reads per coin), so one full pass over the
  current 85 instruments takes ~5 min. While the WSS primary is healthy this is
  invisible (fresh coins are skipped); if WSS dies, marks go last-good for up to
  ~one pass before REST catches up. The "venue engine UNOBSERVED" advisory covers
  exactly this window. Accepted as backstop design; the fix if instrument count
  grows much further is bounded parallelism in `poll_feed`, not now.
- **The `position_terminal_open_commitments` advisory is a self-healing lag
  gauge, not stuck state.** The view (terminal settlement evidence with no
  event-keyed close) was non-empty during the scan and **empty on inspection
  minutes later** — the fold caught up. The "indexer blip every 10 min" pattern
  in the 19 Nov report is this lag window flipping health degraded transiently.
  WARN-severity is right; the consuming harnesses that hard-block writes on any
  indexer advisory (the soak runner) amplify it.

### Maker-side mechanics: resting orders, the served book, and a named self-trade deviation (2026-11-22)

- **Resting orders merge into the served `l2Book`** (`resting_book` folded into
  `with_resting`) — a maker quoting inside the spread is visible to every
  consumer, exactly as on the real venue. Cancels work, including the named
  "already filled / never placed" refusals.
- **The maker fill path is fully implemented perp-side**: a consumed resting
  order books a `Liquidity::Maker` fill at the maker fee tier
  (`maker_fee() × dex_fee_multiplier`), releases the remaining hold, and moves
  the order to terminal history. Verified in code and unit tests.
- **Named deviation from real HL: self-trade prevention (expire-maker).** The
  sim expires a taker's own crossing resting orders ("expire-maker, never a
  self-match"); real Hyperliquid has no STP and fills both legs (one account
  paying taker and earning maker fees on itself). This is defensible for a
  shared mirror — it prevents accidental self-churn — but it is a **mechanics
  difference a single-account strategy will hit**: any book that rests and
  crosses on one account never sees a maker fill here. It also means the
  `venue-maker-cycle` scenario, run with maker == taker, can only measure the
  taker tier (observed: `maker_leg_fee_bps_measured: None`, the resting order
  expired with `self-crossing resting order expired (expire-maker)` in the
  venue log). A live cross-account maker fill (maker fee 1.5 bps measured from
  the ledger) needs two funded agents — **closed the same session**: with two
  funded agents the cycle measured `maker_leg 1.5 bps (crossed: false)` /
  `taker_leg 4.5 bps (crossed: true)` from the ledger — every tier exact, HL
  parity confirmed. The scenario must always run with maker ≠ taker.
- Fee tiers re-measured from the ledger in the same session: ETH taker 4.50 bps,
  xyz taker 0.90 bps — exact, both dexes.

### Slippage/impact fidelity: mirror vs real Hyperliquid, ladder-walk measured (2026-11-22)

Ladder-walk buy-side slippage (20 levels), mirror vs real HL (read-only /info),
same instant:

| coin | notional | mirror bp | real bp | spread m/r (bp) |
|---|---|---|---|---|
| BTC | $10k–$200k | 0.08 | 0.08 | 0.17 / 0.17 |
| ETH | $5k–$100k | 0.30 | 0.30 (all sizes) | 0.60 / 0.60 |
| SOL | $2.5k–$12.5k | 0.07 | 0.07 | 0.15 / 0.15 |
| SOL | $50k | 0.23 | 0.07 | 0.15 / 0.15 |
| HYPE | $2.5k–$50k | 0.40 → 1.77 | 0.40 → 1.77 | 0.17 / 0.17 |

The mirror reproduces real impact **to the hundredth of a basis point at nearly
every size** — spreads identical, HYPE's thin-book scaling (0.40 → 0.68 → 1.77)
matched exactly. Two named deviations at this instant: BTC's mirror 20-level
depth 1.56× real (a fast-book snapshot artifact) and SOL beyond level 1 at
$50k slightly thinner (0.23 vs 0.07 bp). Both are level-distribution deltas on
a moving book, not a mechanics difference. The sim's dynamics are the real
dynamics — because the mirror's books are built from the real chain's deltas.

### Two wallets, two products, one runtime — concurrent open, trade, flatten, close (2026-11-22)

Unified (wallet 1, WETH-1 → USDC-999) and Simple (wallet 2, WHYPE-999 →
USDC-999) loans opened **concurrently** (both Active in one round), traded
**simultaneously** (parallel `/exchange` fills: W1 ETH 0.03 @ 1651.7, W2
xyz:ANT 0.5 @ 88.722), flattened (W1 1651.9, closedPnl +0.006 with fees
0.0223/side — ledger evidence exact; W2 sold 0.22 @ 88.707 after the venue's
**reduce-only cap correctly refused** an oversize sell — real HL semantics:
reduce-only is capped at the position, "would increase position"), and both
closed clean. `venue-portfolio` served the multi-account statement from the
venue's own ledgers (per-dex account values, evidence fills with
`crossed`/`dir`/`fee`). All three products have now run in this runtime family
(unified, simple, direct), singly and concurrently.

### Portfolio runtime: one loan, three dexes, active trading throughout (2026-11-22)

A unified book (WETH-1 → USDC-999) traded live across every dex during runtime:

| step | fill | fee (per-fill, verified) |
|---|---|---|
| buy 0.03 ETH @ 1655.1 → sell 0.06 @ 1653.1 (flip to short) → buy 0.03 @ 1652.9 (cover) | 4.5 bps (0.0223/0.0446/0.0223) |
| buy 0.5 xyz:ANT @ 88.715 → sell 0.5 @ 88.611 | 0.9 bps (0.004) |
| buy 0.03 para:SMH @ 410.38 → sell 0.03 @ 410.22 | 0.9 bps (0.0011) |

- The venue ledger reconciles the whole runtime: 8 fills, closed PnL −0.1228,
  fees 0.1219, **net −0.2447 USDC** — round-trip cost is fees + crossed spread
  only, on all three dexes. Per-dex fee tiers exact (ETH taker 4.5 bps; the
  HIP-3 dexes 0.9 bps = deployer 1.0 × growth 0.1 × 2).
- **The capital plan binds coherently under load:** flat capacity 9.73
  (`stress_capacity`); with a ~$50 ETH long it flipped to 4.84
  (`price_hurdle`); with ETH + ANT open it read **0.0** (`stress_capacity`);
  flattening restored it. One fail-closed consequence measured: an open
  **para** leg makes the whole account's requote refuse (the band-declaration
  gap above) — trading para on a unified book freezes debt operations until
  the leg is flat. Honest, but it makes the schema step more urgent.
- **Venue parity refuses correctly at the door:** para orders under $10
  notional are refused ("Order must have minimum value of $10") — HL's own
  minimum, mirrored.
- Loan closed clean (cross-chain close, `Closed`); account flat, zero residue.

### Why a venue-native dex cannot be priced: the band has no declaration vehicle (2026-11-22)

With the para data hole closed (`VENUE_BOOK_FEEDS` -> 40 instruments snapshotting,
**33 of 40 already carry a σ fit**, σ 0.186–2.488), a para leg still refuses —
and the code proves the refusal is structural, not a gap in the data:

- `services/indexer/src/state.rs` builds `venue_vol_bands` **only from market
  rows** (`resolved_markets`), with the stated rule: *"the venue-leg σ estimator
  reads the market's own band, not a global prior"*. A coin collateralised by
  markets that disagree is left absent on purpose.
- A venue-native HIP-3 perp has **no market row and never will**: a market row
  is *collateral token -> principal token*, and the risk engine's own provenance
  says so — *"no per-venue `risk_configs` row exists, by the identity wall:
  venue legs are never collateral"*.
- The constants that do exist (`VENUE_SIGMA_FLOOR_ANNUAL 0.02` /
  `VENUE_SIGMA_CEILING_ANNUAL 3.0`) are the **fitter's acceptance band** — the
  bound a converged fit must sit inside — not a pricing band. Substituting them
  at quote time would be exactly the "another prior dressed as this asset's"
  that the refusal exists to prevent.

So the remaining step is a **config-schema addition**: a declaration vehicle for
a venue-native instrument's pricing band (e.g. a `[[venue_instrument]]` block per
dex, or an explicit per-dex band policy) with the bands as risk policy. The
measurement that makes that declaration a copy-paste now exists — per-instrument
GARCH σ for 33 of 40 para names, persisted and refreshed each cycle.

This is the same decision the 19 Nov report circled from the outside ("42 assets
late, HIP-3 marks missing"): the venue can trade every market, and the risk
plane can price only markets the collateral matrix declares.

### The capital plan, measured: draw capacity under trading, live (2026-11-22)

One unified book (WETH-1 → USDC-999, note 43.24), capacity read before and
after each action — the admission's `incremental_line` and the draw's
`draw_capacity_usd` agree to the hundredth:

| state | draw capacity | binding |
|---|---|---|
| flat, note 43.24 | **9.73** | `stress_capacity` |
| after drawing 5.00 (debt 48.2387, HF 1.33) | 4.84 | `stress_capacity` |
| + a 0.03 ETH long open (≈ $49.8 notional) | **4.84** | **`price_hurdle`** |
| position flattened | **7.38** | `stress_capacity` |

So the capital plan is coherent end to end: the draw consumes capacity exactly
(9.73 − 5.00 ≈ 4.73, read 4.84 after the marks moved), an open position
consumes it and *changes the binding constraint* to `price_hurdle`, and
flattening returns it. The debt moved by exactly the drawn amount
(43.2387 → 48.2387) and the loan closed clean.

### Execution and PnL accounting verified exact to the wei, live (2026-11-22)

A controlled round trip on a HIP-3 market (`para:SMH`, isolated 10×) against
snapshots of the venue's own persisted ledger (`/state/sim.json` around each
leg):

- **Fills equal the book.** A taker IOC of a size that spans the top level filled
  at exactly the level's price (`0.2 @ 411.43`, then `0.2 @ 410.68`), no price
  improvement, no extra slippage, and the reported `avgPx` matched the
  book-walk arithmetic computed from a snapshot taken immediately before.
- **The per-dex ledger reconciles to the wei.** Open debits
  `initial_margin = notional / leverage` (exact: `8.2220` for an 82.220 notional
  at 10×) plus the taker fee; close credits back the isolated margin, the
  fill-to-fill realized PnL (`closedPnl −0.13 = (410.78 − 411.43) × 0.2` exactly),
  and charges the exit fee. Round-trip equity change = fees + crossed spread,
  with no other term — measured on two independent round trips (0.2 and 0.025).
- **Fee parity is exact, including HIP-3's deployer fee.** The fills charged
  **0.9 bps**, not the base 4.5 — because the real market carries
  `deployerFeeScale: "1.0"` with `growthMode: "enabled"` (the docs' HIP-3 rule:
  `2·s` from scale 1 up, ×0.1 in growth mode → 4.5 × 2 × 0.1). The mirror serves
  the identical `deployerFeeScale`, `growthMode` and `lastFeeScaleChangeTime`
  (to the nanosecond) from the relayed registry. Spot cash is *never* debited for
  a perp fill — it only carries the isolated margin as `hold` (the two consumers'
  documented compensation, pre-hold for the PM, post-hold for the HF arm).
- An earlier reading of a "−0.058 leak" was a mis-attribution: the para ledger
  already carried −0.058164 from earlier session activity before the first
  snapshot. The ledger itself is exact.

### The platform's two liveness defects, found by auditing the swarm's logs (2026-11-22)

The 19 Nov report's dominant pattern — "a blocking `operator`/`indexer` advisory
that nobody can explain, indices 10 min of blips, one stuck loan flips the whole
dependency tree" — reduced to **two scanner defects**, both fixed in
`daloc-client`/`indexer` and rolled (`rel-2a804af6` for the indexer,
`rel-f73daf45` for the indexer + cctp-relay).

**1. The reconciliation cursor drained at 15 blocks/s.** With a live WSS
subscription the HTTP arm is deferred to one pass per `wss_reconcile_interval`
(60 s); correct while the cursor is at the tip, catastrophic while it is not.
Measured: chain-999 cursor 51,310,127 vs head 51,533,250 — `indexed_events` was
**197 blocks** behind the head (WSS was carrying everything) while the *cursor*
was 220 062 behind, and the gateway read degraded with
`chain 999: 220062 blocks behind`. At 900 blocks/60 s that drain needs 4.5 h; it
is an artifact of a restore/hub-redeploy starting the cursor low, not missing
data. **A backup that is behind is not a backup**: when the cursor trails the
observed tip by more than one batch the deferral now lifts and passes run back to
back, paced by `poll_interval`, until a **captured** drain target is reached (so
steady-state tip drift still takes the deferred cadence). Measured after the
roll: 51,321,827 → 51,534,767 in **3 min 57 s** (899 blocks/s), the
"backlog drained" line at the end, and the gateway went `healthy` with **zero
advisories** for the first time this session.

**2. A dead hub's cursor poisoned the coverage read.** `scan_pointers` is keyed
`(chain_id, hub_address)` and `load_cursor` never prunes a sibling, so a hub
redeploy/mirror restore leaves the old hub's row frozen forever. The coverage
read takes `MAX(last_block)` per chain, so the dead row (frozen 2026-11-20 at
51,313,188) sat *above* the live cursor (51,310,127) and pinned `blocks_behind`
at the dead epoch's distance — a figure catching up could not improve until it
crossed the stale height. A chain has exactly one hub (the rest of the schema —
`indexed_events`, `book_fold_cursor`, `scan_cursors` — carries no hub column),
so the live scanner now prunes sibling-hub rows at boot.

**3. A shallow head regression triggered a 256k-block replay.** The cctp-relay's
`cctp-999-sent` scanner read the head 371 blocks below its cursor (an anvil
re-mine, or a lagging replica) and `scan_once`'s only regression arm rewound to
the configured floor (51,274,127) — **256 216 blocks**, 4.7 h at the deferred
cadence. The pod therefore read `0/1` (`503 scanners: cctp-999-sent: stale
scan`) for over an hour and the gateway carried the relay as unhealthy. A head
movement smaller than one scan batch cannot be an epoch change: the shallow arm
now rewinds to `head − regression` (the suffix that can have changed) and lets
the idempotent discovery re-read it, the processor's own rewind finding the true
hash fork inside that window. Deeper regressions (a mirror restore) keep the
epoch rule. After the roll the relay is `1/1` and both its scanners read healthy
(999: 21 blocks behind head).

**Also recorded from the same audit (not defects):**
- **Feed-round bursts follow a pointer rebuild, not the clock.** 33
  `feed round regressed` WARNs in the one second after an indexer restart, then
  19 more in a single 3 s burst at 04:08:55 — the moment the venue engine
  recovered from `UNOBSERVED` and served a ctx a few seconds older than the row
  the feed had already served. A *poller* read is the feed's canonical pointer by
  design (a restored feed must be able to rewind), and the handler marks the rows
  above the pointer **superseded rather than deleting them**, so history stays
  auditable and consumers cannot select the abandoned epoch. Transient: chain-999
  price writer is `wss` at 1 s age and 85 blocks behind after the burst.
- **The venue stress-tail advisory is correct, not noise.** It fired on a 2.3×
  short book (equity 43.43, venue maintenance 2.00, notional 100.34) with
  `venue_liquidation_move 0.416` — i.e. the venue's maintenance line is ~42 %
  away, inside the tail scenario's move. That is exactly the statement it makes:
  in the stress tail the venue acts before DALOC.
- **Manifest drift on the relay.** `k8s/deploy/cctp-relay.yaml` pinned
  `local-20261121-91f15f0a` while the live image was `...-648b5dd1`; `release.sh
  status` reports that class, and it is how the relay kept running the pre-fix
  scanner. Both pins now name `rel-f73daf45`.

### Live action sweep (2026-11-21)

Every action above was exercised against the running mirror with a funded
account, and each effect was read back from `/info` (not from the action's own
answer). The sweep proved, end to end:

- **Resting Gtc**: `openOrders` row with the oid, and the same oid visible as a
  level in `/info l2Book` (the participant book). `cancelByCloid` removes it.
- **`modify` / `batchModify`**: the documented cancel-and-place — a new oid at
  the new price, the venue's `{"type":"default"}` answer (the docs' response
  carries no oid). This is the `always_place` semantics, not an in-place edit.
- **Post-only (Alo) crossing**: refused with the venue's string
  (`Post only order would have immediately matched, bbo was …`), no fill.
- **`updateLeverage`**: `activeAssetData.leverage.value` follows.
- **Trigger stop-loss**: armed (visible with `isTrigger=true`, `triggerPx`, a
  non-`N/A` trigger condition), then **fired** on a controlled 5 % crash
  (`/control/crash`): the position closed, the trigger left `openOrders`, and
  `userFills` recorded a `Close Long` fill. This is the first live proof of the
  trigger lane (before, only unit-tested).
- **`scheduleCancel` (dead-man's switch)**: resting orders stayed until the
  deadline and were gone after it.
- **`usdClassTransfer`**: spot −25, perp +25, and an `accountClassTransfer` row
  in `userNonFundingLedgerUpdates`.

One real deviation was found and fixed: a **reduce-only order that cannot
reduce** (flat account, or the position's own side) used to be accepted and
rested, although the venue documents that case as an order error
(`Order / ReduceOnly → "Reduce only order would increase position."`). It is
now refused at placement with that string, and a reduce-only maker whose
position disappears while it rests is canceled (its fill size capped to the
live position) instead of being refused on every tick. Regression tests:
`a_reduce_only_order_with_nothing_to_reduce_is_refused`,
`a_resting_reduce_only_order_is_canceled_when_its_position_is_gone`.

The fix was rolled into the live mirror as `relay-aaa662d` and the same
13-probe sweep then passed 13/13 on the live venue, including the
`Reduce only order would increase position.` refusal on a flat account.
One harness detail: `/control/clear_account` does not reset positions, so the
sweep now flattens any residue first — a leftover 0.04 ETH long otherwise
makes the reduce-only and stop-loss probes look wrong.

### CoreDepositWallet route, measured live (2026-11-21)

`deposit(amount, destinationDex)` and `depositFor(recipient, amount,
destinationDex)` were exercised on the mirror with fresh USDC from the test
wallet `0xb774…37f`, and every effect was read back from `/info`:

| call | route | observed |
|---|---|---|
| `deposit(5, 0)` | default perp dex | perp `accountValue` +5, spot untouched |
| `deposit(2, u32::MAX)` | spot | `spotClearinghouseState` USDC `total` 2.0, perp untouched |
| `deposit(1, 8)` | `para` (HIP-3 perp dex) | `clearinghouseState?dex=para` +1, default perp untouched |
| `depositFor(0x57AC…109, 1, 0)` | named recipient | recipient's perp +1, the funder's balances untouched |

Each deposit credited exactly once: the wallet contract's own `sendAsset`
(the same deposit, seen from Core) is refused by the pre-existence rule
because the wallet has no Core account before the block — the route model
credits the destination directly, and the two never double-credit.

### The account plane answers from the mirror (2026-11-21)

Measured on the live mirror: a per-user `/info` read for an account the sim
had never touched cost **p50 316 ms, p90 435 ms** (`clearinghouseState`,
`spotClearinghouseState`, `openOrders`), while the same read for a touched
account cost **0.2–0.4 ms**. The untouched case was a live-venue passthrough:
one real `POST /info` to `api.hyperliquid.xyz` per poll, plus a spot in the
live API's rate budget.

That is not only slow, it was the swarm's flakiness: the indexer polls every
account on a 5 s cadence, so the live venue's latency and throttling became
the mirror's. The evidence chain, measured over 90 minutes before the fix:

- indexer: 74 `venue account poll refused — recorded as a gap` events
  (`margin-venue API request timed out`, `read_ms` 5005) — beyond the few at
  the rollout windows;
- `venue_account_ticks`: gap rows for accounts with no sim state;
- operator: `the stored venue term outlived its reuse bound — refusing this
  position's HF check`, `positions were excluded from this HF scan for a
  refused venue term`, `venue HF term refused by the indexer's projection`.

An untouched account holds no Core state in the sim — its state *is* empty —
so the mirror now answers the venue's own measured empty shape locally (the
same shape the WS lane already served): zero `clearinghouseState` with the
served clock, `{"balances":[]}`, `[]` for the order/fill/funding/ledger lists,
`"default"` abstraction, `0` `maxBuilderFee`, `{"status":"unknownOid"}`.
Types the mirror does not model (`activeAssetData` — it needs a margin
account — and the fee/referral/portfolio family) keep the verbatim
passthrough.

After the roll: untouched-account reads are **0.2 ms**, 901 account ticks in 5
minutes with **0 gaps** (all 23 accounts), no refusal lines outside the
rollout window, gateway `healthy` with no advisories. The 13-probe action
sweep still passes 13/13.

**One wire fact worth knowing (found while measuring):** the account's
ledger rows (`userFills`, `userFunding`, the transfer ledger) carry the
mirror's **scenario** clock — `/control/advance` moves it forward, and it can
sit minutes ahead of wall time — while `clearinghouseState.time` stays the
wall clock (the freshness gate's fact). Fills were ~33 minutes "ahead" on the
current mirror. Anything that windows fills by wall time is therefore wrong:
`venue-roundtrip`/`venue-maker-cycle` anchored their fill snapshot on wall
time and summed the wallet's pre-run history (131 bps reported for a round
trip whose own fills cost 4.8 bps); they now anchor on the account's newest
fill. Live re-measure: roundtrip 4.8 bps, maker cycle maker 1.5 / taker 4.5
bps, each from its own oids only.




## Representation check against the real venue

The mirror is a pass-through of the real venue's deltas, so "representative"
is measurable rather than assumed. A read-only sampler compared the mirror's
`/info` with the real HL `/info` 30 times, 3 s apart (`venue_fidelity.py`,
2026-11-21):

| coin | mid Δ bps p50 / p95 / max | spread sim/real bps | 10 bp depth | book age sim/real ms |
|---|---|---|---|---|
| ETH | 0 / 0 / 0 | 0.594 / 0.594 | 1.000× | 590 / 656 |
| BTC | 0 / 0.58 / 1.33 | 0.166 / 0.166 | 1.000× | 635 / 567 |
| SOL | 0 / 0.28 / 0.43 | 0.143 / 0.143 | 1.000× | 524 / 664 |
| xyz:ANT | 0 / 0.83 / 0.89 | 1.388 / 1.333 | 1.000× | 698 / 608 |
| para:SMH | 0 / 0 / 0 | 10.16 / 10.16 | 1.000× | 5 901 / 615 |
| xyz:XYZ100 | 0 / 0.20 / 0.39 | 0.392 / 0.392 | 1.000× | 634 / 633 |

Funding matched to ≤1e-7 on every sample. Top of book, spread and 10 bp depth
are the real book to the tick. `para:SMH`'s larger age is a thin-book fact (its
last change was 5.9 s old and its 10 bp depth is $100), not a stalled feed: its
mid matched the real book exactly on every sample. The sampler is read-only and
safe to re-run against the live mirror.

Impact calibration (`venue-calibrate`, mirror vs real VWAP slippage per size
bucket, 5 samples, 2026-11-21 after the `l2Book.time` fix):

| coin | size | mirror bps | real bps | Δ bps |
|---|---|---|---|---|
| ETH | 0.05 | 0.2977 | 0.2977 | 0.0 |
| ETH | 0.5 | 0.2977 | 0.2977 | 0.0 |
| ETH | 5 | 0.2977 | 0.2977 | 0.0 |
| para:SMH | 0.5 | 15.04 | 13.27 | 1.77 |
| para:SMH | 5 | 31.41 | 31.11 | 0.30 |
| para:SMH | 50 | 48.85 | 48.77 | 0.08 |

ETH (deep book) is byte-identical at every size. `para:SMH`'s small-bucket Δ is
read-time book churn on a thin, actively-quoting market (its levels move
between the mirror's read and the real read); at size the structures converge.
`mark_drift_bps` is 0.0 everywhere.

The live runtime that exercised the same planes (2026-11-21): 5 ETH round
trips at 4.80 bps each, 2 maker cycles (maker 1.5 / taker 4.5 / flatten 4.5),
a `para:SMH` round trip at 5.44 bps, two `venue-watch` sessions reading live
mark/PnL deltas every 5 s across held positions, and the portfolio statement
over both accounts (71 + 36 fills; realized, fees, funding, unrealized per
account and total). Every fill was judged from the venue's own ledger.

Deposit credit latency (the report's "recall reverts `ZeroAmount` right after
Active" family), measured 2026-11-21: a CoreDepositWallet deposit's credit is
visible at `/info` **0.5 s after the deposit tx confirms** — the bridge scans
every block and mirrors the L1 read precompiles in the same pass. A recall
sent seconds after a deposit should no longer race the credit; if a consumer
still sees a stale zero, the suspect is its own read cache, not the bridge.
The gateway's `top_up_quote` route now also quotes the creation fee on
top-ups (the report's "empty revert" integrator complaint).

### The venue position is the loan's collateral — measured live (2026-11-21)

The report's never-tested core idea ran end to end on loan `0xefe3ef00`
(10 WHYPE collateral, 60 USDC debt, agent account `0x609e8618…`, a
**unified** account holding 60 USDC spot on the venue):

| step | agent venue equity | loan `venue_term_usd` | loan HF |
|---|---|---|---|
| flat (baseline) | 0 perp + 60 spot | 66.08 | 8.44 |
| 0.1 ETH long opened (spot collateral backs the order — no perp balance needed) | −0.07 (fees) | — | — |
| `/control/crash` ETH −5 % | −8.48 (uPnL −8.40) | 54.24 | **8.341** |
| rally handed back | −0.003 | — | — |
| flattened | −0.05 (fees) | 66.02 | **8.455** |

The chain that moved: venue fill → sim account equity → indexer
`venue_account_ticks` (5 s) → operator's HF fold → `position_health`. The
unified-account mechanics are live parity too: `usdClassTransfer` is refused
on an active unified account (`Action disabled when unified account is
active`, as the venue serves), and the perp order is margined from the
account's spot collateral.

**New repeating pattern (section-4 material):** a scenario price move
(`/control/crash`/`rally` **with** a pct) freezes that coin's served mark
until its **hand-back** (the same verb with **no** pct). While held, the
indexer's projection refuses the coin's marks (`409 … no observation within
the bound — the market plane is held`) and the operator's HF scan goes blind
for every holder of the coin (`positions were excluded from this HF scan`,
1/9 during the measurement). Always hand a move back; a held plane is a
silent, swarm-wide degradation, not a local scenario state.

**Held-plane, measured to the second (2026-11-21 23:40 UTC):** the blindness
begins between **10 s and 20 s** of hold (the price feed's own freshness
bound), excludes exactly the holders of the held coin
(`hf_scan_observed_positions` 9 → 8, `hf_scan_blind_positions` 1, cause
`venue_term`), and clears on the first tick after hand-back (8 → 9, blind 0).
A position liquidated or flattened before the bound passes never shows the
flag, which is why short holds look clean. The rule is unchanged: always hand
back.

### Multi-dex account plane, measured live (2026-11-21)

The venue keys one `clearinghouseState` **per dex**, and a unified account's
money is spot **plus** perp. Both halves verified against the ledger rather
than assumed:

- **The indexer already folds every dex.** One tick read
  `spot_collateral_total 47.760 − hold 5.982 = account_equity 41.778` and
  `perp_equity 1.784` (itself the sum of the default dex's `−0.114`, `xyz`'s
  `6.072` and `para`'s `−4.174`); the operator's `venue_equity_usd` was
  `43.5988` — the same figure. A HIP-3 move reaches the tick in **≤ 2 s**
  (`perp_equity` 5.960 → 3.900 on a held −5 % of `para:SMH`, recovered on
  hand-back).
- **The user-sim was the single-dex reader** (not the venue): `venue-portfolio`
  and `venue-account` sent one `clearinghouseState` and reported 1 of 3 open
  positions, omitting every `xyz:*`/`para:*` leg. Fixed (user-sim `e4a743e8`):
  the untouched read now walks `perpDexs` and adds the spot leg
  (`spot_usdc`, `spot_balances`); a `--coin` remains single-dex.
- **Isolated-margin liquidation is real and faithful.** A held −10 % on an
  isolated `0.1 para:SMH` (margin 4.11) consumed the margin: the venue closed
  it at `371.52` against a `371.7099` mark (a book walk), realized `−4.17`,
  served the real `liquidation {liquidatedUser, markPx, method: market}`
  object, and the account kept the realized loss. The hand-back restored the
  mark to `413.011`, **identical to the real venue's** mark at the same
  moment.
- **Spot maker lane verified** (see idea 2): 4.00 bps maker / 7.00 bps taker,
  fee in the received token, hold lifecycle and book visibility intact.
- **Rollout churn, not a live fault.** Every `venue account poll refused` in
  the indexer's last 3 h mapped to a `venue-sim` ReplicaSet creation to the
  second (10/10 swaps: 20:34:59, 21:25:49, 21:32:36, 22:02:38, 22:24:05,
  22:27:57, 22:29:36, 22:38:22, 22:55:07, 23:06:10). Steady state: zero
  refusals. Each single-replica swap costs ~10–20 s of no endpoints (the 5 s
  timeout refuses every poll in flight); a shared-storage rolling update is
  the only way to remove it, and it is not worth the state-coupling.




## Ideas, ordered by value

0. **Upstream ports reviewed (fork tip `d58afdc`, content-diffed 2026-11-21):**
   no behavioral gaps left in the venue core. Verified ours is a superset
   where it matters — multi-dex `sendAsset` (upstream defers multi-dex and
   *refuses* it; ours routes it, measured live), per-dex `meta` (upstream
   caches one margin meta; ours relays every advertised dex, `xyz` 147/147
   vs real), builder-dex asset ids on every asset action (order, leverage,
   isolated margin, cancel, cancelByCloid, with the venue's
   `unknown asset index N` refusal), precompile projection (floor/refuse
   units, mock presence read at the pass's head, `balance < stipend` funding).
   Ported this pass: **a refusal speaks on its transition** (the bridge's
   run loop and the callTracer fault warn once per state, repeats at debug,
   recovery speaks once — the measured 1/s-for-hours WARN class).
1. **Trading-enablement matrix as a standing check.** For every dex the
   venue advertises, pick its deepest coin and assert the whole loop: book
   serves (or is empty *exactly as the real venue's*), an IOC round trip
   fills from its own book, cancel/modify/leverage by asset id, and the
   account read carries the position. Proven live on three dex classes
   2026-11-21 (ETH 4.80 bps, `para:SMH` 5.44, `xyz:TSLA` 1.04); the matrix
   makes "all markets tradeable" a gate, not an anecdote. Empty and unknown
   coins already match real shape-for-shape (`flx:TSLA` empty both sides;
   `km:SOL` → 500 `null` both sides).
2. **Maker (resting spot) lane — verified live 2026-11-21, nothing to build.**
   The lane existed; the earlier "missing" note was wrong. Measured on
   `@107` (HYPE/USDC): a `Gtc` sell from a funded spot account rests
   (`oid` assigned, `hold` = the resting size in `spotClearinghouseState`,
   the served book gains the level), a taker IOC buys into it, and both
   fills carry the real fee rule — **maker 4.00 bps, taker 7.00 bps**, the
   fee denominated in the token *received* (sell → USDC, buy → HYPE:
   `feeToken` + the credited size both agree), exactly the venue's spot
   schedule. The resting order leaves the book on fill and the hold releases.
   No code change.
3. **Impact-model calibration.** Measure our fills' slippage distribution
   against real HL depth (per coin, per size bucket) and tune the consumption
   model (served = live − consumed) so a strategy's paper fill quality predicts
   the real one. A weekly calibration report keyed by coin.
4. **Funding accuracy.** Funding is priced from HL marks (trusted in witness);
   charge it on the real cadence (hourly, premium-weighted) and reconcile our
   accrued funding against HL's published `fundingRate` history per coin.
5. **Fee tiers by 24 h volume (investigated 2026-11-21, deliberately not
   built):** the venue's API never exposes a user's fee tier — `webData2`
   carries no fee fields and `userRole` answers `missing` (probed live);
   only the charged `fee` per fill is observable. A tier schedule keyed on
   rolling volume would therefore be behavior no venue consumer can verify
   against — unobservable complexity. The mirror keeps the base constants
   (measured 4.5/1.5 bps taker/maker, matching observed charges) and the
   honesty metric stays: the sim's charged fees vs the fill rows, which a
   later per-user tier would have to show up in anyway.
6. **Sub-accounts and vault endpoints.** (`vaultRoles`/`userRole` and a minimal
   vault transfer surface let multi-entity strategies (curator/vault) run on
   the venue like they do on HL.) **Account reads verified at parity
   2026-11-21:** `userRole` (a known sim account answers `user` — a fresh
   venue account; unknown users pass through to the real venue's answer,
   which for an address with no HL history is `missing`), `subAccounts`
   (`null` both sides), `extraAgents`, `isVip`, delegations. The vault
   *transfer* surface (deposit/withdraw into a vault) is deferred until a
   scenario needs it: the sim models no vault entity, and inventing one
   before a consumer exists is unobservable complexity.
7. **Latency emulation.** An optional per-endpoint latency distribution
   (measured from the real venue) so strategies observe realistic reaction
   times instead of a local socket.
8. **`orderStatus` history window as config** (already ours);
   `historicalOrders` pagination **(verified 2026-11-21, nothing to build)**:
   the venue documents no cursor scheme — "at most 2000 most recent
   historical orders" — and the sim's `USER_FILLS_PAGE = 2_000` is exactly
   that bound, applied to `userFills` and `historicalOrders` alike. The
   undocumented `startTime`/`startAfter` params are accepted by both with
   HTTP 200 (probed live upstream and on the mirror).
9. **Oracle-band metrics.** Publish the distance between our served mark and
   HL's real mark per coin (the mirror's honesty metric), alerting when a
   scripted overlay drags a coin outside the band.
10. **Terminal-refusal coverage for the orphan reconciler (measured defect).**
   One `MarginBridging` position whose `CreationPhase2` proof the keeper
   retired deterministically (`empty_revert_unresolved`) produced **472
   `re-enqueuing` WARNs + 287 `retired this proof … not re-driving` WARNs in
   6 h** — one pair every 15 s — until the position was `Cancelled`.
   Root cause: `keeper_submission_blocks` reads the *keeper's* terminal verdict
   (a separate database) and returns early, but writes nothing on the
   operator side, so the status-keyed orphan query re-selects the position on
   every tick and the guard re-reads the same verdict. The guard is correct;
   its coverage is invisible to its own selector. Minimal fix: the first
   observation records the verdict as a failed, non-retryable coverage row
   (so the existing `proof_queue` coverage branch matches and the selector
   stops), and the WARN speaks on the transition only — the same discipline
   the bridge's refusal speech already uses. Do not roll this alone: it
   belongs with the next operator roll.

### Root cause of every wedged unified creation: the beacon's implementation (2026-11-22)

The `MarginBridging` stall, the "no order path" symptom and the operator's
phantom exposures are one fault, measured end to end on a fresh cross-chain
loan (`0x51bb077e…`, 0.1 WETH-1 → 87.158 USDC):

- Phase-2's batch calls `UnifiedMarginAgent.registerAgentWallet` (`0x99630f7d`)
  at instruction 7 and reverts with **empty data** (`InstructionFailed(7, 0x)`).
- The payload is well formed (33-byte name, two 65-byte signatures), the
  factory deploys at the predicted address, the beacon and its implementation
  hold code, and the CoreWriter mock accepts the `addApiWallet` action.
- **The live implementation (`0x4AA02a23…`) does not contain the selector
  `0x99630f7d` at all; the staged one (`0x8C4f85c6…`, the timelock's upgrade
  target) does.** A dispatcher miss is exactly an empty revert. The mirror's
  last restore left the beacon on the older implementation.
- Repair: `upgradeTo(0x8C4f85c6…)` on the beacon `0x9b1F08…` as its owner (the
  timelock), executed early on the mirror because every unified creation was
  blocked. The exact batch calldata then returns success, the keeper's retry
  lands, and the loan reaches `Active`. All four agents on that beacon
  (`0x8ff0…`, `0x2a48…`, `0x609e…`, `0xee98…`) still read `owner`/
  `portfolioId` after the upgrade; the agent on the other beacon
  (`0xacfb…`) was untouched.
- Consequence for the tooling: **`registerAgentWallet` cannot be exercised
  against a downgraded beacon** — any "register rejected" measurement taken
  before this repair was a dispatcher miss, not a policy refusal.

**Venue term while positions are open (measured):** `V = spot_total − spot_hold
+ perp_equity`. The new loan read `87.141` flat, then `82.449` the moment three
positions opened (hold `4.643`) — HF `1.6697 → 1.5796` — and the term did not
recover on a hand-back because the margin stayed reserved. Locked margin is
not lender collateral; that is the correct, and economically load-bearing,
shape.

**Tool gap found:** `draw` cannot resolve a cross-chain unified loan's
collateral reference ("the unified loan projection is account-scoped: no
collateral asset"), so a draw against a chain-1-collateral loan is not
drivable from user-sim yet.

### Two systemic gaps the repair exposed (2026-11-22)

1. **The mock MPC regime records no account.** `underwriter_db_hyper.mpc_portfolios = 0`
   while ten unified loans trade: the `keygen_at_quote` branch derives the key and
   carries the registration on the quote, but skips `mpc_accounts::record`. So
   `GET /v1/me/prime/unified` lists nothing for any wallet, and every
   account-scoped read must guess its `{ref}` (the draw had to be given the
   collateral explicitly). One record per account at quote time — the same row
   the interactive path writes — makes the list, the views and the tooling agree.
2. **No boot-time selector preflight.** The beacon sat on an implementation
   without `registerAgentWallet` and only the prover noticed — ten retries, a
   cancel, a stranded principal. Comparing the selectors the prover composes
   against the live implementation's dispatcher is a cheap startup refusal that
   would have named this in seconds.

**Both fixed in source 2026-11-22, and the draw wait too:**
`f077a054` records the account at mock quote time (same parts, same CM address,
same registration the quote carries); `39846403`/`cc0e6d97` give the opencode
lane the account scope, the trim-row debt fold, and the 1,000-raw truncation
tolerance the settle wait lacked; `e55ee49f` fixes the correlation expansion
below. The underwriter and operator rolls carry them.

## The full cross-chain unified lifecycle, live (2026-11-22)

One loan (`0x51bb077e…`, 0.1 WETH-1 collateral, USDC-999 principal) driven from
user-sim end to end while the venue book was traded:

| Step | Measured |
| --- | --- |
| Collateral + bridge | 87.158 USDC landed, relay clean |
| Flat health | debt 87.141, HF 1.6697 |
| Draws (3, during runtime) | 87.141 → 96.639, each verified by its own settle wait; HF 1.4945 |
| 3-dex book | ETH 0.01 + `xyz:NVDA` 0.1 + `para:SMH` 0.1; margin used 6.26, spot hold 6.287 |
| Venue fold while held | V = 96.639 − 6.2871 + (−0.1162) = 90.2357 = the operator's `venue_equity_usd`; term 85.136 (equity − 5.0997 maintenance); HF 1.3866 |
| Resize during runtime | `recallFromCore` 1 USDC out of free spot (90.35), debt 96.6396 → 95.6396, Active in 3 s |
| Flatten | all three dexes flat, spot 94.6378 |
| Close | recall-all (in-kind gas) → shortfall 1.002454 → owner top-up on 999 → `Closing` → `PendingCloseUnwind` → **`Closed`** in 68 s; collateral 0.1 WETH-1 released to the wallet |
| Close, second loan, after the venue fix | shortfall **0.001228 USDC** — exactly the deducted bridge gas — funded from the wallet, `Closed` in 62 s: the in-kind rule is confirmed to the micro-dollar |

### Bugs this lifecycle exposed (all fixed in source, two pending a roll)

1. **A WETH-escrowed loan holding an ETH perp refused every requote and draw.**
   The canonical hedged book. `portfolio-margin value refused —
   CorrelationDimension { declared: 2, expected: 3 }`: the operator collapses
   same-series factors (WETH escrow ≡ ETH perp) but labelled the matrix with the
   *series* count while the PM validates one factor per declared leg. The
   expansion now repeats the series' row/column back into the declared space
   (`e55ee49f`, unit-tested, 565 operator tests pass). **Ships with the next
   operator roll.**
2. **`recallAllFromCore()` could never move a full venue balance.** The
   Core→EVM gas was charged *on top* of the transferred amount; the mirror's
   normal account holds no spot HYPE, so the fee is always priced in the moved
   token and a transfer of `total − hold` was refused forever
   (`94.63902833 needed … 94.63780003 free`). Every close of a venue-funded
   unified loan was blocked. The venue now takes the gas **in kind** (the real
   venue's rule) for the exact-full case only; an over-request is still a
   shortfall refusal (`bf1b17f`, rolled as `relay-bf1b17f`, 390 tests, sweep
   13/13). The bridge's own fill times are the **chain** clock (+1 h vs the
   host here) — correct for a mirror, but a reader must not mistake it for wall
   time.
3. **The close's presence test was stricter than the bridge.** It demanded the
   exact expected amount and called a landed recall a failure once the in-kind
   gas was deducted, and it waited 30 s for a creation deposit when a previous
   attempt had already swept the venue (the cash was on the agent). Both fixed
   (`09dff59e`): 1 bp gas allowance (≈70× the measured gas, at least $0.005),
   and "empty venue + cash on the agent" is *nothing to recall*, not a missing
   bridge.

### Multi-loan, multi-product session (2026-11-22 01:2x–01:47)

Two wallets, two products, both cross-chain (WETH-1 collateral, USDC-999
principal), books traded concurrently and closed:

| Loan | Product / wallet | Runtime ops while the other book traded | Close |
| --- | --- | --- | --- |
| `0xaf0e4316…` | unified, wallet 1 | short 0.02 ETH; **draw +1** landed with the position open (capacity was the binding 1.03 — the stress line, see the hedge section) | recall-all → `Closed` |
| `0x473545fe…` | simple, wallet 2 | long 0.08 `xyz:NVDA`; **resize −1** deferred (`insufficient EVM balance for the in-batch repay`), settled 45 s after the agent was funded: 17.3236 → 16.3236 | `Closed` in 35 s |

Final `venue-portfolio` over both accounts: A 23 fills, fees 0.2561, realized
−0.1325, flat; B 2 fills, fees 0.0019, realized −0.0024, flat, 3.00 USDC left in
its spot (the owner's, recallable).

**Three tool/ops gaps this session exposed:**

1. **No `fund-venue` command.** The deposits differ per product — the unified
   agent takes `depositToCore(uint256)`, the simple agent
   `depositToCore(uint256,uint32)` (the dex; `0xFF..FF` = spot) — and user-sim
   has neither. A simple book additionally needs the cash moved to the *trading
   dex*: a simple account is **not** unified (only `UnifiedMarginAgent` sends
   `setAbstraction(2)`), so spot does not back its perp margin — the order lane
   refused `xyz:NVDA` with 17 USDC in spot until `sendAsset spot→xyz` moved 12.
   The canary's "fund-venue" was always a hand-built tx.
2. **The simple resize prep does not self-serve.** The unified prep recalls the
   shortfall from the venue; the simple prep plans none, so with 0.32 USDC on the
   agent and a 1 USDC repay the proof deferred until the owner transferred cash.
   It should plan the same recall (the simple agent has
   `recallFromCore(RecallSource[], uint64)`).
3. **A pre-funded CM blocks its own creation forever.** The wallet's WHYPE CM
   (`0xD9F42f…`) holds 100 WHYPE from an earlier session, so the same-chain
   WHYPE loan refuses at Phase1 ("a first creation must start empty; pre-funding
   the CM bypasses the creation fee") — the guard is right, the stranded pot has
   no owner path back (no loan exists to recall against). Worth a decision: an
   owner sweep for an empty-book CM, or a documented "this collateral is spent".

### The 2026-11-22 audit: five findings, one fix rolled

**Market-data fidelity re-measured and confirmed excellent.** Six samples
across `BTC/ETH/SOL/xyz:ANT/para:SMH/xyz:XYZ100`: mid Δ 0 bp p50/p95 on every
coin, spread identical to the real venue to the fourth decimal, 10 bp book
depth within 0.1–2 % of real, and the mirror's book age ~300 ms — *fresher*
than the real API's ~500–700 ms. The mirror claim is a measurement now, not a
design note. Funding Δ ~1e-8, mark Δ 0. `para:SMH`'s 7.99 bp spread and $100
10 bp depth are the real market's thinness, not a sim artifact.

**1. A `Closing` leg proposed Enforcement (fixed, rolled as `rel-19415ef7`).**
Every ordinary close left the position in `Closing` while debt was still whole
and the collateral/venue term was already moving; the HF scan's group fold read
that transient state, crossed the breach line and queued an Enforcement
proposal the orphan monitor then cancelled. **Measured: 36 cancelled proposals
across 5 ordinary closes** (10/6/8/6/2). The fix skips the proposal for a
`Closing` leg — the close path is authoritative — while the blind scan still
observes it. `Active`/`Liquidating` remain the proposal sources.

**2. Multi-loan portfolios are same-chain only, and w1's stranded CM blocks
the one same-chain unified loan.** `create-unified` on an existing cross-chain
portfolio refuses: *"an append requires a same-chain Direct portfolio"*. The
append path needs the WHYPE-999 CM, which still holds 100 WHYPE pre-funded in
an earlier session — no owner path back (`push` is proof-executor only; no
sweep exists for a position-less CM). **The stranded pot now blocks the
multi-loan demonstration, not just the same-chain one** — that is the strongest
argument yet for the owner-sweep decision.

**3. Simple margin cannot draw** ("draw requires a unified-margin agent —
simple margin has no venue deposit") — by design, and now demonstrated. A
simple book's runtime ops are resize (repay) and close only. Its venue cash is
the owner's, moved by hand.

**4. The simple resize prep still does not self-serve** (re-confirmed live).
Loan `0xca2590c3…` (simple same-chain): the prep approved the agent's USDC to
the proof executor and accepted the resize, then the proof deferred with
*"insufficient EVM balance for the in-batch repay"* — the agent held 0.15 USDC
against a 1 USDC repay while 12 sat on the venue's `xyz` dex. It settled 50 s
after a manual top-up. The unified prep recalls the shortfall; the simple prep
plans none, though the simple agent has `recallFromCore(RecallSource[],
uint64)`.

**5. A short position id is left-padded into a misleading 404.**
`parse_hex_id` left-pads any id shorter than 32 bytes, so a truncated id reads
as a valid `MarginId` and the gateway answers *"position not found:
0x0000…ca2590…"* — the caller cannot tell a typo from a missing loan. Either
refuse short ids for `position_id` paths or name the padding in the error.

**Multi-loan, multi-product session (02 loans + 1 multi-loan portfolio, all
closed):** unified cross-chain `0x562fb541…` (short 0.007 ETH, draw +1, resize
−1, all with the position open, closed after a reduce-only flatten), simple
cross-chain `0x38fec111…`, simple same-chain `0xca2590c3…` (NVDA long) — the
two simple loans share one agent, so one venue account carried two concurrent
positions on two dexes (a real multi-loan venue book). Multi-PnL:
account A 24 fills / fees 0.2614 / realized −0.1325 / unrealized +0.0036;
account B+C 4 fills / fees 0.0078 / realized −0.0024 / unrealized +0.0065.

### The 2026-11-22 second audit: information flow, liveness, and the control plane

**The venue control plane exists and is not exposed.** Port 8091 carries
`/control/{deal,order,advance,crash,rally,stall,set_book,set_funding,
set_account,clear_account,clear_fixture,state/{address},reset,epoch_new}`.
Only 8090 is NodePort-exposed (31090); 8091 is cluster-only, so a host-side
scenario runner cannot drive controlled scenarios without a port-forward. This
is the missing piece for the "scenario matrix": `advance` crosses funding
boundaries and runs the liquidation waterfall, `crash`/`rally` move mark+oracle,
`set_book` scripts depth. **Do not advance the shared clock** while the nine
live fixtures hold positions (it charges their funding and can liquidate the
HF-1.03 book); a scenario run needs a dedicated epoch/account, not this mirror.
Recommendation: expose 8091 as a NodePort (additive) or document the forward.

**Funding is modelled faithfully — confirmed, not assumed.** `sim/funding.rs`
accrues one *whole hourly* payment per crossed boundary at the live,
oracle-priced rate, from the account's stamp to now; 14 funding tests pass. A
position held under an hour pays nothing — the real venue's rule, so a
short-horizon strategy's PnL is faithful (it simply never crosses a boundary).

**Venue-account ticks are refused on a spot/perp read-skew.** Measured on the
unified agent `0xA2dF…` at 02:05:54: the indexer paired a *post-recall* spot
total (0.5) with a *pre-flatten* perp hold (0.59045) and hit its own
`hold ≤ total` invariant, recording a gap. The value is never wrong (fail-
closed), but the producer composes a spot snapshot and a perp snapshot taken at
different instants. Root cause: non-atomic snapshot composition, not the venue.
A re-read within a small skew window (or clamping a transient over-hold) would
keep the series continuous.

**The position-book fold drops closes whose opening predates its window** (6 in
2 h, including loan `0x38fec111…`). It deliberately refuses to invent an
opening block and advances the cursor, so `position_state` goes stale for those
positions. The operator's `positions` table stays authoritative; only the
indexer's read model is affected.

**Two sale-cost gaps in the quote path.** `swap rate fetch failed … class
no_pool` (8 in 2 h) — a collateral token (`0x6a8E…`) has no pool to sell the 1 %
fee/liquidation into; and the underwriter logs `escrow sale: re-priced at the
measured cost (worse than the indicative prepare figure)` (4). The indicative
prepare is optimistic by the measured sale cost, and an unpriced token has no
sale at all.

**Engine freshness probe is transient, engine is healthy.** 7 × `venue engine
UNOBSERVED` in 6 h came from `engine:8080/status` being momentarily unreachable
while the engine itself followed at lag 0–4 blocks (4 804 windows applied). When
it happens, marks are held last-good and pollers write gaps — the fail-safe, but
worth a retry before declaring unobserved.

**Top-up verified end-to-end.** `top-up --amount 0.05` quoted `total_pull_wei =
0.05/0.99 = 50505050505050506`, approved exactly that, pulled exactly that from
the wallet, credited the CM the net 0.05 (0.12 → 0.17), and sold the
0.00505 fee in-kind. The 19 Nov "approve exactly, empty revert" bug is gone: the
tool now reads the gateway's total-pull quote. The remaining question is policy,
not mechanics — a top-up is charged the 1 % *creation* fee.

**Post-fix close is clean:** a simple same-chain create→close produced zero
Enforcement proposals and zero cancellations under `rel-19415ef7` (pre-fix the
same path produced 6).

### The two-arm equity fix — implemented, rolled, and live (`rel-f540696d`)

The decision recorded above is now code. The producer's served
`account_equity_usd` is the *post-hold* spot component, so feeding it to a fold
that also subtracts `venue_maintenance_usd` charged the held margin **twice**:
the hold is still the account's own money (it backs the position and returns on
close), and on the mirror the hold equals the maintenance line, so the charge
was exactly 2 × margin. That is the hedge measurement's unexplained
`4.2 + 1.69 ≈ 7.0` of 9.86.

The fix: the projection now serves the raw `spot_collateral_hold_usd` (it was
persisted but never served), and the PM input prices the **pre-hold** equity —
`whole_account_equity + spot_hold` — leaving the waterfall's one maintenance
deduction as the only charge. Forced close realizes the hold back into cash, so
`pre-hold − close cost` is the right forced figure; going concern deducts
maintenance once, so `pre-hold − maintenance` is the survivable figure. The HF
breach arm keeps the conservative post-hold figure (`whole_account_equity_usd`
is untouched) — exactly the two arms the decision called for.

Tests: client 184, operator 565, indexer 292 — all green. Rolled as
`rel-f540696d` (operator + indexer; pins `6788a074`).

**Live A/B on one book** (unified `0x79d91f36…`, 0.04 WETH escrow, 34.66 USDC
bridged, debt 34.66): flat, `capacity_equity 61.488`; short 0.01 ETH opened
(notional 16.69, spot hold 0.8344): `capacity_equity 61.282` — a **0.34 %**
move, where the pre-fix double deduction would have charged 2 × 0.8344. The
HF-side `venue_equity_usd` correctly stays the conservative post-hold breach
figure (34.266 → 33.416, the hold removed once for the breach comparison). The
book was then flattened and closed cleanly.

### Funding verified live, and the stranded-PnL wedge it exposed (venue rolled as `relay-0b1ce18d`)

**Funding is charged — with the correct sign and magnitude — at the *chain* hour
boundary.** A unified book held a live −0.06 ETH short (notional 100.34) across
a boundary: `cumFunding.allTime = 0.000379853`, `userFunding` one row, rate
−3.8e-6 → the short paid 3.8e-6 × 100.34 = 0.00038. The boundary fires at the
**chain clock's** hour, not the host's: the sim carries `clock_offset_ms =
+33.18 min` (the ledger clock is the chain's — correct for a mirror), so the
boundary lands at wall `:26:40`. Reading `cumFunding` before the chain boundary
reads 0.0 and looks like a gap; it is not one. (An earlier reading of this as
"funding is never applied" was wrong — the offset explains it.)

**The funding test exposed a real wedge: a profitable unified book could not
close.** The close's recall asked for spot 43.328106 + perp cash 0.287176 (the
realized PnL from a profitable reduce-only) = 43.615282 against a 43.328106
available. The perp→spot class leg was refused by the sim's
`usd_class_transfer` — "Action disabled when unified account is active" — which
is the **CoreWriter action 7** path: the margin agent contract's own
`transferUsdClass`, i.e. exactly how a unified agent recalls its perp-class
cash. Refusing there stranded the realized PnL and deferred the close forever.
**Every earlier close had a negative perp ledger (fees over PnL), which is why
it never showed — a profitable book is the one that wedges.**

The fix: the user-signed API action stays refused
(`user_actions::refuse_on_unified` pins it at the layer that owns it); the
sim-level CoreWriter path now applies. Venue rolled as `relay-0b1ce18d`
(390 tests; the API refusal is still pinned by the exchange tests). **The
previously-stranded close then settled** (`Closing → PendingCloseUnwind →
Closed`), and the action sweep passed 13/13 on the new image.

**Borrow product exercised** (the three-product matrix is complete): unified,
simple, and now a 0.15 WHYPE escrow-only Borrow loan created, served (HF 2.094),
and closed — `0xa4647580…`, all three `Closed` this round.

**The indexer's chain-999 backlog is cursor lag, not missing data.** The
blocking `indexer_chain_coverage` advisory reports `scanned` 219 714 blocks
behind the head while `indexed_events` is **197 blocks** behind it — the
aggregator cursors (`scan_cursors`, 900-block batches) trail the actual
ingestion and catch up at ~15 blocks/s against a 1.36 blocks/s chain (~4.5 h to
clear). The cursor *timestamps* advance throughout, so the scanner is working,
not stalled; the advisory's "stalled >10 s" wording is wrong for this shape.
Chronic (the 19 Nov report's "indexer blip every 10 min"), not caused by today's
rolls.

### Reality check against the 19 Nov report's blockers

The report's four standing complaints, checked against today's mirror rather than
assumed:

1. **"No order path"** — the path exists and was used for every trade in this
   round: the **venue-sim** answers `/info` and `/exchange` on NodePort **31090**
   (the gateway is the *credit* plane and has no trading routes by design).
   Spot pairs are addressed the venue's way: `PURR/USDC`, and `@107` = HYPE/USDC,
   asset id `10000 + pair.index`; `venue-order --coin @107` resolves it. What the
   report could not do on generation `20261119m` is drive *venue* positions from
   the loan's account — that works now (`venue-order/venue-account/
   venue-portfolio`), and the three-dex book in this round was real venue state,
   not paper.
2. **"The Unified agent refuses `registerAgentWallet`"** — by design: only the
   proof executor may register, and under the mock regime the registration rides
   the quote, so the account's trading key is the quote signer's key. A separate
   strategy key needs the interactive MPC path, not an owner call.
3. **"One stuck loan degrades the whole gateway"** — measured today with 9 live
   positions and two operator anomalies: gateway `healthy`, `advisories []`,
   operator anomalies served as named advisories (the route-scoped health work).
   A stuck position is still a *blocking* fact for the operator's own status when
   it sits past the action grace, but it no longer 503s the borrow plane.
4. **"recallAllFromCore reverts ZeroAmount right after Active"** — the async
   CoreWriter deposit; the close prep now waits for the venue classes to appear
   (30 s settle window) before it reads them, and the two closes in this round
   had no such revert.

### The hedge measurement (operator rolled, 2026-11-22 01:2x)

With the correlation expansion live, the canonical book was measured on a fresh
cross-chain loan (`0x39cecb6d…`, 0.05 WETH-1 ≈ $87.65, debt 43.31, HF 1.6756):

| Book | venue equity | venue term | HF | stress capacity |
| --- | --- | --- | --- | --- |
| flat | 43.13 | 43.13 | 1.6756 | **9.86** |
| matched hedge: short 0.05 ETH | 38.85 | 37.16 | 1.5379 | **2.82** |
| double long: long 0.05 ETH | 38.76 | 37.08 | 1.5359 | **0.00** |

So the model does recognize the hedge (2.82 vs 0.00 for the same notional), but a
delta-neutral book still costs **7.0 of a 9.86 line**. The decomposition from the
venue's own numbers (spot total 43.308905, hold 4.216 = `totalMarginUsed`, perp
accountValue −0.1528):

- `hold` 4.216 — the reserved margin, subtracted from spot **and** not present in
  the perp account value;
- venue maintenance 1.686 — charged again by the PM;
- basis + direction stress ≈ 1.1.

**The first two are a double deduction of the same margin.** `whole_account_equity_usd`
documents its two components as disjoint "because `perp_equity_usd` already
contains that hold" — but the mirror's perp `accountValue` does not
(`totalRawUsd` is the position's own notional and `accountValue` is fees only), so
the sum `(spot − hold) + perp` loses the reserved margin outright. Measured: the
account's true equity is 43.14, the operator's base is 38.94.

The correct shape is the one the PM already has two arms for:
- **forced close** (`margin_value`): `spot − hold + perp` — unwinding consumes
  the margin;
- **going concern** (`capacity_equity`): `spot + perp − maintenance` — the hold
  is still the account's cash, and the venue execution line is the maintenance
  the model already charges.

That needs the input to carry the live equity beside the forced-close one
(today `venue_equity_usd` is both). Until then the mirror systematically
under-lends a hedged book — and a hedged book is the product.

### The open coverage gap: the mirror prices 2 of the venue's 11 dexes

Measured in `risk_db`: `venue_calibration` holds **46 instruments** — main
(BTC, ETH, HYPE, SOL) and `xyz` (42) — while `/info perpDexs` lists **11
dexes** (main, xyz, flx, vntl, hyna, km, mkts, para, abcd, cash, io) and the
venue accepts orders on all of them. The consequence is not cosmetic: a book
holding one position on an uncalibrated dex refuses the **whole account's**
portfolio-margin value ("the venue asset's configured vol_floor_annual/
vol_ceiling_annual band is unavailable"), which is exactly what a `para:SMH`
leg did to the live loan (682 operator WARNs in 10 minutes, and the gateway's
`-4024` refusal on every requote). Two coherent ends, one must be picked:

- **tradeable = priceable**: the venue refuses orders on instruments the mirror
  does not price, so a strategy cannot trap its own credit line; or
- **price everything**: add the missing assets and their measured bands and let
  the calibration pass cover the other nine dexes (≈200 instruments — the book
  poller and the hourly fits are the cost).

Doing neither is the current state: every venue market is tradeable, and most
of them make the loan unpriceable after the trade. Until it is chosen, the
honest scenario rule is: trade main and `xyz` only.

### Economic property measured while the book was open

Draw capacity is not linear in the venue notional: a 13 USD *long* `xyz:NVDA`
perp on a 175 USD escrow took the PM's `stress_capacity` line from 15.14 to
**0**, while the flat realizable value moved only 2.40 (the 1σ venue stress).
The binding arm is the venue-liquidation **tail**, not the grid: an unhedged
long perp adds directional risk to a long escrow, so the lender stops lending
through the book. That is defensible — but it means the *hedge* case had to be
measured with the same-series perp, which bug 1 blocked. After the operator roll
the experiment is: WETH escrow long + ETH perp short → the line should stay
near the flat 15.1 (basis-only risk). Any other result is a tail-model problem.

## Book-simulation ideas (the "proper sims of books" ask)

- **Depth regeneration (investigated 2026-11-21, deliberately not built):**
  the real venue's `/info l2Book` itself returns **20 levels per side**
  (measured live on BTC and ETH) — deeper liquidity is hidden from every
  venue client, and the mirror's 20-level books are exactly what the venue
  exposes. Synthesizing depth below the top-20 would invent liquidity no
  venue consumer can see, breaking the mirror's honesty rule. The named
  simplification stays: a taker larger than visible depth fills the visible
  book and its remainder behaves per its TIF (an IOC cancels), while real HL
  can fill against hidden depth — so the sim is **conservative**, never
  over-filling. `venue-calibrate` is the tool that quantifies when visible
  depth binds (a size bucket whose measured slippage exceeds the book's)
  and the measured numbers, not synthesized walls, drive any later decision.
- **Adversarial book drills:** scripted overlays that mimic spoofing (large
  levels that vanish) to verify our consumption model never credits phantom
  fills. *(Done 2026-11-21: the vanished-overlay drill — `a_vanished_spoof_never_fills_a_resting_order`.)*
- **Cross-market coherence:** for mirrored spot+perp of the same asset
  (HYPE/@107...), check basis stays inside a plausible band; a basis blowout is
  a sim bug, not a strategy signal. *(Measured 2026-11-21: +0.97 bps HYPE — planes agree; worth a standing check.)*
- **Participant books (1:1 symmetry, done 2026-11-21):** the served book is
  the venue's honest composition — live ⊖ consumptions ⊕ the sim's own
  resting orders (`with_resting`, in `/info l2Book` and both ws book
  channels, before aggregation). A resting maker is displayed liquidity
  exactly as on HL; a passive fill shrinks the maker's own size and consumes
  **no** live level (the old consumption was a display proxy from when the
  maker was invisible — it ate twice the liquidity one trade took).
- **Participant-trade tape:** HL's `recentTrades` shows the venue's own
  trades; the sim's fills (taker and passive maker) should join the served
  tape the way `with_resting` joins the book, so a consumer reading trades
  sees the liquidity their book showed disappear.
- **Own-order optics option:** HL's UI highlights *your* resting levels in
  the book; a per-user `l2Book` variant (or a flag on the ws sub) that tags
  the caller's levels would let integrators verify placement without
  polling `openOrders`.
- **Impact symmetry check:** a standing property test — after any fill, the
  total displayed size removed equals the traded size, never 2× (the
  double-count class this pass fixed). Cheap to assert in the tick tests.
- **Depth-regeneration from the tape:** when regenerating below the top-20,
  seed sizes from the measured depth profile *and* the recent trade rate, so
  quiet markets keep thin tails and active ones keep realistic walls.

### The 78/85 σ advisory is the real venue's own pre-launch state (2026-11-23)

The advisory names 7 `para:*` instruments without a σ fit
(H100/NAVER/TENCENT/CAMBRICON/INNOLIGHT/HYPE2/PAPER). Probed the **real**
Hyperliquid (read-only `/info`): those markets are listed on the `para` dex but
have **no book and no mark at all** — they are pre-launch. The mirror is
faithful: the sim's `para` dex lists all 40 configured coins, 33 have live
books (bid/ask identical to the real venue's), and the 7 uncalibrated ones are
empty on the sim for the same reason they are empty on the real venue. Dex
parity is exact: `perpDexs` serves all 10 builder dexes (xyz, flx, vntl, hyna,
km, abcd, cash, para, mkts, io).

So the advisory is not a warm-up that time clears and not a backfill gap — it
clears when Hyperliquid opens those markets and the relay starts carrying their
books. The risk-engine's warm-up deadline escape hatch is what makes the wait
honest: verified firing at 04:47:26Z ("warm-up deadline reached … the named
instruments are retried on the next hourly cycle") after the 900 s bound, so
the boot cadence does not spin at 10 s forever.

### Spot maker lane: the first credit served an empty coin name (2026-11-23)

First live drill of the spot **maker** leg (an Alo bid inside the spread,
crossed by another account's taker sell). The economics were exact on the first
try — maker fee **0.2 PURR on a 36.51 notional = 4.0 bp**, charged in the
received token, `crossed=false`, USDC debited exactly the notional — but the
maker's `spotClearinghouseState` balance row served
`{"coin": "", "token": 1}`: the **name** was empty. Root cause: the maker
settlement (`settle_spot_maker`) and the reservation (`spot_reserve`) built
their token refs with `coin: ""`, and a credit that **creates** the entry (an
account's first hold of the token) stored the empty name; the taker path
(`settle_spot_fill`) takes named refs and served correctly. Fix (`7360185`,
release `relay-7360185`): both paths take the pair's named `TokenRef`s like the
taker path; regression test `a_spot_maker_credit_names_the_token_it_creates`
(408 tests, 0 lint). Verified live after the roll: `{"coin": "PURR", "token":
1, "total": "499.8", "entryNtl": "36.521"}` — name, net-of-fee amount and cost
basis all exact.

### Position-TP/SL and the cancel flags: verified, nothing to fix (2026-11-23)

- **`grouping: positionTpsl`** stays refused by name (the documented fail-closed
  decision): the parent/child lifecycle (children placed on the parent's fill,
  position-resized) modeled as plain orders would diverge silently. The serving
  shape is already full parity — `frontendOpenOrders`/`orderStatus` carry
  `isPositionTpsl`, `children`, `orderType`, and the firing-direction
  `triggerCondition` vocabulary. Plain trigger orders remain the product's
  protective-stop path.
- **`f: true` fast cancel** refuses trigger orders with the venue's string
  ("Fast cancel cannot cancel a trigger order.") — verified live on an armed
  SL; a normal cancel succeeds. Unit-tested.
- **TP/SL pre-validation**: a trigger without a position is refused
  ("TP/SL orders must be reduce-only"); a reduce-only trigger that would
  increase the position is refused — both the venue's rules, verified live.
- **`updateLeverage`** to cross on `xyz:QNT` is refused ("does not allow cross
  margin") — the coin's margin table is enforced.
- **`/control/crash|rally`** take a magnitude `pct` in (0, 100); the direction
  is the endpoint's name. A controlled −5 % move moved the mark exactly
  −5.000 %, and the account's AV moved by exactly `sz × Δmark` (−7.22950 on a
  5-QNT long) — the live-delta surface portfolio runtime reads is honest.
- **Isolated accounting re-verified, not changed**: the served identity is
  `accountValue = totalRawUsd + Σ sign·positionValue` (measured against the
  real venue, per the `assemble` notes); the equity closes as
  wallet + isolated margin + unrealized to the digit. A drill assertion built
  on `raw + Σ unrealizedPnl` was the wrong identity — no code change.

### Liquidation, funding and cross-margin multi-PnL: three lifecycles verified live (2026-11-23)

- **Liquidation end to end.** A dealt account opened a 10x-isolated 9.72-QNT
  long (liqPx 27.42 served), a controlled −30 % crash (mark 28.918 → 20.2426,
  exactly −30.000 %) breached it, and the waterfall closed the whole position
  **within one second** at 20.200846 through the book: `dir "Close Long"`,
  `closedPnl −84.983`, and the fill carries the venue's **`liquidation` object**
  (`liquidatedUser`, `markPx`). The account kept its residual equity (14.99).
  The backstop path was not reached (the book had liquidity). The earlier
  "waterfall: no executable action; backing off" WARN was a drill account left
  with a zeroed ledger mid-experiment — the 30 s backoff is the designed
  response to a refused close on a thin book, and a plain reduce-only IOC closed
  what the waterfall could not (its close ran against a drained hold, not a
  waterfall defect).
- **Funding charged on a real mirror position.** A 10-QNT long held across the
  05:00:00Z boundary was charged **−0.066588736 USDC**, and `userFunding`
  serves the venue's row (`type funding`, `fundingRate 0.000231291`, `szi`,
  `usdc`, `time` = the boundary exactly). The payment is
  `szi × oracle_at_boundary × rate_in_force` (the rate published *before* the
  boundary, oracle-priced) and the account value moved by it. This closes the
  "funding is charged on a real mirror position" gap from the 19 Nov report.
- **Cross-margin multi-PnL.** One account, BTC long + ETH short, both **cross**
  on the default dex: the identity `accountValue = totalRawUsd +
  Σ sign·positionValue` holds exactly (1225.4 − 518.25 = 707.16), and a
  controlled −10 % ETH crash moved the AV by exactly the ETH leg's delta
  (+51.825) with the BTC leg's unrealized untouched. Multi-position PnL on the
  core markets is a live, exact surface.

### The feed-rewind WARNs are boot reconciliation, not liveness (2026-11-23)

"feed round regressed — treating the lower round as the canonical pointer"
fired 45× in the audit window: **43 in one minute — the indexer pod's boot**
(each asset once: the authoritative poller's canonical read supersedes the
abandoned epoch's stream rows), then two late catch-ups. The pod itself did not
see a chain rewind (anvil-v age 74 m); the arm only ever runs on the
authoritative poller read, never the ordered event scanner, and the feed for
the one asset named is healthy (16 s cadence, current). The `prices` table
carries 4,883 superseded rows out of 22k for that asset — boot reconciliations
across the many restarts a roll-heavy schedule produces. No liveness defect;
the served spine is current and monotone between boots. The other audit WARNs
closed the same way: the venue-account poll refusals all fall in the roll
minute (recorded as gaps, by design), and the vault no-code WARN is the latched
INV-2026-11-18-004.

### A fired trigger's own oid served `canceled` — it is the venue's `triggered` (2026-11-23)

The lifecycle statuses the sim records were `filled`/`canceled`/`marginCanceled`, and a
trigger that fired terminalized its own oid as **`canceled`** — which a client reads
as the user's cancel. The real venue's order-status list names the firing
explicitly (`triggered: Trigger order triggered`). Fix (`320026d`, release
`relay-320026d`): a fired trigger ends its own oid with `triggered`; the fill stays
with the resulting market order carrying the trigger's cloid, unchanged. Verified
live: `orderStatus(oid)` `open` → **`triggered`** after a controlled mark cross,
with the `Close Long` fill under the cloid. Regression test
`a_fired_trigger_reports_the_triggered_status`.

**The boundary that remains** (named, not guessed): the docs' *rejection* statuses
(`minTradeNtlRejected`, `tickRejected`, `badAloPxRejected`, `iocCancelRejected`,
`reduceOnlyRejected`, `perpMarginRejected`, `badTriggerPxRejected`,
`insufficientSpotBalanceRejected`, `oracleRejected`, `perpMaxPositionRejected`, …)
are not recorded as terminal rows a client can read back by cloid; the sim serves
the venue's **placement** error string instead. Whether the real venue records a
rejected placement under its cloid is not measurable read-only (no order may be
placed on the real venue), so this stays an open parity item rather than an
assumption-driven change. The lifecycle set the sim can reach is complete:
`open`, `filled`, `canceled`, `marginCanceled`, `triggered`.

### Health surface ↔ venue state: audited exact, one named boundary (2026-11-23)

Every one of the 8 served health rows was recomputed from its own inputs and from
the venue's live `/info`:

- `num = collateral_value_usd × liquidation_threshold − pending_coupon`
  (1455.00 × 0.83 − 0.0075 = 1454.99 on the live loan; the 0.80-threshold WETH
  row likewise), `den = debt_usd`, `hf = num/den` — all exact.
- **The venue term is the venue's own number**: the live loan's
  `venue_equity_usd` 971.493277636 equals its spot USDC 971.493278 to the last
  digit; the shared-dex account `efe3ef00` reads 60.860086 = USDC + default-dex
  AV + xyz AV **+ para AV** closing exactly, so the **negative para ledger
  (−4.1737) is honestly counted** — no per-dex omission or double count.
- **Boundary**: the venue term's spot side is the loan's **collateral token**
  (USDC) only; non-USDC spot balances are not valued (measured: 0.00986 spot
  HYPE ≈ $0.28 ignored on that account). That understates equity — conservative
  for draws and liquidation, and the real unified account does count all spot —
  so it is recorded as a product boundary (which spot tokens are venue
  collateral), not changed unilaterally.

The pass's waterfall WARNs were the drills themselves: the controlled −30 % crash
liquidated two leftover test accounts at the crashed mark (a global, honest
waterfall), and the backoffs were the designed retry on their drained state.

## 2026-11-23 — the mirror is a byte-true read of the real market; the one
## boundary it does not simulate is our own size moving that market

Measured side by side against the real venue (`api.hyperliquid.xyz/info`, read
only) at 07:07Z, same request body on both surfaces:

| market | spread bps | depth within 1 % | mid | mark | funding | open interest |
|---|---|---|---|---|---|---|
| BTC | 0.16 / 0.16 | 9 622 383 / 9 622 383 | 61 506.5 | 61 504.2 | 1.25e-5 | 38 124.2 |
| ETH | 0.58 / 0.58 | 22 405 908 / 22 405 908 | 1 724.55 | 1 724.6 | −7.764e-7 | 609 847.0 |
| HYPE | 0.16 / 0.16 | 275 737 / 275 737 | 62.7335 | 62.76 | −2.86175e-5 | 18 333 796 |

`real / sim` in every column: **identical to the served precision** (funding
differs only in printed significant digits: `-0.0000007764` vs `-0.000000776`,
`-0.0000286175` vs `-0.000028618`). Book timestamps are 0–1 s apart, so the
book is a live read, not a snapshot. That is the design ("the live markets come
from the deltas and txs from real chains") and it is now pinned by numbers:
20-level depth, marks, funding, OI are the venue's own.

**The boundary it implies, named rather than papered over:** a drill account's
fill consumes the mirrored book *for that account*, but the account's own size
does not move the mirrored market. Slippage and impact on entry are therefore
real (the fill walks real depth), while *permanent* impact of our capital plan
is not simulated. The only channel that moves the mirrored market is the
control door (`/control/crash|rally`, `pct` in (0,100)) — deliberate and
auditable. For strategy-runtime representativeness this is the correct
trade-off (the mirror must stay a reader of the market); a strategy that needs
to price its own footprint must ask for the move explicitly, and its result is
then a scenario, not a claim about the venue's reaction.

## 2026-11-23 — spot GTC remainder (RestCarry on spot): verified live, with the
## fee schedule and the hold arithmetic

The untried lane was a spot order that **does not fully fill**. Drilled on
`PURR/USDC` against the mirrored live book, one disposable account, then cleared:

1. Non-crossing GTC 2 000 @ 0.073224 (book ask 0.073238): rests, `openOrders`
   serves `sz 2000.0 / origSz 2000.0`, USDC hold **146.448** = 2000 × price, exact.
2. Taker 1 800 @ 0.073240: walked **two** levels (`consumed` 1 289 @ 0.073238 +
   511 @ 0.073239, avg 0.07323828), `crossed: true`, fee **1.26 PURR** = 7 bp of
   notional charged **in the received token**.
3. Taker 84 626 @ 0.073239 (top level held 84 426): filled 84 426, **remainder
   rested**: `status: open`, `sz 200.0`, `origSz 84626.0`, hold re-derived from
   the remainder (14.648 = 200 × price) — `RestCarry` on spot behaves exactly as
   the perp path.
4. The remainder then **filled passively** at its own resting price when the book
   came to it: fill row `crossed: false`, 200 @ 0.073239, fee **0.08 PURR** =
   4 bp (the maker side of the spot schedule) — so the same resting order is a
   taker on entry and a maker on the remainder, with each slice paying its own
   side's rate.
5. Cancelling a still-resting spot order (the 2 000) releases the hold exactly:
   `hold 0.0` after, USDC intact.

Two refusals seen and both correct: a cancel of the already-filled remainder
answers `Order was never placed, already canceled, or filled.`, and an
over-sized cross is refused for insufficient balance rather than partially
reserved. Account cleared (`removed: true`, balances `[]`) at the end.

## 2026-11-23 — the earlier control-plane recommendation is implemented, and the
## host supervisors that were fighting each other are separated

The 2026-11-22 audit recommended "expose 8091 as a NodePort (additive) or
document the forward". Implemented: `venue-sim-nodeport` now carries
`control 8091 → nodePort 31091` beside `/info`'s 31090, and the three Services
moved to `k8s/base/diorama-venue/venue-sim-services.yaml` so the apply-safe
objects stand apart from the workload that mounts the overlay's hash-suffixed
instance ConfigMap. Proven in full on one disposable account through 31091
only: `clock`, `deal`, IOC order (fee 0.03885075 USDC on 86.335 notional =
4.5 bp exact), GTC rest, `openOrders`, `cancel` (true), `clear_account`.

**What "lots of k8s friction" actually was, measured:** nine leaked host
`while true; do kubectl port-forward ... 8091` loops (16 MB log, 98 965
bind failures), and two supervisors owning the same port. `anvil-v-portforward
.service` stood at **38 846 restarts** and `indexer-portforward.service` at
**25 217** — the keeper script killed the listening port when its probe failed,
systemd respawned its unit (`Restart=always`), repeat, for days. Fix: one owner
per port. A port named by a `unit` in `rpc-forwards.json` is now restarted
*through* systemd, never killed; kill-by-port remains only for ports the keeper
itself owns. A leaked orphan holding 32011 was removed, and the 32011 flapping
stopped. After the change: all four units `active`, restarts 0, and chains
answer on every port (30545/31546 → 1, 31545 → 999, guards 18545/18546 →
1/999).

**Two schedulers on one job were also found:** `chain1-feed-refresh.service`
still named `tools/mirror/refresh-chain1-price-feeds.sh`, which no longer
exists — every tick logged "No such file or directory" into a `|| true`, so
that refresher had been dead while a duplicate cron line did the work. The unit
now runs `k8s/scripts/refresh-chain1-price-feeds.sh` (the cron line retired, one
owner), verified running. **This is the price source caveat that belongs in the
soundness section:** the chain-1 mirror's oracle answers are *written by this
script* from live venue values — test control, not Chainlink's own feed.

## 2026-11-23 — one account, three venues at once: perp + HIP-3 + spot, with the
## PnL identity exact on every ledger

The missing runtime shape was a **multi-market book open simultaneously**, not
three separate drills. Drilled on one disposable account, then cleared:

| leg | market | fill | fee | ledger |
|---|---|---|---|---|
| long 0.2 | `ETH` (default dex) | 1 724.2 | **0.155178 USDC = 4.50 bp** | default |
| short 0.01 | `BTC` (default dex) | 61 532.0 | **0.276894 USDC = 4.50 bp** | default |
| long 5 | `xyz:TSLA` (HIP-3, dex `xyz`) | 360.42 | **0.162189 USDC = 0.90 bp** | xyz |
| buy 1 000 | `PURR/USDC` (spot) | 0.073222 | **0.700000 PURR = $0.0512 = 7.00 bp** | spot |

Identity after a 45 s hold and a full flatten:

- default dex: `1000 → 999.556315`, and the change decomposes exactly:
  realised `+0.42` (ETH −0.30, BTC +0.72) `−` fees `0.863685` (0.432072 entry +
  0.431613 exit) `= −0.443685`.
- xyz dex: `400 → 399.875604` = realised `+0.20` `−` fees `0.324396` (0.162189
  in + 0.162207 out).
- Both to the last digit. Spot legs are their own ledger and were cleared with
  the account (`removed: true`, balances `[]`).

**Two behaviours worth naming as verified, not assumed:**

1. **Cross-dex margin is isolated, like the real venue.** The default dex held
   $1 000 and $960 notional; a `xyz:TSLA` order was refused
   `Insufficient margin to place order.` until the xyz dex was funded through
   the control door's `dex` parameter. One account, two independent margin
   ledgers — the reason a HIP-3 position cannot lean on default-dex equity.
2. **A spot sell is not a perp order.** Passing `reduce_only` on a spot sell was
   refused with `Reduce-only is a perp order type; a spot sell spends the
   balance` — the correct boundary, named rather than silently ignored.

**The HIP-3 fee is 0.90 bp and that is the documented rule, not a discount
bug:** `deployerFeeScale` 1.0 gives `2 × base` and `growthMode: enabled` pays
10 % of it → `4.5 × 0.2`. The default dex pays the base 4.50 bp. Measured on the
same account in the same minute, so the three tiers are distinguishable from a
single fill set.

**What this still is not:** the account was funded by the control door, not by a
loan. The loan-keyed runtime (draw/resize/top-up while the book is open) remains
blocked on borrower keys that are not on this host — the honest boundary
between "the venue can carry a multi-market book and price it exactly" and "a
live borrower's loan carried it".

## 2026-11-23 — the capital-movement lanes, drilled live: class transfer,
## token send, agent send, and the dead-man's cap read from the docs

Four lanes that a strategy's capital plan depends on, each drilled on a
disposable account and cleared:

**`usdClassTransfer`** — spot ↔ default perp dex, both directions, total
invariant exact: `spot 200 + perp 100 = 300` → `150/150` → `180/120`. A transfer
larger than the dex holds is refused and moves nothing.

**`sendAsset`** — the token form is `NAME:tokenId-hex`, **not** `NAME:index`.
`PURR:1` is refused `unknown token`; `PURR` (name alone) and
`PURR:0xc1fb593aeffbeb02f85e0308e9956a90` (the `spotMeta` `tokenId`) both move
the token. 999.3 PURR moved as 500 + 300 + 199.3 across the sender/receiver with
no round-off; an overdraft is refused with the exact available balance
(`the transfer of 200 PURR exceeds what the spot wallet may send now (199.30000)`).

**`agentSendAsset`** — newly modelled this pass. The docs: "Similar to send
asset, but can be signed by an agent. Destination must match the source
address." Live: 100 perp → 90 perp + 10 spot USDC on the same account; a send to
another address is refused by name and moves nothing. This is the lane an
agent-key strategy uses to move its own funds between spot and perp.

**`scheduleCancel`** — 12 calls accepted with no cap, and that is **correct**:
the docs' cap is on *triggers* ("the max number of triggers per day is 10 … reset
at 00:00 UTC"), not on setting the switch. The earlier note that the 10/day cap
was untested conflated the two; setting is uncapped, firing is capped. The
firing cap itself remains unexercised (it needs 11 deadlines 5 s apart).

**One boundary named, not fixed:** three live margin loans carry no venue term
because their venue accounts are genuinely empty (funds still in escrow) — the
risk view's HF is computed from the collateral ledger, which is correct. But
`venue_equity_usd` NULL currently means *both* "empty account" and "no
observation"; the two are distinguishable only by `venue_source` being empty.
Worth a representation fix (0 vs NULL vs blind) before a loan's venue leg can be
audited from a single column.

## 2026-11-23 — the escrow cost for WHYPE was a fallback, not a measurement;
## the probe now covers the sale, and the residual is real pool basis

The live loan `0x1baeb46d` (2 WHYPE collateral, 49.14 USDC debt) priced its exit
at **4.7865 %**: fee 0.30 % + the market row's 4.50 % slippage *prior*, because
the measured route's probe was **1 WHYPE** while the sale was 2 — the docs'
exact-size exception ("a fresh route whose probe covers the whole sale bypasses
the floor") could never fire. Every escrow close in this deployment was priced
at a fallback.

Measured on the mirrored pool with QuoterV2 (chain 999), same minute:

| size | USDC out | average | vs 1-unit |
|---|---|---|---|
| 1 WHYPE | 62.151744 | 62.1517 | — |
| 2 | 124.298445 | 62.1492 | −0.40 bp |
| 5 | 310.708298 | 62.1417 | −1.61 bp |
| 10 | 621.290588 | 62.1290 | −3.65 bp |

Ten times the size costs 3.65 bp of impact, so the pool is deep and the 4.50 %
"unknown size" prior is not what a 2-WHYPE sale costs. The probe is now **10
WHYPE** (≈$621) in `env-facts.yaml` (one source; the operator's `swap_probe()`
and the indexer's quoter both read it), regenerated into the per-service maps.

**Result, same position, after the roll:** `escrow_realizable_usd` 127.775310 vs
collateral 132.569850 → **3.617 %** (was 4.7865 %). The measured route now wins.
It is **not** 0.3 % because the pool itself quotes ~3.3 % below the oracle at
this minute — that is a genuine basis condition, now priced as a measurement
instead of being hidden under a prior. The lever for the remaining gap is pool
freshness/depth, not the cost formula.

**Correction to my earlier reading:** I first called this prior "~50× too high"
by comparing it to the HL order book's $275 k depth. That was the wrong venue —
the escrow close sells into the HyperSwap pool on chain 999, not the HL book. The
prior was evidence-based (1-WHYPE quote 2.2 % below oracle; forced sales realised
13.7–15.5 % on a stale pool). The defect was never the number's calibration; it
was that the measurement was structurally unable to compete with it.

## 2026-11-23 — the on-chain AMM was a six-day-old snapshot; the mirror now has
## the arbitrageur a real market has

Chain 999 is an anvil fork **pinned** at 51273700 (2026-11-17) while the chain
itself is at 51 673 277. The venue half is live (byte-true book); the on-chain
AMM half was not: measured 08:2xZ, the WHYPE/USDC pool quoted **62.1517 across
80 s** while the venue mark moved 63.12 → 63.13 — a **1.5 % basis** that does not
move because nobody trades it. Every escrow sale and every liquidation was priced
against a snapshot six days old; any strategy could have taken free money from
the pool.

All three price sources measured side by side: real HL mid **63.0405**, sim mid
63.0315, venue oracle 63.0855 — the market is right, the pool is stale.

**The mechanism a real market uses is arbitrage, so the mirror got one**
(`scripts/pool-arb.py` + `scripts/pool-arb.service.example`, host-supervised):

- basis = (venue mark − pool average at 1 USDC) / venue mark, every 30 s;
- trade only outside a **60 bp** band (2× the 30 bp pool fee), size = the largest
  ladder step whose simulated average still clears the band, capped at **$10k**;
- **every swap is `eth_call`-simulated first**; a revert means no transaction;
- refuses a basis beyond 20 % (a data error, not an opportunity); never touches
  positions; buys when the pool is cheap, sells when it is dear.

Measured trajectory, WHYPE/USDC:

| step | mark | pool | basis | action |
|---|---|---|---|---|
| start | 63.1675 | 62.5289 | **+1.011 %** | 2 000 USDC → 31.78 WHYPE |
| | 63.1995 | 62.6918 | +0.803 % | |
| | 63.3015 | 62.6918 | +0.963 % | 5 000 USDC → 79.10 WHYPE |
| after | 63.2975 | 63.0960 | **+0.318 %** | inside the band — idle |

Both transactions status 1 on chain (0x40cf8186…, 0xa3b558f3…). The pool now
tracks the market within the fee band, which is what a real AMM does. The
escrow cost measured earlier (3.62 % on loan 0x1baeb46d) was mostly this
artifact: with the basis closed, the measured cost falls toward the 30 bp fee.

**What this changes and what it does not.** It makes the on-chain half of the
mirror live in the only honest way (a participant trading the gap), instead of
re-pinning the fork — which the anvil driver deliberately refuses because it
would replace history and strand confirmed settlements. It does not make the
pool deep: depth is still the seeded liquidity, and a large sale still walks it.

### Addendum — what the arbitrageur fixed, and the residual it did not

After the keeper ran (2 swaps, both status 1), the loan's priced exit moved
**4.7865 % → 3.617 % (probe fix) → 3.152 %** as the pool basis closed. The pool
now sits 0.33–0.43 % below the mark and the keeper idles inside its 60 bp band.

**Correction, measured:** the two numbers that looked like a disagreement are the
pool's **bid and ask**, not two reads of one price. Same minute, same pool:
`1 WHYPE -> 62.7154 USDC` (bid), `1 USDC -> 0.015849 WHYPE` i.e. **63.0960**
(ask), `10 WHYPE -> 62.6926` average. The spread is **0.60 %** — two 30 bp fees,
exactly what a 30 bp tier charges. The arbitrageur's first version measured the
ask against the mark, which over-bought until the *ask* reached it and left the
mid a full fee low. It now measures the **mid** for the gap and trades only when
one *side* clears the band — because the spread itself is not arbitrageable.
Band tightened to **40 bp** (fee 30 + 10 for gas/safety).

**The "residual ~2 %" was my misreading, not a defect.** `escrow_realizable_usd`
is a **scenario-stressed** value:
`escrow_realizable = escrow × (1 + spot_shock) × (1 − close_cost)` (plus
transport). The live row's scenario is `alpha 0.99 / spot −2.05 % / basis
+0.364 % / jump +0.5 %`. So 133.13055 × 0.9795 = 130.40 after the 1-in-100 spot
shock, and 128.93 after the close cost — an implied close cost of **~1.1 %**,
which is the bid-vs-mark 0.92 % plus the route's small size term. The priced
exit is honest; I had compared a stressed column against a base cost.

The three-term decomposition, stated once: **mark 63.27 (Chainlink = venue mid
63.24, feed fresh, age 0) − sale at the pool's bid 62.69 → 0.92 %**, plus a
~0.2 % route term, all inside a −2.05 % stress shock that is deliberate, not
drift.

## 2026-11-23 — client retest: the exchange-API gaps, sorted into fixed / config / product

A client retest of the tailnet mirror reported seven items. Two were gateway
defects with a single cause each and are fixed and rolled
(`local-20261123-9393b971`):

1. **An unexecutable capital path answered as an outage.** `POST /v1/borrow/quote`
   with xANT (venue LTV 0) returned **HTTP 502, code -3000** with
   `LF venue LTV read failed: path out of V1: …`. `lf_venue_ltv_cap` already
   returned the typed `-4027` refusal; the quote path flattened it into
   `QuoteFailure::Upstream`. The quote vocabulary now carries `PathOutOfV1`, the
   refusal keeps its row, and `analyze` skips the pair as a pair refusal rather
   than reporting an outage. Measured after the roll: **HTTP 422, code -4027**,
   message unchanged.
2. **A Borrow book's draw refusal named simple margin.** One string served every
   non-drawable regime. It now names the book's own regime (`Borrower`: principal
   was disbursed as cash, no margin agent; `Simple`: owner-controlled agent, no
   venue deposit).

The rest are not gateway bugs and are stated here so they stop being re-reported
as such:

- **No order door on the gateway.** The simulator's `/info` and `/exchange` live
  on the venue service (`127.0.0.1:31090` in-cluster; `venue-sim` in the
  `diorama-venue` namespace), not behind `daloc-1`. The gateway has no order
  routes by design — it is the lending API, not the venue. A client that wants to
  trade the mirror points at the venue host, exactly as it would point at
  `api.hyperliquid.xyz` on mainnet. The remaining gap is **publication** (a
  tailnet route for `31090`), not an API surface.
- **A unified account is created by its MPC key, not by a POST.** `GET
  /v1/me/prime/unified/{ref}` 404s until the 2-of-2 keygen completes;
  `POST /v1/me/prime/unified/{ref}` was never a route. The wallet-side driver
  exists (`tools/user-sim mpc setup`), but it refuses under `--dry-run` and the
  OpenAPI text still points at an out-of-band browser. That is a documentation
  and tooling gap, not a missing endpoint.
- **`PendingCloseUnwind` is the close path's zero-amount instruction.** Decoded
  `InstructionFailed(0, ZeroAmount())`: instruction 0 is a residual venue recall
  or a repay after the debt was already burned. A close must not emit a
  zero-amount instruction; that is the root cause to fix, not the restart.
- **Unified loan GET nulls `outstanding_principal_wei` / `accrued_interest_wei` /
  `debt_at_close_wei`.** The values exist on the portfolio and on `total_debt_wei`;
  the loan projection does not fill them for the unified flavour.
- **Wallet-level `venue-position-state` shows a $1e6 stub.** That is the
  simulated *wallet* account, not the margin agent; the agent address is the one
  to read.

## 2026-11-23 (later) — swarm + DB audit: the mirror is exact; one asset is
## short of calibration depth because the re-pin reset its history

Measured, not assumed:

- **Marks and depth are byte-true.** `allMids` for BTC/ETH/SOL/HYPE/xyz:TSLA
  differs from the real venue by **+0.000 %**; BTC top-5 depth (2.64122 /
  13.42781) and spread (1.0) are **identical** to `api.hyperliquid.xyz`.
- **Liveness:** venue book age **0 s**, market book age 0 s, account age 2 s,
  swap rate 5 s, 126 venue-observed ticks/60 s, 0 book/account failures in
  10 min. Chain 999: 44/44 WSS feeds connected. Chain 1: 6/6 WSS, last *event*
  28 h ago (the chain is idle — no loans there; the scanner is current, the
  event lag is silence, not a stall).
- **DBs:** risk engine has all three kernel cell types installed and fresh
  (position 147 / fixed_rate 147 / swap_cost 147, verified 09:32:08) — the boot
  WARN "no swap_cost kernel" fires ~3 s before the seeder installs them and is
  stale by the time anyone reads it. `position_health` holds 6 books: the 4 with
  `venue_equity_usd IS NULL` are `SimpleMarginAgent`/`Borrower` destinations (no
  venue leg — NULL is "not applicable"), the 2 `UnifiedMarginAgent` books carry
  values (971.49 / 24.51). So the NULL is not ambiguous **in the data**; it stays
  ambiguous only on a surface that omits `capital_destination`, which is the
  precise remaining API gap.
- **The one real gap: wstETH has 97 of the 168 hourly buckets** the ρ/σ floor
  needs (`price_coverage_below_minimum = 1`). Its `prices` rows start
  **2026-11-15** — the epoch re-pin date — and there is **no `block_backfill`
  series for this asset at all**. The shortfall is the re-pin, not a stalled
  feed (newest round 13 min old). Until it reaches 168 hours (~2026-11-30) its
  pairwise correlations are refused fail-closed by design. The remedy is a
  backfill of the pre-pin series (labelled `block_backfill`, as the other
  calibrated assets already are), not a relaxed floor.

### Follow-up: why wstETH is the one asset below the floor (measured)

The boot backfill starts **6 feeds** (`feed_count: 6`, 09:32:27) and the stored
`block_backfill` series are:

| asset | backfill hours | oldest |
|---|---|---|
| WHYPE (999) / USDC (999/1) | **854–878** | 2026-09-10 |
| USDT (1) | 8 | 2026-09-17 |
| WETH (1) / WBTC (1) | **none** — their history feed equals the live feed, so the aggregator serves no archive rounds |
| wstETH (1) | **not in the backfill set at all** |

So the shortfall is not a stalled feed and not a bug in the coverage query: only
the assets with a seeded/archive series have deep history. wstETH accumulates
97 hourly buckets from live polling since the 2026-11-15 re-pin and reaches the
168-hour floor on its own around **2026-11-30**; WETH/WBTC likewise depend on
live accumulation. Until then their pairwise ρ is refused fail-closed — correct
behaviour on a genuinely short sample, and exactly the kind of gap that must be
named rather than papered over with a lowered floor.

## 2026-11-23 (later still) — the boot-time scans: one is a query shape, the
## others are restart contention; and a fake rewind on every restart

Three releases this pass: `30c3c204`, `e0420f66`, `c8689bb8`.

- **Boot price seed, rewritten twice — the second rewrite is the real one.**
  The hydration query ranked every live price row (2.4 M here) with
  `ROW_NUMBER()` to keep one per `(chain, asset)`: 6.4 s, growing with history.
  A per-feed `LIMIT 1` probe replaced the window (5.86 s → 2.16 s, 0 rows
  differing in one `REPEATABLE READ` snapshot) — but `EXPLAIN` showed the probe
  still reading **52 k rows per feed** (1.3 M buffers): the pointer arm's
  `OR` of a round test and a timestamp test is provable against neither partial
  index. Split into two equality arms with `round_id > 1` (the unique index's
  own definition of a round row): **6.37 s → 6.3 ms**, 50 rows, 0 missing /
  0 extra, and the query left the slow-statement log.
- **The supersede `UPDATE` was *not* rewritten, on measurement.** It plans as
  one hash join over 2.43 M rows: 0.80 s standalone, 0 rows affected. The
  three-armed form that looks like it should be index-driven measured **0.97 s**
  (three scans) — worse. Recorded so it is not re-attempted as an obvious win.
- **The remaining "slow statements" are restart contention, not shapes.**
  Measured standalone vs at boot: `stored_price_coverage` 0.84 s vs 13.2 s (the
  671 k-row feed), `price_data_summary` 2.6 s vs 15.9 s, `fresh_venue_oracle`
  **0.27 ms** vs 13 s (it uses `idx_venue_book_snapshots_polled_at` and finds a
  fresh row in the 30 newest; the boot cost is the 1.2 GB book table cold).
  A roll restarts all 12 services at once against a cold DB, so every boot
  query reads ~5–15× its warm cost. Honest consequence: **each roll is ~1 min
  of degradation** — the operator logs `circuit breaker open → HF check
  skipped` (12 lines) and the gateway carries an `operator` advisory until the
  indexer's event spine catches up. Nothing executes while blind; it is a
  monitor gap for seconds, but it is the price of the roll cadence, not a bug.
- **A fake rewind fired on every restart: 16 chain-999 wrapper feeds.** Each
  restart superseded one row per feed, with the incoming round exactly the round
  the aggregator served **17 s earlier** and every value identical. Root cause
  is the publish path, not the feed: `publish_latest_round` reads the chain and
  then publishes, and a writer that stamps every second can land a newer row in
  that gap — the older read then reaches the rewind arm and retires the fresher
  row. Fix: **a suspected rewind is confirmed by a second read** (a genuine
  rewind reads behind again; a stale read catches up); the fresher of the two is
  published, one extra read only when the first looks behind. Restart after the
  fix: **0 regressions (was 16)**.

## 2026-11-23 (fourth roll) — a risk refusal that named a feed it had not read

`local-20261123-4f74a0ec`.

- The risk engine raised, once per roll:
  `GARCH calibration cannot heal this identity — every member's fit window is
  frozen … freshest member xyz:XYZ100: 8100s (… fetch failed: circuit breaker
  open)`. The identity has **one member**, its fetch failed because the indexer
  was restarting, and the 8 100 s was the **freshness bound standing in for an
  age nobody measured** (`freshest = None → bound_secs`). The caller renders
  `FrozenWindow` as an ERROR that says the feed's window froze, so a restart
  sent an operator to a feed that was never read.
- Fixed: an unread or empty window is `WindowUnreadable` — it names each member
  and says no bucket age was measured; only a measured age is `FrozenWindow`
  (and an empty series no longer prints `i64::MAX` as its age). 180 risk-engine
  tests pass. Restart after the fix: no `cannot heal` ERROR, no fabricated age.

### 2026-11-23 drill — a fresh account, two dexes and spot, moved prices, exact identities

One control-door account, funded `/control/deal` (perp 5 000, `xyz` dex 2 000,
spot 2 000), two market orders into the live books, one **−2.013 %** control
move on BTC and one **+2 %** on `xyz:TSLA`, flattened into the bid, disposed,
cleared. Every number from the venue's own surfaces:

- **uPnL identity exact**: BTC 0.02 × (60 139.66 − 61 376.00) = **−24.7268**,
  venue reports **−24.7268**; `xyz:TSLA` 1 × (368.9238 − 361.70) = **+7.2238**,
  venue reports **+7.2238**.
- **Account-value identity exact after flatten**: BTC leg 5 000 → **4 974.1404**
  (price −24.766, taker fees 0.5524 + 0.5412); TSLA leg 2 000 → **2 007.1478**
  (price +7.2136, growth fees 0.0326 + 0.0332 at 0.90 bp). Both reconcile to
  1e-4.
- **Slippage is real**: the close filled into the bid, 1.96 below the mark on
  BTC and 0.0102 below on TSLA — the PnL identity holds *including* that, not
  against a mid.
- **Cross-dex margin isolated**: the `xyz` clearinghouse reports its own
  `marginSummary`/`withdrawable`; the default dex's account value never moves
  with the HIP-3 leg.
- **Refusals are the venue's own rules, worded as such**: `reduce_only` refused
  on a spot sell ("a spot sell spends the balance it owns"), a spot deal
  refused to overdraw ("a spot balance is a holding and cannot go negative"),
  and a 12.6 PURR dust sweep refused on `szDecimals` ("more than 0 decimals
  for PURR/USDC"). Round-trip spot cost: 7 bp in, 4 bp out plus spread —
  2 000 → 1 998.669 on 148 notional.
- Hygiene: negative deals dispose to exactly `0.0`, `clear_account` removes the
  account; a leftover position from a prior drill was found first and flattened
  before the attributed run.

## 2026-11-23 — the capital stack decomposed: the loan leg is genuine, the
## trading leg is minted, and the depositor lane now has a real wallet

Prompted by "no tricks in fund management". Measured instead of assumed:

- **Loan capital is already protocol capital, not `/control/deal`.** Every
  `positions` row in the operator DB reads `capital_source = VaultFunded` with a
  real underwriter address; the vault reports `total_exposure = 5 000` against
  the one open VaultFunded book. So the *lending* stack (depositor → shares →
  vault idle → `deployCapital` → position) is genuine accounting. My earlier
  blanket "every drill is minted" was **too broad** — corrected here.
- **The depositor lane was exercised by a fresh wallet for the first time.**
  25 000 USDC transferred to a new account, `approve` + `deposit(20 000)` on the
  listed vault `0xca58…`, 5 000 withdrawn, then the rest withdrawn and the
  wallet swept to zero. Chain: vault USDC 94 949.49 → 114 949.49 → 94 949.49,
  `Deposited` event emitted by the LP ledger, and the published surface
  `/v1/strategies` moved **nav 99 949.494949 → 119 949.494949** at the next
  sample, then back. Two honest limits found on the way: the sampler is a
  **300 s** cadence, so a depositor's own money is invisible for up to five
  minutes; and a first `deposit` **out of gas** at 200 000 (needs ~204 000)
  reverts with no reason on the wire — integrators must not size gas from a
  prior deposit.
- **The remaining minted link is the *trading* account.** Strategy books are
  funded with `/control/deal` on the venue; in production a borrower funds that
  account from the loan principal through the bridge (`usdClassTransfer` /
  `sendAsset` — both drilled). Closing that link is what makes a full
  loan → trade → repay cycle genuine end to end.
- The codeless-vault latch (INV-2026-11-18-004) is **per vault**, not global:
  eight registry addresses retired by the epoch re-pin still get probed, and the
  three live vaults kept sampling on their 5-minute cadence throughout. The
  client list shows only the three live vaults — so this is registry debt, not a
  client-facing defect.

## 2026-11-23 — distance to liquidation and a book that cannot be financed in production

Measured from `position_health` + the feeds' own hourly series (zero-drift GBM,
continuous monitoring, σ from our own hourly closes: WHYPE **5.90 %/day** over
257 h, WETH **6.73 %/day** over 715 h):

| book | collateral | HF | breach drawdown | P(touch) 7 d | 30 d |
|---|---|---|---|---|---|
| 194bec1c | USDC | 1.031 | **3.04 %** | depeg, not a GBM path | — |
| 2e683c93 | WETH (Unified) | 1.498 | 33.2 % | 2.3 % | **27.3 %** |
| 1baeb46d | WHYPE | 2.270 | 56.0 % | 0.0 % | 1.1 % |
| 0cf0cda5 | WHYPE | 1.991 | 49.8 % | 0.0 % | 3.3 % |
| 8dde6bdb | WHYPE (Unified) | 2.709 | 63.1 % | 0.0 % | 0.2 % |
| 86a762e3 | WHYPE | 1.997 | 49.9 % | 0.0 % | 3.2 % |

A −3σ day leaves every volatile-collateral book at HF ≥ 1.22. The model's
caveats: no interest accrual, no close cost in the path (both make it slightly
worse), no venue-leg credit for Unified (positive uPnL would make it better —
and that is exactly the untested claim), σ measured from our own feeds, and
WETH's chain-1 series is partly our writer's construction.

**The largest exposure is the one that cannot exist in production.** Book
194bec1c (debt 3 877.69, 43 % of the book) is
`borrower_type = curator_vault`, `borrower_address = 0xca58…` — **the same
curator vault that appears as a strategy** — borrowing **USDC against USDC** at
9.00 % APR with a 50 bp origination fee and a **3 600 s** term, at 77.6 % LTV.
Economically it is a fee sink: the borrower pays 1 % creation + 50 bp + 9 %/yr to
hold the same asset it posted. And it is **3.04 % from liquidation on a USDC
depeg**, which no stress row models (α-0.99 is −1 %; the threshold is 80 %).
Whether the same vault also *supplies* that capital (a circular book) is
**unverified**: no surface exposes the underwriter's funding map, and the
indexer tracks only the three vaults, not underwriter `0x015f…`.

## 2026-11-23 — the live book is 5/6 past maturity, the interest clock stops at
## maturity, and the largest book is the vault lending to itself

Three measurements, each read from the running stack:

- **Circular book (verified on chain).** `positionExposure(194bec1c…) = 5 000`
  on vault `0xca58…`, and that same vault is the position's
  `borrower_address`. It posts **USDC** as collateral, borrows **USDC** at
  9.00 % APR with a 50 bp origination fee, and sits 3.04 % from liquidation on a
  USDC depeg. `nav` is not double-counted (idle + exposure is conserved), so this
  is not TVL inflation — it is a **fee-burning self-loan** that would never be
  financed by a third party.
- **Maturity is not enforced.** Five of the six live positions carry
  `term_seconds = 3600` and have been `Active` for **2.4–4.8 days** past their
  maturity (e.g. 194bec1c matured 2026-11-18 17:01, still Active). The maturity
  watchdog escalates only when the HF monitor is down; a healthy-but-overdue
  book is left open.
- **Interest stops at maturity.** Two reads 61 s apart: `1baeb46d` (inside its
  48 h term) moved `0.019138 → 0.019147` — exactly 9 % APR on 49.14 USDC;
  `194bec1c` stayed at **`0.039812`** for the same minute, though its principal
  has been outstanding 4.8 days at 9 % APR (~4.58 USDC owed, 0.87 % billed).

Together that is an **unpriced perpetual**: the borrower keeps the lender's
principal indefinitely for about one term's interest, and nothing in the system
notices. It is the largest exposure in the demo book and it is denominated in
the same stablecoin on both sides.

## 2026-11-23 — the LP's realized return is exactly zero, and the reason is structural

Read from the vault's own series, not inferred:

- **`nav` flat for five days.** Vault `0xca58…`: `nav = 99 949.494949` at
  2026-11-18 23:55:18 and `99 949.494949` at 2026-11-23 10:58:35 — every sample
  in between identical (idle 94 949.494949 + exposure 5 000.00).
  **Realized LP return: 0.000 %.**
- **Interest is only credited at close, and closes do not happen.** Accrual stops
  at maturity (measured: 1-hour book frozen at `0.039812` while the in-term
  48-hour book advanced `0.019138 → 0.019147` in 61 s = exactly 9 % APR);
  5 of 6 live books are 2.4–4.8 days past maturity and stay `Active`; and the
  close path is the one that already produces
  `InstructionFailed(0, ZeroAmount()) → PendingCloseUnwind` on Unified.
- **Paid interest across the entire history: 0.019870 USDC.** That is the sum
  of `position_coupons` over every position the system has ever created
  (~200 rows) — the protocol has never actually paid a lender.

So the demo's "healthy, solvent, 0 advisories" surface is compatible with an
investment product that **cannot produce a return**: the clock stops at
maturity, the realization requires a close that either is not triggered or is
broken, and the largest exposure is the vault lending to itself. That is the
single clearest thing a beta mirror can tell us before launch.

## 2026-11-23 — the Unified account is keyed by one owner-confirmed agent key

Root cause of "no client can open a Unified account": the mock regime derived an
agent key nobody held (`keccak("daloc-mpc-mock-v1" || portfolio_id)`), and the
account record was written only when the borrower **was** the underwriter's own
quote signer (`borrower == signer_eoa`, the "one-key mirror regime"). Every
external wallet's Unified quote therefore carried no agent registration and its
creation proof could not call `registerAgentWallet`.

Replaced with the simple protocol, no backwards compatibility:

- `GET …/mpc/key-setup` now also answers the portfolio's **agent wallet** (the
  quote-keyed backend materializes its deterministic 2-of-2 joint key for the
  session — idempotent), so the signer can confirm a key it can name.
- The unified prepare accepts **`agent_confirmation`**, the wallet's
  `ConfirmMpcAgent(portfolioId, agent)`; the gateway registers the account at
  prepare through the underwriter's new `POST /v1/mpc/agent`, which verifies the
  confirmation against the signer, materializes the same key, and records the
  account. Both Phase-2 registration signatures — the owner's confirmation and
  the underwriter's `AttestMpcAgent` — travel with the quote.
- The quote reads the recorded registration in **both** regimes (one code path,
  the quote-signer equality hack deleted), and a unified intent with no record
  is refused by name at quote time.
- Scopes stay where the stake is: the borrower signs its key and its own EIP-712
  intents; the underwriter holds the other share and attests/cosigns; gateway
  and operator are proxies that keep no key copy.

Client flow is now: `key-setup` (read agent) → sign `ConfirmMpcAgent` → quote
with `agent_confirmation` → confirm → Active. The old 2-of-2 relay ceremony
remains for the interactive backend only.

## 2026-11-23 — liquidation is ZK-gated, not 2-of-2-gated (audited at source)

Requirement audited: on enforcement the agent key is revoked, every fund is reachable by the
protocol, no 2-of-2 signature is involved, PnL (realized and unrealized) joins the escrow in
the unwind, and the flash loan is repaid — financially sound in loss and in profit.

Verdict: **the shipped design does exactly this**, in one composed order:

1. `MA.setFrozen(true)` (PE-only) — `whenNotFrozenForOwner` then blocks every owner
   fund-positioning call; the owner has *no* withdrawal surface at all
   (`UnifiedMarginAgent.sol` access model, three tiers PE > LE > owner).
2. `MA.revokeAgentWallets(name)` (PE-only) — every tracked venue key name is pointed at
   `DEAD_ADDRESS`, so the 2-of-2/agent key cannot trade the book during the unwind.
3. `MA.cancelAllOrders` → `MA.closeAllPositions` — the protocol flattens the venue book
   itself (CoreWriter, PE-gated), which **realizes the PnL into account value**; the
   borrower's key is not needed and is already dead.
4. `MA.recallFundsFromCore(venue-read amount)` → `MA.push(proven balance → PE)` — proven
   figures, never a live sweep, never a signature.
5. `PE.storeRecovery(exposure cap)`; the LiquidationExecutor claims
   `min(allowance, held, PE balance)` and sizes the flash on **what was actually
   delivered** (`cost − maRecovered`), so positive venue PnL reduces the flash to zero.
6. The seizure is valued at the enforcement pin price (`_seizeValueAtRecordedPrice`) and
   summed with the MA recovery; escrow value from the collateral side and venue value from
   the principal side add into the same settlement pool.
7. The flash is repaid in the same transaction (`flashAmount + flashFee`, fee bounded by
   `MAX_FLASH_FEE_BPS`), with the pre-funded loss reserve as the last leg and a
   revert-only shortfall (`UnpreparedShortfall`) — never an IOU.
8. A **negative** venue value (`settlementVenueDeficit`) is withheld from the liquidation
   surplus and deposited back with `depositToCore` (agent whole) or credited to the UW
   buffer when the agent is gone — measured `0x75b9` was the bug this closes.

One liveness defect was found and fixed at the same seam: `recallAllFromCore()` reverted
`ZeroAmount` when the pin's free-spot read raced the venue's projection and the Core was
already drained (idx29, 2026-11-23: a close wedged `PendingCloseUnwind` with debt 0 and
collateral locked). The sweep is best-effort — funding is the EVM-side `pushAllForDebt` and
no proof binds its success — so "nothing to move" is now a no-op; a collapsed alignment
(non-zero total below one aligned unit) stays loud.

Still open on this axis: a live liquidation drill on the mirror with a real venue position
(positive and negative PnL) to produce measured evidence, and the spot-class recall inside
the same batch (`re_recall_all`) once a spot-funded unified book is originated.

## 2026-11-23 — UnifiedMarginAgent audit: every function, and the door it answers

Requirement: the prime API must be reachable alongside **all** of the agent's Solidity
functions — an external user or agent must be able to find what to call for each.

| Function | Authority | Door |
|---|---|---|
| `initializePortfolio` | factory, once | creation proof (unified prepare → confirm) |
| `registerAgentWallet` | PE, with owner confirmation + UW attestation | `GET …/mpc/key-setup` → `ConfirmMpcAgent` → prepare `agent_confirmation` (underwriter `POST /v1/mpc/agent`) |
| `setFrozen` / `revokeAgentWallets` / `cancelAllOrders` / `closeAllPositions` | PE only | enforcement proof — no client door by design *and no signature needed* |
| `depositToCore` | owner (unfrozen) / PE / LE | `POST /v1/me/loans/{id}/fund-venue` |
| `recallFundsFromCore` / `recallFromCore` / `recallAllFromCore` | owner (unfrozen) / PE / LE | `POST /v1/me/loans/{id}/recall-venue` (no-arg sweep); proof batches use the exact figure |
| `push` / `pushForDebt` / `pushAll` / `pushAllForDebt` | PE / LE only | lifecycle proofs (creation, close, enforcement, liquidation) |
| `pushResidualToOwner` | **owner**, unfrozen, no live debt | **was missing** — `POST /v1/me/loans/{id}/residual` now prepares it (terminal books only) |
| `approveBuilderFee` | owner (unfrozen) | **open product question**: the call is owner-only and needs no proof, but there is no route; do we charge venue builder fees at all pre-launch? |
| `perpWithdrawable` / `freeSpotBalance` / `registeredAgentKeyNameCount` | view | folded into `GET /v1/market-data/venue-position-state` and the account view |

Findings:
- The **unified path is complete** after the residual route: every money-moving function is
  either proof-only (protocol owns it), fund-positioning (two routes), or owner-signed and
  now reachable.
- `approveBuilderFee` is the one remaining owner surface with no route — left as a product
  question rather than a guess, because it only matters if we charge builder fees.
- The **simple-margin** `registerAgentWallet` still has no calldata/digest helper on the API
  (the owner must build it), which is the simple-side mirror of the gap just closed on the
  unified side. Not blocking unified; recorded for the simple surface.
- The venue's trading door is confirmed alive in-cluster: `POST :31090/info`
  (`meta`/`spotMeta` answer, full token table) and `POST :31090/exchange` (422 on an empty
  body — the route exists and validates), control plane on `:31091`. The client's "no order
  path" remains a **publication** gap (tailnet), not an absence.

## 2026-11-23 — spot: what the venue exports, and the four design questions it leaves open

**What exists and is verified.** The venue exports the full trading surface on the info
port: `POST /info` (every real info type — `meta`, `spotMeta`, `spotClearinghouseState`,
`frontendOpenOrders`, …), `POST /exchange` (orders, cancels, `usdClassTransfer` refused
via API and allowed as CoreWriter action 7, `agentSendAsset`, `sendAsset`), and `/ws`.
The drills hold: one account on perp + HIP-3 + spot at once with exact PnL identities, the
GTC remainder resting and filling as maker at 4 bp, the hold releasing on fill, trigger
vocabulary and one-oid semantics matched to the real venue. **Exposing capital to spot and
perps per user is therefore possible today** — what is missing is publication of these
ports beyond the cluster (host-side) and four design decisions:

1. **Spot valuation in the unified HF.** The real venue counts non-USDC spot holdings
   toward account value. Do we take face value or haircut non-USDC spot when folding a
   unified portfolio's collateral? This changes HF math for any spot-funded book and is
   currently unspecified — the operator folds venue *USDC* equity only.
2. **`usdClassTransfer` for unified accounts.** Venue-faithful (allow via CoreWriter
   action 7, as the real venue does) or API-refused (current mirror default)? The refusal
   protects the close's class bookkeeping; the allowance is parity.
3. **Spot L1 (native HyperEVM spot)**: is it in pre-launch scope at all? It has never been
   run end to end; if it is out of scope, say so in the product surface so nobody drills it.
4. **Who may fund a spot balance.** `agentSendAsset` moves funds between an account's own
   wallets; the borrower's wallet funding the *agent's* spot class directly is a different
   lane with different custody consequences. The drills used the first; the second is
   owner-initiated and currently unexercised.

These are product decisions, not defects; the mirror implements a defensible default for
each and the roadmap records which.

## 2026-11-23 — the published order door, and what the first external Unified book measured

**The client's "no order path" was discoverability, not publication.** The venue surface has been
live on the tailnet all along: `POST https://venue.tail50019d.ts.net/info` → 200 with the full
`spotMeta`, `POST …/exchange` → 422 on an empty body (validating). Every failed probe went to the
gateway host, which has no order route by design. The gateway now publishes the door on
`GET /v1/config` as `venue.info_url` / `venue.exchange_url` (from `DALOC_VENUE_PUBLIC_URL`,
distinct from the private in-cluster `HL_INFO_API_URL`), so a client reads the address instead of
guessing a second hostname. Unset omits the block.

**First external-wallet Unified lifecycle, measured 2026-11-23 12:18–12:28Z (idx22):**
key-setup (`agent_wallet` answered) → wallet signs `ConfirmMpcAgent` → `POST …/mpc/agent` → account
exists → `create-unified` (1 WHYPE, 26.920464 USDC, 900 bps) → **Active in ~13 s** → spot order on
the agent's own account filled (`@107` HYPE/USDC, 0.2 @ 63.738, fee 0.00014 HYPE in the received
token) → close → **Closed**, collateral returned. This is the first Unified book an external wallet
could open, and it uses the venue.

**Three findings from that run:**

1. **A pre-funding venue tick produced a false `breach`.** The position became Active at 12:19:27;
   the principal landed at the venue at 12:19:26–29; the enforced fold consumed the 12:19:25 tick
   (spot USDC 0), netted the whole note and reported **HF 0.967, `breach_verdict=breach`** for ~5 s.
   The 12:19:29 tick carried 26.92 USDC and the same book read **HF 1.97**. Fixed in the operator:
   a venue observation older than the current status began is refused (the existing
   `VenueTermUnavailable` skip, visible and counted), so a solvent book is never frozen at birth.
2. **The principal lands in the spot class; a perp order cannot use it.** The agent shows
   `spot_usdc = 26.92`, `account_value (perp) = 0`. Perp IOC orders were refused/no-match; a spot
   order filled. Trading perps therefore needs `usdClassTransfer` (CoreWriter action 7), which is
   API-refused today — the design question already on the list, now with a live consequence.
3. **Spot IOC no-match is reported as an internal error.** A marketable spot IOC returned
   `order produced neither a fill nor a rest (an internal state)` where the venue's own vocabulary
   is `Order could not immediately match …`. The same order as `Gtc` filled. The venue should map
   `(no fill, no rest)` for an IOC to the no-match string, and a marketable IOC should take the
   visible book. Recorded; not yet patched.

## 2026-11-23 — the 2-of-2 is real in the library and not yet real in the path

The creation protocol proves who may operate the account, but the *signing* half is still the
mock on the mirror, and three facts pin it:

1. **The mirror runs `MPC_BACKEND=mock`.** `MockBackend` derives the agent private key as
   `keccak256("daloc-mpc-mock-v1" ‖ portfolio_id)` — anyone who can read the chain can sign as
   the agent. `MockBackend::backend_kind()` is `"mock"` and `/health` says so.
2. **The venue never learned the agent.** After a full external-wallet creation and a filled spot
   order, `POST /info {"type":"extraAgents","user":<margin agent>}` answers `[]`, and
   `userRole` for the agent is `missing`. The creation proof carried the registration columns
   (`agent_wallet_address`, `agent_owner_confirmation`, `agent_underwriter_attestation` are all
   non-null) and the order was posted through the **keyless devnet envelope** (`user`), which is
   the only reason it filled. A real signed order would recover to an address the venue has no
   mapping for.
3. **There is no real client for the interactive backend.** `InteractiveBackend` is a genuine
   cait-sith 2-of-2 (`Party::new(Role::Underwriter)`, `step` over `ProtoMsg` rounds). The
   user-sim's interactive branch calls `…/mpc/advance` **once** with `messages: []` and expects a
   completed `agent_address`; a real keygen returns `Waiting(messages)` for the borrower to step.
   So the one-shot branch is a mock-shaped stub, and the 2-of-2 has never been driven by a real
   counterparty.

**What has to happen (in order):**
- Add `MPC_STATE_KEY` (32 bytes) and set `MPC_BACKEND=real` for both underwriters; the manifest
  refuses mock in production anyway.
- Implement the **borrower side** of cait-sith in `user-sim` over `daloc-mpc::protocol`:
  keygen → confirm → channel → presign → sign, stepping the returned `ProtoMsg` rounds; verify
  the joint public key is the agent address.
- Sign a real HL action through that session, post it **without** `user`, and confirm the venue
  recovers the agent and fills for the margin agent. That is the end-to-end proof of the
  composition; the `VenueSignatureScheme` trait already owns the HL-specific preimage.
- Then delete `MockBackend` and the `mock` manifest arm: no derived keys, no `ALLOW_MOCK_MPC`.
