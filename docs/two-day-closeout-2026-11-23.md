# DALOC — two-day close-out (2026-11-22 → 2026-11-23)

> **Superseded on the key regime.** This dated report describes a shared-key design that was removed the same day; the agent key is one key the owner holds ([evaluation-matrix.md](./evaluation-matrix.md) §1). Read its key sections as history.

Companion to [`48h-production-test-2026-11-23.md`](./48h-production-test-2026-11-23.md) and
[`evaluation-matrix.md`](./evaluation-matrix.md). This file is the verdict on the two days:
what changed in the product, what the mirror actually proves, which assumptions were wrong, and
what is still unmeasured.

Every figure below is read from the live mirror (operator DB / `/health`) or from a named
commit; nothing is inferred.

---

## 0. State at close-out

- Live generation `local-20261123-93dc3ef6`: healthy, `dry_run=true`, `environment_class=mirror`,
  all dependencies healthy, `venue_info: ok`, 12 816 price events ingested, 0 advisories.
- Generation `local-20261123-43302a64` (single-key agent, signed-order client, venue door):
  images built, roll in progress at the time of writing.
- Operator DB: **404 positions** — 332 Closed, 46 Failed, 10 Liquidated, 10 Cancelled,
  **6 Active**, of which **5 are past maturity**. 290 coupons issued.
  368 intents `Matched`, 47 `Expired`. 10 enforcement settlements.
- Agent-key state: 95 `Registered`, 18 `Pending`, 1 `Revoked` (290 legacy rows predate the column).
- Risk engine: 8 551 calibration runs.

## 1. What the product gained

| Change | Commit / evidence | Why it matters |
|---|---|---|
| Venue door published on `GET /v1/config` (`venue.info_url`, `venue.exchange_url`) | `2773af4a` | The order door was never missing; it was undiscoverable. Clients were probing the gateway host, which has no order route by design. |
| One signed venue-order client in `tools/user-sim` (`venue-order --agent-key-file`) | `43302a64` | Anyone can copy the contract: frame → digest → sign → post without `user`. |
| One venue signature abstraction (`preimage → digest → recover`) | `crates/daloc-mpc/src/venue.rs` | Per-venue framing lives once; a second venue changes nothing above it. |
| Real user-managed agent key: `key-setup → ConfirmMpcAgent → POST …/mpc/agent` | `b6988622` | The mock key nobody held is gone; the underwriter verifies by recovery and attests. |
| False-breach fix: a venue tick older than the book's status start is refused | `7ff2dea4` | A solvent book is no longer frozen at birth. |
| Spot IOC no-match returns the venue's own strings | Diorama `c626df0` | Parity, not an internal state leak. |
| `top-up-quote.total_pull_wei`, `requote`, `venue-position-state` | `2773af4a`, earlier | Integrator truth: the quoted pull matches the chain pull exactly. |
| 2-of-2 relay estate deleted (cait-sith service, wasm, backends, `/v1/mpc/advance`, backups, `MPC_BACKEND`) | `b6988622` | Removed a service that no client had ever driven successfully. **The threshold primitive itself is still wanted — see §5.** |

## 2. What the mirror actually proves

| Claim | Verdict | Evidence |
|---|---|---|
| Borrow lifecycle (quote → confirm → Active → top-up → resize → close) | **PROVEN** | 14.2 s solo, 35–53 s at 4-way; close ~10 s; every confirm 200 `Matched`; quoted pull == chain pull on 5/5 samples. |
| Unified lifecycle exists end to end | **PROVEN with a caveat** | External wallet opened at ~13 s, spot fill at `@107`, closed and collateral returned — but the fill used the **keyless devnet envelope** and a mock key. The real-key signed path is what `43302a64` proves. |
| The venue is byte-true | **PROVEN** | Funding exact on 570 perps; real book-walk slippage; fees 4 bp maker / 7 bp taker in the received token; PnL identity across perp/HIP-3/spot. |
| Risk inputs are measured | **PROVEN** | σ: WHYPE 5.90 %/day (257 h), WETH 6.73 %/day (715 h); ρ pruned to the instruments. |
| Enforcement composition | **PROVEN on source, never drilled live** | freeze → revoke → cancel → reduce-only IOC (realizes PnL) → recall → proven push → flash repaid; deficit withheld. No live run with a real venue position. |
| Economics | **NOT PROVEN** | Interest ever paid: **0.0199 USDC**. LP realized return: **0.000 %**. NAV flat for days. |
| Market efficiency of our fills | **NOT BUILT** | Per-fill consumption is exact; the cross-fill slippage distribution report does not exist. |

