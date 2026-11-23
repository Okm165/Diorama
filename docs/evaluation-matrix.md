# DALOC evaluation matrix — what a claim means, and where it stands

A claim is only "operational" here when it has a **measured acceptance test** and that test
has passed on the current generation. This file is the procedure: every product claim, its
acceptance test, the current status, and the evidence (or the missing test).

Status legend: **PROVEN** (passed on current code, measured) · **PARTIAL** (mechanism
verified in parts; the end-to-end test has not run) · **NEVER** (no test) · **BLOCKED**
(test exists but cannot run for an external reason).

## A. Market and venue claims

| Claim | Acceptance test | Status | Evidence / gap |
|---|---|---|---|
| HIP perp matches the real venue | funding exact over all 570 perps; slippage = real book walk; fees exact; PnL identity on mark | PROVEN | `c2b97bf`, `34f37ba`, `3cdb132` |
| One account trades perp + HIP-3 + spot | simultaneous positions on both dexes; PnL identity exact; cross-dex margin isolated | PROVEN | `34f37ba` |
| Spot HL order lane | GTC rests; taker fills; maker fee 4 bp / taker 7 bp in the received token; hold releases; one order one oid | PROVEN | `b8b759f`, `ef551ee`, `3033` |
| Trigger semantics | `frontendOpenOrders` orderType/triggerCondition match the venue; a fired trigger serves `triggered` | PROVEN | `db79180`, `320026d` |
| Trading door reachable by clients | a signed order accepted from outside the cluster; fill reflected in `venue-position-state` | BLOCKED | in-cluster door verified 2026-11-23 (`/info` 200, `/exchange` 422-empty); publication is host-side |
| Spot L1 (native HyperEVM) | create a spot pair, fund it, trade it, withdraw, all through the product | NEVER | no run |
| Market efficiency of DALOC | our fills' slippage distribution vs real HL depth per coin/size; weekly calibration report | PARTIAL | consumption model is exact per fill; the cross-fill distribution report is not built |

## B. Loan lifecycle claims (regime × geography × source)

Matrix: `{Borrower, Simple, Unified} × {same-chain, cross-chain} × {VaultFunded, LF}`.
Lifecycle = quote → prepare → confirm → Active → top-up → resize → draw (unified) → close →
residual/venue residue → (for the stress leg) liquidation.

| Cell | Status | Evidence / gap |
|---|---|---|
| Borrower × same-chain × VF | PROVEN | 14 s solo, 35–53 s at 4-way; close ~10 s; top-up pull `amount/0.99` matched |
| Simple × same-chain | PARTIAL | opens/closes in drills; pre-funding a CM bricks its own creation (no owner sweep); resize prep does not self-serve |
| Unified × same-chain | PARTIAL | account creation was broken for all external wallets (mock key nobody held) — fixed, e2e pending this roll; close wedge fixed at the contract |
| Any × cross-chain | PARTIAL | witnesses, CCTP lane and recovery delivery gate tested in parts; no full lifecycle on this generation |
| Any × LF | PARTIAL | LF path supported per `path_profile`; venue unwind/collapse drills exist; no fresh full lifecycle |

**Acceptance for a cell:** one run with fresh wallet → Active, with every monetary figure
reconciled on-chain (pull, repay, interest, collateral return), then close to zero, then the
agent/CM residue returned. Time-to-Active and every revert are logged.

## C. Risk-pricing claims

| Claim | Acceptance test | Status | Evidence / gap |
|---|---|---|---|
| Price moves flow into HF | shift the mark ±x % on the mirror; enforced HF moves by the proven sensitivity; breach at the frozen threshold | PARTIAL | isolated-book sensitivity verified; the full path from venue mark to liquidation decision on one book is not a single drill |
| σ/ρ are measured, not assumed | σ from ≥ 30 d of own hourly marks; ρ from paired series, pruned to the instruments | PROVEN | WHYPE 5.90 %/day (257 h), WETH 6.73 %/day (715 h); ρ table pruned (`75e47878`) |
| Stress reflects real moves | −3σ day leaves volatile books ≥ HF 1.22 | PROVEN (point) | point stress only; **no path-based stress** |
| Depeg is modeled | a USDC-depeg row moves the self-lending book into breach | NEVER | the vault-vs-vault book sits 3.04 % from an unmodeled depeg |
| Liquidation is sound and signature-free | frozen book: keys revoked, book flattened, funds recalled, flash repaid in-tx, deficit withheld | PROVEN (composition) | audited at source 2026-11-23; **no live drill with a real venue position** |
| Liquidation is timely | breach → settled within the declared bound, every step timed | PARTIAL | drills exist; no SLA measurement on the current generation |

## D. Financial-soundness metrics (the ones that judge the business)

| Metric | Definition | Current reading | Verdict |
|---|---|---|---|
| LP realized return | interest actually paid / LP capital, trailing | **0.0199 USDC ever; NAV flat 5 days** | **unproven — 0.000 %** |
| Interest coverage | paid interest / accrued interest | 5/6 live books past maturity with accrual frozen | **failing by design** |
| Capital conservation | every loan's inflow = outflow (principal, repay, interest, fees, residue) | reconciled per drill | PROVEN per book, not aggregate |
| Liquidation coverage | recovery + seizure / debt + costs | profitable and loss-mode paths both reconcile | PROVEN in drills |
| Restart integrity | no book changes state across a redeploy except by its own proof | closed books survive; in-flight close could wedge (fixed) | improving |
| Realized vs paper PnL | venue uPnL realized by flattening, not just marked | realized on flatten; paper books identified | PARTIAL |

## E. What would make each "operational"

1. **Order door:** publish `/info`+`/exchange`; one signed order from outside; fill visible.
2. **Unified cell:** fresh wallet e2e with venue order and residual withdrawal.
3. **Cross-chain cell:** one fresh cross-chain lifecycle, both phases timed.
4. **Spot L1:** decide scope; if in, a full create→trade→withdraw run.
5. **Depeg row:** add to the stress set; show the self-lending book's breach.
6. **Path stress:** simulate a multi-day path, not a point, and report the HF trajectory.
7. **LP return:** a book that runs to maturity and pays interest; then the return is not 0.
8. **Timeliness:** measure breach→settled for every liquidation.

## F. Known distortions we have not removed

- Venue trading capital is **minted**; loan capital is genuinely vault-funded.
- Interest freezes at maturity; no penalty, no enforcement.
- `FACTS_MODE=mock`, `ProofMode::DryRun`, `gas_cost: 0` — the cost model is not production-true.
- Point stress only; no depeg.
- wstETH 97/168 buckets; WETH/WBTC have no archive backfill.
- Self-lending is allowed and is the largest book.
