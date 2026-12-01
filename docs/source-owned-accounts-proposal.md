# Proposal: source-owned accounts on the mainnet mirror

**Status:** proposed, not built. Written 2026-11-26 after Roll F.

## The problem

A consumer's liquidation on chain 1 sells collateral through a forked mainnet
pool. After the first such swap the pool stops following mainnet, and its price
drifts for as long as the epoch lasts.

Measured on the live mirror, 2026-11-26, pool `0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640`
(USDC/WETH 0.05 %), read at 15:31Z, 85 minutes after the first DALOC swap touched
it at 14:05:48Z:

| | mirror | mainnet |
|---|---|---|
| USDC per WETH (slot 0) | 1702.50 | 1682.36 |
| tick (slot 0) | 201921 | 202040 |
| in-range liquidity (slot 4) | same word | same word |
| pool's USDC balance | 12,501,909 | 12,300,600 |
| pool's WETH balance | 33,340.92 | 33,465.18 |

The price is 1.20 % from mainnet's, 24 times the pool's fee tier. The engine's
own drift lens reported it at the moment it began (`drift sample mismatch` on
slots 0 and 3 at 14:05:48.960Z).

## Why it happens

It is the copy-on-write rule doing what it says (`crates/devnet/src/cow.rs`,
`crates/devnet/src/scan.rs`):

1. The engine applies each source block's storage changes to the watched
   accounts. The pool is watched, so before the swap it tracked mainnet block by
   block.
2. The scanner traces every transaction mined on the mirror itself and marks
   each storage slot it wrote as devnet-owned.
3. The applier skips a source change to a devnet-owned slot, so the mirror's
   own writes are never overwritten.

A swap writes the pool's slot 0 (price and tick), its fee accumulators, the
current observation and, when it crosses a tick, the liquidity word and that
tick's data. Those slots are devnet-owned from then on. The slots the swap did
not write still follow mainnet. The pool on the mirror is then three things at
once:

- **price and tick:** frozen at the mirror's last swap;
- **liquidity and untouched ticks:** mainnet's, for mainnet's current tick;
- **token inventory:** the fork's, plus the mirror's own flows. USDC and WETH on
  chain 1 are fixture addresses (ADR 0010: whole-account devnet-owned), so no
  holder's balance there has followed mainnet since the pin, the pool's
  included. This part predates any swap.

Two statements in the tree rest on the first of these being impossible:

- `config/scenario.toml`: "Chain 1 names no pool on purpose. Its pools are
  forked mainnet pools the engine mirrors from the source at every block, so
  they already carry the real market's arbitrage."
- the consumer's seed registry (`tools/seed/cli/src/mirror.rs` in the DALOC
  monorepo) refuses an arbitrage row on chain 1: "its pools follow mainnet".

Both are true only until the first mirror swap.

## What is rejected

**An arbitrageur on chain 1**, as chain 999 has. It is the right actor on chain
999 because the venue's follow cannot mirror a pool's storage at all: there is
no source state to return to, so a trader holds the pool to the venue's price.
On chain 1 the source's state is available at every block, and an arbitrageur
would be worse than using it:

- it holds the pool to the venue's price for the asset, not to the pool's own
  mainnet state. Those are two markets with a basis between them;
- it restores the price and nothing else. Depth is what a sale-discount
  measurement reads, and the liquidity distribution would stay the hybrid above;
- every trade it makes is a mirror transaction, so it marks more of the pool
  devnet-owned.

**Not marking the pool's slots at all** (the source simply wins). Source changes
arrive only for slots the source block wrote. A slot the mirror wrote and
mainnet does not write again (a crossed tick's fields, an observation) would
keep the mirror's value with no mark to explain it. The hot slots would heal
within a block; the rest would be a silent residue.

## The proposal

Give the mainnet engine the opposite of `fixture_addresses`: a declared list of
**source-owned accounts**. A mirror transaction may write to such an account,
and the write lasts until the engine's next pass; then the engine hands the
written keys back to the source.

The hand-back already exists. `POST /admin/shadow` with `clear`
(`AdminSurface::hand_back`, `crates/devnet/src/admin.rs`) reads the source's
values for the named keys at the cursor, writes them to the mirror, and drops
their marks, fail-closed: a source read that fails leaves the marks intact and
the next request retries. On the mainnet mirror the source can serve the
cursor's state at any time (ADR 0009 names this as the one asymmetry with the
venue). What is missing is a declaration and a trigger.