## 3. Assumptions that were wrong

1. **"No order path exists."** Wrong. The venue answers `POST /info` (200, full `spotMeta`) and
   `POST /exchange` (422 on empty body — validating). Clients were on the wrong host. Fixed by
   publishing the door, not by building one.
2. **"A unified book needs `usdClassTransfer` to margin a perp."** Wrong in the direction that
   matters. The venue serves the unified pool's spot-class USDC as perp margin
   (`spot_funded_margin`) and **refuses** class transfer on unified accounts by design — one USDC
   pool. The earlier "perp is blocked" reading was a tooling gap, not a product wall.
3. **"Mock MPC is an acceptable interim."** Wrong twice: the key was derivable by anyone
   (`keccak256("daloc-mpc-mock-v1" ‖ portfolio)`), and the venue never learned the agent
   (`extraAgents = []`). Both are now removed from the path.
4. **"Closed/`PendingCloseUnwind` books are terminal."** Wrong. An in-flight close interrupted by a
   redeploy can leave debt burned and collateral locked (`ZeroAmount` on an empty recall). This is
   code, not a contract epoch: the close must skip a zero-amount recall and resume phase 2 from
   durable state.

## 4. What was tested vs. never tested (spot gaps)

| Gap | Status | Consequence |
|---|---|---|
| Spot **L1** (native HyperEVM) create → fund → trade → withdraw | **NEVER** | No claim of operational. |
| Perp order on a **unified** book | **NEVER** | The core Unified promise (leg, funding, uPnL as collateral) is unexercised. |
| Cross-chain lifecycle on the current generation | **PARTIAL** | CCTP lane and recovery tested in parts; a full timed run is missing. |
| Live liquidation with a **real venue position** | **NEVER** | Composition audited, never drilled end to end. |
| Funding paid on **our own** position | **NEVER** | Venue funding is exact; our book has never held through a funding tick. |
| Path-based stress (multi-day trajectory) | **NEVER** | Only point stress. |
| USDC depeg row | **NEVER** | The vault-vs-vault book sits 3.04 % from an unmodeled depeg. |
| Book that runs to maturity and **pays interest** | **NEVER** | LP return stays 0.000 %. |
| Breach → settled timeliness (SLA) | **NOT MEASURED** | No per-liquidation timing on this generation. |
| Cross-fill market-efficiency report | **NOT BUILT** | No distribution, no weekly calibration output. |

## 5. The key regime: single vs 2-of-2, resolved

Hyperliquid requires one secp256k1 **public** key as the agent. It does not constrain how the
signature is produced. Therefore the two demands are not alternatives:

- **Threshold ECDSA 2-of-2** with a **single composed public key**: borrower holds share A,
  underwriter holds share B, the composed key is registered as the margin agent. The venue sees
  one ordinary signature from one address; the on-chain surface (`ConfirmMpcAgent`,
  `AttestMpcAgent`, revocation) is unchanged.
- The traits stay orthogonal and single-site:
  `VenueSignatureScheme: preimage → digest → recover` (venue framing) and
  `AgentSigner: agent_address + sign(digest) → (r, s, v)` (custody regime).
  `LocalKey` and `Threshold2of2` are two `AgentSigner`s; a new venue is one new
  `VenueSignatureScheme`.
