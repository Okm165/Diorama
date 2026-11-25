# DALOC — 48-hour production-test report (2026-11-22 → 2026-11-23)

> **Superseded on the key regime.** This dated report describes a shared-key design that was removed the same day; the agent key is one key the owner holds ([evaluation-matrix.md](./evaluation-matrix.md) §1). Read its key sections as history.

Scope: the Diorama mirror (chains 1 + 999, local k3s), tested as production. Every number
below is measured; where it is not, the text says so. The verdict ledger for individual
drills is [`venue-parity-roadmap.md`](./venue-parity-roadmap.md) — this is the digest.

## 0. Live state at the time of writing (operator DB)

| Status | Borrower | Simple | Unified |
|---|---|---|---|
| Active | 1 | 3 | 2 |
| Closed | 153 | 88 | 90 |
| Liquidated | 1 | 8 | 1 |
| Failed | 7 | 27 | 12 |
| Cancelled | — | 2 | 8 |

Six live books, **five past maturity, oldest 418 785 s (~4.8 days)**. Live principals:
Unified 24.51 / 9.71 USDC; Simple 3 877.78 / 0.27 / 0.03 USDC; Borrower 0.49 USDC. The
portfolio is tiny, aged, and not trading — that is the baseline every claim is judged against.

## 1. Markets

**HIP perp + HIP-3 — operational, identity-exact.** One account across perp + HIP-3 + spot
with exact PnL identity on both dexes and isolated cross-dex margin (`34f37ba`); liquidation
+ funding + cross-margin multi-PnL verified live (`3cdb132`).

**Market fidelity.** Funding exact on **570 perps**; slippage is a real book walk; fee
schedule exact; LTV health verified (`c2b97bf`). The mirror is a byte-true read of the real
market (`97ff4a9`), bounded by the spot-collateral-token semantics.

**Spot HL — operational on the order lane.** GTC remainder rests and fills as maker at
**4.00 bps / 7.00 bps** taker, fee in the received token, hold releases (`b8b759f`,
`3033`); maker credit names the token (`7360185`); trigger vocabulary matched (`db79180`);
one order one oid (`ef551ee`). Re-verified 2026-11-23: `POST :31090/info` → 200 with the full
`spotMeta`; `POST :31090/exchange` → 422 on an empty body (alive and validating); control
plane `:31091` answering.

**Spot L1 (native HyperEVM spot) — never run end to end.** No claim of operational.

**Publication.** The trading door answers inside the cluster only. Clients reach the
tailnet host; publishing `/info` + `/exchange` there is a host-side step (tailscale login),
and it is the root cause of every "no order path" report.

## 2. Loan lifecycles

- **Borrow, same-chain: proven.** Active in 14.2 s solo, 35–53 s with four parallel books;
  close ~10 s; top-up pull exactly `amount / 0.99` and matched on-chain; resize repay and
  close correct on all four.
- **Unified: was structurally broken for every external wallet.** The mock regime derived an
  agent key nobody held (`keccak("daloc-mpc-mock-v1" || session)`) and recorded an account
  only when `borrower == quote signer`. Every other wallet's creation proof could not
  register its agent. Replaced with the one-owner-confirmed-key protocol (key-setup →
  `ConfirmMpcAgent` → explicit registration), no back-compat. End-to-end run is pending the
  roll in flight.
- **Cross-chain: composed and tested in parts** (creation/close/enforcement witnesses, CCTP
  lane, recovery delivery gate); a full cross-chain lifecycle on the current generation is
  not in evidence.