### 1. The declaration

`[services.engine] source_owned = ["0x…", …]` in the mainnet instance's
specialization, next to `fixture_addresses`. The loader refuses:

- an address that is also a fixture address (one account cannot have both
  owners);
- an address that is not in the watchlist (an unwatched account receives no
  source changes, so handing it back once would leave it frozen at that block);
- the key on the venue instance (its source cannot serve the cursor's state,
  ADR 0009; chain 999 keeps its arbitrageur).

### 2. The trigger

In the applier, after the scan of the mirror's own blocks
(`scan_own_blocks`, `crates/mainnet/src/apply/prepend.rs`) and before the next
source block is applied: for each source-owned account that the scan just
marked keys of, hand back exactly those keys. The scan already knows them,
per account and per slot.

The order matters and is the existing one: the hand-back reads the source at
the cursor, which is the block the mirror's state reflects. The source block
applied next then carries any change to those keys forward, because they are
no longer marked.

A hand-back that fails holds the keys marked and is retried on the next pass.
It does not hold the apply: a pool that follows one pass late is the state the
mirror is in today, and a stopped chain is worse.

Scope is the account's own storage. The hand-back does not touch another
account's slots, so the swapper's balances stay devnet-owned (the tester keeps
what the sale paid), and the pool's token inventory stays what it is (see the
limits).

### 3. Where the list comes from

The consumer's seed registry already joins each market with its catalog sale
route and prints the lines the mirror must carry (`seed-registry mirror`: the
feed bridge and fixture lines for chain 1, the oracle words and arbitrage rows
for chain 999). For each chain-1 market with `pool = "fork"` it would print the
route's pool addresses as the `source_owned` list, and stop printing nothing.
The registry's refusal text and the comment in `config/scenario.toml` change to
say why the pools follow mainnet: the engine hands them back.

### 4. What is observable

- a counter of keys handed back per source-owned account, and one of failed
  hand-backs;
- the existing drift lens, which then stays quiet on these accounts;
- `/status` lists the source-owned accounts beside the shadowed ones.

## What a consumer sees

A liquidation's sale executes against the pool as mainnet has it at the
cursor. Its price impact stays for at most one engine pass (one source block,
about 12 s, plus the follow margin), then the pool is mainnet's again: the same
thing an arbitrageur does to that pool on mainnet within a block. Two sales
inside one pass see each other's impact. The seller's proceeds are unaffected.

## Limits, stated

- **Inventory.** The pool's price, tick, liquidity and tick data become
  mainnet's; its token balances do not, because the tokens are fixtures.
  Uniswap v3 prices a swap from the first set, so price and depth are right. A
  payout larger than the mirror's inventory of the paid token would revert. At
  the measured balances (12.5 M USDC, 33,341 WETH) no test flow is near it, but
  it is a bound and not a guarantee.
- **Token accounting on the mirror does not balance** for a source-owned pool:
  a tester's sale leaves the pool holding the collateral while the pool's own
  books are mainnet's. That is the price of a pool that follows the real
  market, and no consumer reads it.
- **One pass of lag.** Between a mirror swap and the hand-back the pool is the
  mirror's. A consumer that reads the pool inside that window reads the
  post-swap price, as it would on mainnet before the next block.

## Tests the build would need

- a mirror transaction writes three slots of a source-owned account and one of
  another account: after the pass the three hold the source's values at the
  cursor and are unmarked; the fourth is still devnet-owned;
- a source block that writes one of those slots after the hand-back is applied
  (the slot follows again);
- a failed source read leaves the marks and the mirror's values, and the next
  pass hands them back;
- the loader's three refusals;
- on the live mirror: after one swap through a declared pool, slot 0 equals the
  source's within one pass and the drift lens reports nothing.

## Not part of this

Handing the Roll F pool back by hand (`/admin/shadow` with `all` and `clear`)
would move its price by the 1.20 % above under running positions; the owner
decided against it for this epoch. A new epoch resets every pool to the pin.