- Protocol: cait-sith (a real threshold-ECDSA library, not a bespoke construction) with
  presigning; keygen once, 2-round sign per action, recovery id resolved by matching the
  recovered address. The underwriter releases its share only after the risk gate approves the
  digest — the gate lives where the financial stake lives.
- **Consequence:** with 2-of-2 the borrower cannot trade unilaterally. That is the product
  trade being requested, not a side effect.

Sequencing is forced by the release mechanics: the roll reading the workspace must finish before
the tree is edited, or the pinned generation is a mixture. So: land this roll → prove the venue
door end to end → swap `LocalKey` for `Threshold2of2` behind `AgentSigner` → roll → 2-of-2
acceptance.

## 6. Financial-soundness procedure and its current readings

The procedure is the one in [`evaluation-matrix.md`](./evaluation-matrix.md): a claim is
"operational" only with a measured acceptance test that has passed on the current generation.

| Metric | Definition | Reading | Verdict |
|---|---|---|---|
| LP realized return | interest actually paid / LP capital, trailing | 0.0199 USDC ever; NAV flat | **0.000 % — failing** |
| Interest coverage | paid / accrued | 5/6 live books past maturity, accrual frozen | **failing by design** |
| Capital conservation | inflow = outflow per book (principal, repay, interest, fees, residue) | reconciled per drill | **per book: proven; aggregate: not run** |
| Liquidation coverage | (recovery + seizure) / (debt + costs) | profitable and loss paths reconcile | **proven in drills, not live** |
| Restart integrity | no state change across redeploy except by its own proof | closed books survive; in-flight close can wedge | **improving, not proven** |
| Realized vs paper PnL | uPnL realized by flattening, not just marked | realized on flatten; paper books identified | **partial** |
| Cost truth | fees, gas, funding at production values | `FACTS_MODE=mock`, `gas_cost: 0`, venue capital minted | **not production-true** |

### Risk-pricing issues still open

- Face-value + haircut for venue PnL in the unified HF is **decided, not wired**.
- Stress is a point, not a path — no trajectory, no depeg row.
- wstETH calibration has 97/168 buckets; WETH/WBTC have no archive backfill.
- Self-lending is allowed and is the largest book — a circularity the risk model does not price.
- Interest freezes at maturity; there is no penalty and no enforcement of the freeze.
- xANT is correctly refused (LTV 0 bps) but surfaces as **502 / -3000**, which reads as an outage
  rather than a clean 4xx rejection.
- Unified loan GET returns null `outstanding_principal_wei`, `accrued_interest_wei`, and
  `debt_at_close_wei`; consumers must know to use `total_debt_wei`.

## 7. Ordered gap list

1. **2-of-2 composed key + underwriter gate** behind `AgentSigner` (§5).
2. **Live acceptance of `43302a64`**: key → unified create → `extraAgents` lists the agent →
   signed order fills without `user` → uPnL folds → close.
3. **Unified draw / fund-venue cycle** on a fresh loan.
4. **Liquidation drill on a real venue position**, then prove the revoked key cannot act.
5. **Face-value + haircut HF** and **maturity flatten** — without these "PnL is collateral" is unearned.
6. **Restart-safe close**: skip zero-amount recall; resume phase 2 from durable state.
7. **Economics**: one book that runs to maturity and pays interest; one perp position that pays
   funding; then the LP return stops being 0.000 %.
8. **Stress path + depeg row**; cross-fill slippage distribution report.
9. **Cross-chain e2e** on the current generation.
10. **API honesty**: Unified GET nulls, xANT 4xx, draw wording, `mpc_backend` off the public surface.
11. **idx29 contract epoch** (debt 0, 10.1 WHYPE locked) — waits the next contract deploy.

---

## 8. Owner rulings at close-out (2026-11-23)

1. **No MPC dependency.** The account's agent key is one key the owner (or the vault's
   curator) generates and holds. The 2-of-2 experiment was reverted; no threshold
   ceremony, relay or cosigning exists in the path.
