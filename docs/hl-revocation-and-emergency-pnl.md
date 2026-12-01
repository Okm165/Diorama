# HL: revoking an agent and realizing PnL in an emergency — and whether DALOC can

Sources: Hyperliquid docs (Nonces and API wallets, HyperEVM / CoreWriter), the
CoreWriter action table, and this repo's `UnifiedMarginAgent.sol` + operator enforcement
builder. Every claim below is traceable to one of them.

## 1. What HL actually offers

**Agent wallets** sign on behalf of a master or sub-account and **cannot withdraw**
(docs: "API wallets … can perform actions on behalf of an account without having
withdrawal permissions").

**Revocation is not a separate call.** Docs, "API wallet pruning": an existing **named**
API wallet is deregistered when an `ApproveAgent` action is sent **with a matching name**.
So "revoke" = re-approve the same name (to a dead address), and the venue's mapping for
that name now points at nobody. Two consequences the docs name explicitly:

- the deregistered wallet's **nonce state may be pruned**, and previously signed actions
  can then be replayed — so **never reuse an agent address**;
- nonces are per signer, the 100 highest are kept, accepted within `(T − 2 d, T + 1 d)`.

**Emergency PnL realization has no dedicated primitive.** HL has no "close all" action.
The only mechanism is a **reduce-only IOC order per position** (for perps), and a sell
order for spot. The UI's "close all" loops those. Realized PnL lands in the account's
USDC; fees are charged on the close.

**CoreWriter** (HyperEVM → HyperCore) exposes the same actions from a contract:
action **7 `usdClassTransfer`**, **9 `addApiWallet`**, **10/11 cancel by oid/cloid**, plus
order actions. A contract that *is* the HyperCore account can therefore revoke its own
agents, cancel, close and move USDC — no ECDSA agent signature anywhere.

## 2. What DALOC already does

| Step | Contract arm | Gate | Verdict |
|---|---|---|---|
| Freeze owner operations | `setFrozen` | `onlyProofExecutor` | ✅ |
| Revoke every agent key | `revokeAgentWallets(name)` → `addApiWallet(DEAD_ADDRESS, name)` for every tracked name **and** the supplied one | `onlyProofExecutor` | ✅ exactly HL's idiom |
| Cancel resting orders | `cancelAllOrders` | `onlyProofExecutor` | ✅ |
| Realize **perp** PnL | `closeAllPositions` → `placeLimitOrder(asset, isBuy, limitPx, sz, reduceOnly=true, IOC, 0)` | `onlyProofExecutor` | ✅ |
| Recall USDC | `recallAllFromCore` → perp `transferUsdClass(→spot)` → `bridgeToEvm` | PE / LE / owner (unfrozen) | ✅ |
| Repay the flash | `push` / `pushAll` → pinned ProofExecutor | `onlyProofExecutor`/LE | ✅ |
| Realize **spot** PnL | **none** | — | ❌ **gap** |

Ordering matters and is correct in intent: `setFrozen` → revoke → cancel → close → recall
→ push. Revocation is queued **before** the cancels and closes, so the key dies first.
CoreWriter is asynchronous (~4 s), which is the only window left; the docs' own model
accepts it.

## 3. The three real gaps

1. **Spot positions have no unwind arm.** `closeAllPositions` places *perp* orders; the
   contract has no spot sell. `recallAllFromCore` moves only **USDC** — a spot token
   bought with principal (the mirror's books were spot-only) stays in the account and the
   recall comes up short. A spot book therefore cannot be liquidated today; the
   enforcement would push less than the debt. **This is the highest-severity finding.**
2. **`usdClassTransfer` contradiction.** The contract's perp→spot recall uses action 7.
   The Diorama venue **refuses** class transfer on unified accounts (`refuse_on_unified`:
   one USDC pool) while serving spot USDC as perp margin (`spot_funded_margin`). Either
   the sim diverges from real HL (then our liquidation drills exercise a path production
   does not have), or real unified accounts behave as the sim says (then the contract's
   perp leg is dead code and the recall must rely on the single pool). **Resolve by
   measurement on the live sim, then on HL testnet.**
3. **IOC price risk.** `closeAllPositions` refuses `limitPx == 0 || sz == 0` but otherwise
   trusts the builder's price. A limit too far from the book does not fill, the position
   survives, the recall is short, and the flash is not repaid. The builder must use a
   marketable band from the served book, and the arm needs a bounded retry.

Two smaller notes:
- `recallAllFromCore` is already a **no-op** when the Core is empty (the idx29
  `ZeroAmount` wedge is fixed there); `recallFundsFromCore(0)` still reverts by design, so
  the builder must skip it.
- Revocation prunes nonce state; DALOC never re-registers a name to a live address (it
  always re-points names to `DEAD_ADDRESS`), so the replay hazard the docs warn about is
  not reachable.

## 4. Verdict

**Can DALOC revoke and realize PnL without holding the agent key? Yes for perps, no for spot.**

- Revocation: chain-native, proof-gated, already implemented — no key needed.
- Perp unwind: implemented and contract-originated; correctness depends on the builder's
  prices and on the class-transfer semantics.
- Spot unwind: **not implemented anywhere in the path**. Until a spot-sell arm exists
  (contract epoch) and the operator builds it, a spot-only book cannot be made whole.

Consequence for the launch claim: unified-margin liquidation of a **perp** book is
sound-by-construction; liquidation of a **spot** book is not, and the mirror's history is
almost entirely spot. That must be fixed before any claim of "we can always liquidate".