- **Restarts:** closed books survive. An in-flight close could wedge `PendingCloseUnwind`;
  root cause found (the close composes `recallAllFromCore` from the pin's free-spot read;
  the venue projection raced the client's manual recall, execution found an empty Core, and
  the contract's loud `ZeroAmount` reverted the whole batch). Fixed at the seam: an empty
  Core is a no-op sweep; alignment collapse stays loud. Contract + 73 tests pass.

## 3. Risk pricing under moving prices — hard numbers

- Own-feed σ: **WHYPE 5.90 %/day over 257 h**, **WETH 6.73 %/day over 715 h**.
- A WETH unified book: **~27 % P(touch) over 30 d**; a −3σ day leaves all volatile books
  **≥ HF 1.22**.
- The **largest live book is the vault lending to itself** (USDC-vs-USDC, 9 % APR, HF 1.031,
  **3.04 % from a depeg that no stress row models**).
- Escrow exit cost measured: **4.79 % → 3.62 % → 3.15 %** after arbitraging the on-chain AMM
  (pool basis 1.01 % → 0.42 %); the residual 0.65 % is a named bid/ask read disagreement.
  The historical "2 %" was the α-0.99 spot shock — a design parameter, not a defect.

## 4. Financial soundness — the procedure actually applied

1. HF from the **enforced** fold (venue equity + escrow); blind ⇒ fail closed; no last-good
   row labelled current.
2. Stress rows: −3σ; **no depeg row** for the self-loan; point stress only (no paths).
3. Realized capital: interest ever paid **0.0199 USDC**; vault NAV flat five days ⇒
   **LP realized return 0.000 %**. The LP narrative is unproven by our own data.
4. Liquidation is **ZK-proof-gated, not signature-gated**: freeze → revoke agent keys →
   cancel/close (PnL realized) → recall → proven push → flash sized on delivered recovery and
   repaid in-transaction with a bounded fee and a pre-funded loss reserve; a negative venue
   value is withheld and deposited back (or credited to the UW buffer).
5. Restart behaviour measured on every roll.

## 5. Decisions, improvements, and what each really was

- **Release identity = image content; builds now freeze HEAD.** Caught on 2026-11-23: the
  Docker context is the working tree, so commits landing during the fan-out baked newer code
  under an older tag while `.source-rev` still verified. Seven images were deleted; the
  script now aborts if HEAD or the tracked tree moves.
- **Indexer:** rewind confirmed by a second read; boot seed per feed; the 10 s health refresh
  stopped scanning 60 days / 1.2 GB; `venue_rho.window_end` is the bucket's close (killed an
  hourly stale-gate false trip).
- **Operator:** past-maturity-blocked advisory (live: 5 books, oldest 415 436 s at the time);
  orphaned terminal verdicts reconciled; live faults name their remedy.
- **MPC / unified margin:** one key held by the two parties with the stake; explicit
  registration and residual-withdrawal doors; the venue signature scheme behind one trait
  (HL is a single implementation, another venue swaps the object).
- **API truthfulness:** xANT refusal is a refusal (4xx), the draw names the book's real
  regime, the list serves the principal/interest it folded, the recall sweep no longer
  promises a revert.
- **Docs:** the 2-of-2 protocol is stated at the endpoints and in a repo rule; the phantom
  account-creation POST is gone.

## 6. Assumptions falsified (each was flattering us)

1. "Unified accounts work" — no external wallet could open one.
2. "The mock key is a key" — nobody held it.
3. "Capital is genuine" — the venue trading account is still minted.
4. "Borrowers pay for time" — interest freezes at maturity, no penalty, no enforcement;
   5/6 books overdue; 0.0199 USDC ever paid.
5. "Costs are real" — mock facts, dry-run proofs, `gas_cost: 0`.
6. "Stress is stress" — point only, no path, no depeg.
7. "Feeds are complete" — wstETH 97/168 buckets; WETH/WBTC have no archive backfill.

## 7. What is still missing, ranked

1. Tailnet publication of `/info` + `/exchange` (host-side).
2. Unified end-to-end on the new generation; idx29 close re-drive.
3. Cross-chain lifecycle end-to-end on the current generation.
4. Spot L1 end-to-end — or an explicit out-of-scope decision.
5. Real gas in the cost model; path-based stress; USDC-depeg row; self-lending refusal;
   maturity penalty or enforcement.
6. A strategy that actually pays interest — LP return is 0.000 % until then.
7. Legacy removal: deprecated response aliases, the simple-margin per-position alias, and the
   interactive MPC relay if the keyed backend is the production path.

## 8. Decisions needed before the next cycle

- Is the **keyed MPC backend** the production path (delete the interactive relay)?
- Non-USDC **spot in the unified HF**: face value or haircut?
- **`usdClassTransfer` for unified**: venue-faithful (CoreWriter action 7) or API-refused?
- **Spot L1** in pre-launch scope at all?
- **Builder fees** pre-launch: charge or not?

---

# Addendum — measured 2026-11-23 12:18–12:30Z (supersedes three items above)

This addendum exists because three "missing" items in §7 were resolved *after* the body was
written, and one new defect was found while resolving them. Read this before filing any of them.

## A. Unified margin, end to end, with an external wallet — **done**

Wallet idx22 (`0x08135Da0…1BbE`), release `local-20261123-93dc3ef6`:

| Step | Result |
|---|---|
| `GET …/unified/999:WHYPE…/mpc/key-setup` | 200, `agent_wallet 0x6c3ae049…5388`, `session_id 0x018b78d2…5904` |
| wallet signs `ConfirmMpcAgent`, `POST …/mpc/agent` | 200, account created (CM `0xb3eaa24e…5832`, MA `0xe4042d5d…a2f6`) |
| `create-unified` 1 WHYPE | principal **26.920464 USDC**, APR 900, intent `0x30752703…2236` |
| confirm → Active | **~13 s** (PendingSettlement → MarginBridging → Active) |
| spot order on the agent's own account | filled, `@107` HYPE/USDC, 0.2 @ 63.738, fee **0.00014 HYPE** in the received token |
| close | **Closed**, `Settled`, collateral returned |