2. **Liquidation does not need that key.** `UnifiedMarginAgent` is the HyperCore account:
   the ProofExecutor calls `setFrozen` → `revokeAgentWallets` (every tracked name and the
   supplied name re-pointed at `DEAD_ADDRESS` via `addApiWallet`) → `cancelAllOrders` →
   `closeAllPositions` (reduce-only IOC through CoreWriter, executed by the contract, so
   **no ECDSA agent signature exists anywhere in the unwind**) → `recallFundsFromCore` /
   `recallAllFromCore` → `push` / `pushAll` to the pinned PE → flash repaid. Every arm is
   `onlyProofExecutor`. Realized PnL lands in the account's USDC and is part of the unwind.
   The owner has no arbitrary outflow; residue needs the proof-gated claim path.
3. **Perps on spot-funded margin are allowed.** The unified pool's spot-class USDC margins
   perps (`spot_funded_margin`); `usdClassTransfer` is refused on unified accounts by
   design. The earlier "perp is blocked" reading is superseded by this ruling; the live
   drill still has to show it.
4. **Flatten at maturity**, even without a breach: reduce-only IOC on every open venue
   position so the debt is repaid from realized PnL, not paper marks.
5. **Delete MPC legacy everywhere**: crate, route names, DTOs, migrations, docs. The
   identity gate becomes the owner's single confirmation; the underwriter attestation is
   removed with the next contract epoch.

Consequence for the gap list: items 1 (2-of-2) and 5 (face+haircut wiring) change shape —
no threshold signing, and the HF must price the venue leg from the account's own equity.

## 9. Acceptance run `UNI-02` (2026-11-23, live mirror) — corrected findings

The case ran the whole agent-key protocol on the live mirror. One correction to this
file's first reading: the venue account was **not** empty — the earlier measurement
queried the *agent wallet* address, but the HyperCore account is the **margin agent
contract**. Measured on `0xc9d9A34D…236d`:

- **The principal landed.** Spot class holds **28.17 USDC**; the perp class is 0 —
  exactly the unified one-pool (`spot_funded_margin`) semantics.
- The agent key is registered **in DALOC** (`AgentKeyRegistered`, status `Registered`).

Two real blockers remain:

1. **`extraAgents` is `[]` — the key is registered in DALOC but not at the venue.**
   **Two layers, both fixed in source 2026-11-23 (monorepo `6228f68c`, Diorama
   `3ae91da`), epoch/roll pending:**
   - *The read surface was broken too.* The sim's `extraAgents` read answered a fixed
     `[]` for every simulated account while holding the agent in its own state (it
     recovered the agent's signatures). The read now serves the account's own
     registered wallets in the real shape — without it, the follow-up's read-back
     could never succeed even when the registration landed.
   - *The registration action never arrived.* The creation batch's `addApiWallet` is
     refused core-side on the fresh account — the same race `setUnifiedAccount`
     repairs. The contract now keeps name → confirmed agent and ships a
     permissionless, idempotent `sendAgentRegistration()` (frozen-refused, revoked
     names cleared, so a replay cannot resurrect a revoked key); the keeper's
     follow-up monitor sends both repairs and clears the durable row only when the
     venue lists the agent in `extraAgents`.

2. ~~**The close's bridge leg is short by exactly 1 USDC.**~~ **RESOLVED 14:58Z, end to
   end** (monorepo `0331e459`). The bill was **1 USDC activation *plus* the Core→EVM gas
   charged in kind on top** (`28.17450825 = 27.173161 + 1.0 + 0.001347`), so reserving
   the fee alone still refuses. The venue's own `preTransferCheck` (`fee: "1.0"`,
   `userHasSentTx: false`) names the owed activation; the recall prep now composes
   `recallFromCore(sources, activation + 0.01 gas headroom)` — the reserve *is* the bill,
   nothing strands. Measured: `27.163161 USDC` bridged, the `0.0073` dust swept, and the
   book `0x48ecd1e5…2591c` — wedged since 14:18 — went RepayPending → Closing →
   **Closed / Settled** with the underwriter's **28.173161 USDC** capital returned in
   full and the venue account drained to zero.

Also fixed by the run: the venue's order action requires `grouping: "na"` (the
signed-order client omitted it), and a case must fund the **gross** creation pull
(`amount/0.99`).

## 11. The spot unwind arm — the highest-severity gap, armed in source (2026-11-23 late)

`closeAllPositions` is perps only and `recallAllFromCore` moves only USDC, so a spot
token bought with principal could not be realized by **anyone**: a spot book was not
liquidatable at all, and "we can always liquidate" was false for exactly the book shape
the mirror's history is made of. Shipped in source (monorepo `e9712cbc`, `0ab02405`):

- **Contract**: `sellSpot(SpotSellParam[])` places IOC sells of the account's own spot
  holdings — same caller gate as `closeAllPositions` (enforcement, or the owner while
  unfrozen); spot has no reduce-only, so the marketable price and the venue-read size
  are the bound. Contract tests 84/84.
- **Calldata/compose/trace/census**: the encoder, the pipeline primitive, the trace
  renderer and the ABI-parity census all classify it.
- **Operator**: `unwind_needs` now reads `spotClearinghouseState` and carries every
  non-USDC free balance, and the two-step close's flat-book gate counts spot holdings
  in its refusal — a holding the close cannot move is named, never swept short.

**Still epoch-bound:** the mirror's deployed contract has no `sellSpot`, and the
enforcement batch can compose the sells only once the circuit binds their witness
(new VK — the same epoch). Until then a spot book still cannot be liquidated by
enforcement; the owner's own `sellSpot` arm lands with the same epoch.

**Also found and fixed in passing:** the const-provenance gate was red before this
change — a stale committed census (a deleted constant's row, a spanning `Provenance:`
marker the scanner cannot read, the HIP-3 matrix's `coin`/`dex` fields unprovenanced,
`BUCKET_SECONDS`/`BAND_TOLERANCE` unprovenanced). Regenerated; the two new exemption
rows carry real provenance.

**Fix designs for the two blockers (both named, neither speculative):**

- *Activation fee (operator/owner side, current epoch).* The 1 USDC HyperCore activation fee
  is charged **once**, on an account's first outbound transfer. The close sweep composes the
  no-arg `recallAllFromCore()`, which bridges the full free spot — `amount + 1 > free` on a
  fresh account, so the bridge fails core-side and the close defers forever. Two ways out:
  (a) the owner's extraction prep sends one small `recallFromCore` bridge first (any size —
  it pays the activation), after which the sweep lands; (b) the next contract epoch gives
  `recallAllFromCore` a fee reserve like `recallFromCore`'s. (a) is shippable now; the
  gateway's `…/recall-venue` prep should compose it when the agent has never bridged out.