This is the first Unified book an external wallet could open. The old blocker (mock key nobody
held + quote-signer equality) is gone.

## B. The order door was never missing — it was undiscoverable

`POST https://venue.tail50019d.ts.net/info` → **200** with the full `spotMeta`;
`POST …/exchange` → **422** on an empty body (validating). Every failed probe in the client report
went to `daloc-1` (the gateway host), which has no order route by design. The gateway now publishes
`venue.info_url` / `venue.exchange_url` on `GET /v1/config` (`DALOC_VENUE_PUBLIC_URL`, distinct from
the private in-cluster `HL_INFO_API_URL`). A client no longer has to guess a second hostname.

## C. New defect: a pre-funding venue tick produced a false breach

The book became Active at 12:19:27; the principal landed at the venue at 12:19:26–29; the enforced
fold consumed the **12:19:25** tick (spot USDC 0), netted the whole note, and reported
**HF 0.967, `breach_verdict=breach` for ~5 s**. The 12:19:29 tick carried the 26.92 USDC and the same
book read **HF 1.97** (persisted `portfolio_health`). Fixed in the operator: a venue observation older
than the current status began is refused (the existing `VenueTermUnavailable` skip), so a solvent book
is never frozen at birth. Unit-pinned.

## D. The 2-of-2 is real in the library, not yet in the path — **the one big gap left**

1. The mirror runs `MPC_BACKEND=mock`; the agent key is `keccak256("daloc-mpc-mock-v1" ‖ portfolio)` —
   derivable by anyone reading the chain.
2. The venue never learned the agent: `extraAgents` for the margin agent is `[]`, `userRole` is
   `missing`. The creation row carries all three registration columns, but the filled order above went
   through the **keyless devnet envelope**; a genuinely signed order would recover to an unmapped
   address.
3. `InteractiveBackend` is a genuine cait-sith 2-of-2, but `user-sim`'s interactive branch calls
   `…/mpc/advance` once with `messages: []` and expects a completed key — a real keygen returns
   `Waiting(messages)`. No real client has ever driven the 2-of-2.

Fix order: add `MPC_STATE_KEY`, set `MPC_BACKEND=real`; implement the borrower side of cait-sith in
user-sim (keygen → confirm → channel → presign → sign); sign a real HL action and post it **without**
`user`; confirm the venue recovers the agent and fills; then delete `MockBackend`, the `mock` manifest
arm and `ALLOW_MOCK_MPC`.

## E. Spot class vs perp margin — a live contradiction

The agent's principal sits in the **spot** class (`spot_usdc 26.92`, perp `account_value 0`). A perp
order cannot be margined without `usdClassTransfer`, which the API refuses (CoreWriter action 7 only).
So "trade perps on a unified book" is not usable today without a class-transfer lane. This is a product
decision, not a bug: venue-faithful allow, or spot-only pre-launch.

## F. Venue parity fix shipped

A marketable-looking spot IOC on `@107` answered `order produced neither a fill nor a rest (an internal
state)`; the same order as `Gtc` filled. `place_spot` now refuses a no-take IOC with the venue's own
strings (`Order could not immediately match…` / `No liquidity available…`). Diorama `c626df0`,
test-pinned.

## G. Legacy removed today (monorepo)

`deployment_posture`, `hf_compatible_additional_debt_usd`, `binding` (identical duplicates);
user-sim's `GATEWAY_URL` / `BORROWER_KEY_FILE` / `REFERRAL_CODE` fallbacks and the retired four-field
`AcceptBorrowRFQ` schema; two stale no-key messages that pointed at the relay instead of
`key-setup → ConfirmMpcAgent → …/mpc/agent`.

## H. Revised "still missing"

1. **Real 2-of-2 signing** (D) — the single highest-value item; everything else about Unified is now
   observable, but the signature is still the mock.
2. **Live liquidation drill with a real venue position** (composition audited; never drilled live).
3. **`usdClassTransfer` decision + perp order on a unified book** (E).
4. Cross-chain lifecycle e2e on the current generation.
5. Spot L1 e2e or explicit out-of-scope.
6. Real gas, path stress, USDC-depeg row, self-lending refusal, maturity penalty.
7. A book that runs to maturity and pays interest (LP realized return still 0.000 %).