- *Venue-side agent registration (contract epoch).* The mirror's deployed
  `UnifiedMarginAgent` predates the source; the venue never received the `addApiWallet`
  CoreWriter action (the bridge sees the account's other actions, never this one). The
  deployed `registerAgentWallet` must be checked for the call, and the next epoch should
  treat `addApiWallet` like `setUnifiedAccount`: a keeper follow-up in the block after the
  creation batch (the contract's own doc names the same fresh-account race).

## 10. Contract gating audit (monorepo `fcdcbbff`)

The owner ruling "no MPC, full owner control, proof-gated liquidation" was applied to the
contract surface, function by function (audit at
`.context/live/external-test/UNIFIED-MARGIN-AGENT-AUDIT.md` in the monorepo).

- **Unnecessary gate removed.** `cancelAllOrders` and `closeAllPositions` were
  `onlyProofExecutor`; the owner held the agent key but could not cancel a resting order or
  flatten a perp position through the contract. Both are risk-reducing and move no funds, so
  they now admit PE/LE **or the owner while unfrozen**; a frozen account still refuses the
  owner and enforcement keeps the arms. Three tests pin the matrix (owner succeeds, frozen
  owner refused, PE keeps it, stranger refused).
- **Correct gates kept.** `setFrozen`, `revokeAgentWallets`, the four `push*` arms and
  `registerAgentWallet` stay proof-gated; `depositToCore` / `recall*` / `pushResidualToOwner`
  stay owner-callable while unfrozen. `setUnifiedAccount` stays permissionless and idempotent.
- **Epoch-bound, named, not silently changed:** drop the underwriter attestation from
  `registerAgentWallet` (creation circuit + public inputs + calldata); add a fee reserve to
  `recallAllFromCore`; make `addApiWallet` a keeper follow-up after creation; add the spot
  sell arm; reconcile `usdClassTransfer` for unified accounts.
- **Endpoint reachability:** registration, fund, recall, residual and close each have an API
  path; `cancelAllOrders` / `closeAllPositions` / `approveBuilderFee` are owner transactions
  and are documented as direct contract calls, not relayed endpoints.

Test result: `UnifiedMarginAgentTest` 76/76 pass. The three failing tests in
`DeployPolicyConfigTest` are environment-dependent deploy-config assertions and fail
independently of this change.

## 12. The MPC-legacy rename — the API surface matches the single-key regime (monorepo `f2d38e5c`)

The ruling deleted the MPC dependency, but the surfaces still said MPC: `/mpc/key-setup`,
`/mpc/agent`, the underwriter's `/v1/mpc/agent`, and user-sim's `mpc-setup` subcommand —
an external integrator read a 2-of-2 ceremony into a one-signature flow. Renamed:
`/agent-key/setup` and `/agent-key` (gateway, strategies variant, underwriter, client
constant), `agent-key-setup` (user-sim). Gateway 269, underwriter 172, client 181,
user-sim 112 — all green, clippy clean.

**The one remaining MPC-shaped string is the EIP-712 wire name `ConfirmMpcAgent`**: the
deployed contract's typehash binds it, so it renames with the contract epoch (the same
epoch that carries `sendAgentRegistration`, `sellSpot`, the owner cancel/flatten arms and
the recall fee reserve). Client-visible, no back-compat — the external docs ship the new
name with the epoch.

## 13. Rolled and proven live: `local-20261123-f2d38e5c` (2026-11-23 15:52Z)

The session's service-side fixes went live in one roll — fee-aware venue recall, the
spot-holdings close gate, the agent-key routes (no MPC names), the honest refusals —
with no in-flight close to punish. Verify `--fast` green; health green after the
post-roll catch-up; pinned and committed (`49cef457`).

**The renamed routes, live:** `agent-key-setup` ran the whole single-key flow against
`/agent-key/setup` + `/agent-key` (200s), and the old `/mpc/*` routes answer 404 — the
no-back-compat ruling, enforced.

**Both recall compositions proven live, one account:**
- *owed* (the fresh-account bill): the wedged `0x48ecd1e5…2591c` closed at 14:58 via
  `recallFromCore(sources, 1.01 USDC reserve)` — 27.163161 bridged, activation paid.
- *paid*: the fresh book `0x397bb4ef…` (created and confirmed on the new generation)
  closed at 15:59 via the plain `recallAllFromCore()` sweep — 26.51619688 USDC bridged
  (the venue's own completion row), closed and settled.

Same portfolio, same MA (`0xc9d9A34D…236d`), both arms of the composition exercised
against the live venue — the "false Active"/"wedged close" family is closed at the
service layer. The contract epoch (registration replay, `sellSpot`, the owner arms, the
fee reserve, `ConfirmAgent`) remains the one pending deployment.

## 14. The unified liquidation drill — designed, isolated, and blocked by the same epoch

The live liquidation drill for a **unified** book with a real venue position has never
run (LIQ-01 proved the simple escrow-sale path on 2026-11-20). The drill is now fully
designed, on the live mirror, with the isolation math done before any mark moved:

- **Target**: a fresh unified book (`0x35893b…9a41`, Active, drawn to capacity —
  debt 35.818724 USDC on 1 WHYPE escrow + 35.818706 USDC at the venue, the draw's
  capital bridged to the venue account).
- **Isolation**: the fleet's weakest WHYPE books breach at a −49.8 % drawdown. The
  venue leg alone cannot be driven to a loss without a perp position — and placing
  one needs the venue-side agent registration (the control door checks perp-class
  margin, not the one-pool; the API lane needs a mapped key). **The same epoch.**
- **The design once the epoch lands**: a 1× `xyz:TSLA` long on the MA's venue
  balance (TSLA's mark is isolated from the fleet's HYPE exposure); the venue's own
  waterfall realizes the loss at ≈ −98 %, leaving a ≈ 0 residual; then a stepped
  HYPE crash of −45 % (≤ 20 %/round for the 2000 bps ingestion bound) breaches the
  target at **42.9 %** while the fleet survives to 49.8 %. The enforcement then
  exercises every arm the deployed epoch already has: freeze → revoke → cancel →
  close (flat) → recall (the residual) → the escrow sale → the flash repaid, in the
  loss-mode shape (recovery ≈ 34.5 + residual vs debt 35.8 — a small, honest deficit).

**The economic finding the design surfaced**: an untraded spot-funded venue leg
**cushions** the book — the unified HF's venue equity is USDC, so a HYPE crash does
not touch it, and the book's breach drawdown *rises* with untraded venue cash. A
unified book only becomes breachable through its venue leg once it actually trades —
which is exactly the leg the epoch's registration unlocks. "PnL as collateral" and
"PnL as the liquidation's exposure" are the same door.

No marks were moved; the mirror is untouched and healthy. The book `0x35893b…9a41`
stays live as the drill's ready target.

---

## 15. The unified liquidation drill, run live (2026-11-23) — the waterfall fired end to end

The §14 drill ran on the live mirror. The breach was reached the only way the safety
interlock admits: **the loss was realized by trading, then the account's own balance
spoke**. The control plane's price shock always stamps `controlOwned`, and the writing
operator refuses to authorize on scenario marks (the 2026-11-04 `7827` interlock) — so
the drill opened Alice's 0.9 HYPE long, closed it at the shocked mark (−$28.37 realized
into the pool), handed the mark back, and let the fold read the genuinely reduced
account. Breach detected at HF 0.698 (line 1.004), corroborated by the on-chain oracle,
the 15-scan dwell, the flag, the ZK enforcement proof, the keeper submission, and the
ProofExecutor waterfall on-chain:

```
FlagWritten → EnforcementPhase1Settled → (seize, freeze, revoke keys, recall)
→ EnforcementPhase2Settled → EnforcementTerminalitySettled + RECOVERY_EXPECTATION_EXHAUSTED
```

Venue swept to 0, escrow intact for the LE's collateral-alone settle, position terminal
as `Liquidated`. Every enforcement arm the deployed epoch has was exercised live.

**The defects the run surfaced, fixed in this pass:**

1. **The unified withdrawal bound was the spot entry, not the pool** — a realized loss
   lives in the perp class until a class transfer sweeps it; a −28.41 class under a
   35.82 spot entry let the recall deliver 35.82 and strand the loss on the venue
   (`df983de`: the pool bound — spot + Σ perp classes − maintenance).
2. **The agent name is the binding** — re-approving a name must rotate it, or the
   enforcement's `DEAD_ADDRESS` revocation leaves the superseded key authenticating
   (`f571318`); the load folds the wallet-dedup era's rows to the last binding per name.
   Note: the control door's repair registers under a *fresh* name, which no contract
   revoke covers — the revocation of a door-repaired account must name that binding
   (measured: the door repair at T2 survived the contract's T1 revoke until the T2
   binding was revoked too).
3. **The operator's sweep completeness skipped on `Exhausted`** (the monorepo's
   `d66223b6`) — the terminality proof bounds the venue's exhaustion (the LE's release),
   while the composed-but-undelivered recall is the sweep's own work; the skip deadlocked
   the operator against the liquidator's sweep-pending guard.

The venue-sim image rolled as `relay-f571318`; the operator rolls with the next
generation (its fix is committed).
