//! `arbitrage` — the trader that keeps chain 999's pools at the venue's price.
//!
//! Why this exists
//! ---------------
//! A v3 pool on V is the fork pin's state plus the devnet's own swaps: the
//! follow cannot mirror a pool's storage, so none of the real market's flow
//! reaches it. The venue's price keeps moving — the simulator follows the live
//! venue — and with nobody trading the difference the pool walks out of its
//! own fee band. The consumer then prices a sale against a pool its oracle
//! disagrees with and (rightly) refuses to quote the asset (measured
//! 2026-11-25: WHYPE/USDC 1.27 % from the venue's oracle inside an hour of a
//! manual `make price-reset`). On the real chain an arbitrageur closes that
//! gap; this is that actor.
//!
//! The rule
//! --------
//! Per kept pool (`arbitrage = true` in `config/scenario.toml`) and pass:
//!
//! * the **reference** is the venue's price for the row's first market — a
//!   perp's oracle, a spot pair's mid, a scenario's owned price;
//! * it trades **only outside the pool's own fee band**,
//!   `|pool / reference − 1| > fee / 1e6`: the attestation's test, and the
//!   point at which a real arbitrageur's trade starts to pay. The fee tier is
//!   read from the pool; there is no other threshold;
//! * the swap **stops at the reference**, not at the band's edge. A real
//!   arbitrageur stops at the edge because the last unit there earns nothing,
//!   and the rest of a real pool's flow carries the price inward. Here this is
//!   the pool's only standing flow and it runs once per interval while the
//!   venue ticks in between: a pool left on the edge is outside the band again
//!   on the next tick against it, and the upper edge,
//!   `reference / (1 − fee)`, is outside the consumer's symmetric band to
//!   begin with (`math::tests` pins both). Stopping at the reference leaves
//!   the whole fee tier as margin on both sides.
//!
//! Scenarios
//! ---------
//! What moves the **venue** moves the reference and is followed: `make price`
//! owns the venue's market at a number, and the pool is traded there. What
//! moves the **pool** away from the venue — a liquidation's sale — is traded
//! back. A scenario that wants the pool to stay away [`Arbitrageur::hold`]s
//! it: the pool is skipped until the hold's expiry. A silent venue (a stalled
//! plane) is no reference and nothing is traded against it.
//!
//! One sender
//! ----------
//! Every pool move on V goes through [`Arbitrageur::settle`]: the passes here
//! and the scenario verb's own pool step ([`Arbitrageur::step`], which
//! `scripts/price.sh` calls), from one account, sized by the pool's quoter,
//! through one router call. The account's inventory is the table's declared
//! stock: a move that needs more of a token than the account holds has the
//! engine's faucet set the balance to the stock row (logged), and a move that
//! needs more than the row is refused with the amount it needed.
mod chain;
mod math;
mod report;
#[cfg(test)]
mod tests;

pub(crate) use chain::AnvilChain;
pub(crate) use report::{HoldStatus, Move, Status};

use crate::error::{Error, Result};
use crate::feed::MarketFeed;
use alloy_primitives::{Address, U256};
use diorama_config::{ScenarioPool, ScenarioStock, ScenarioTable};
use futures_util::future::BoxFuture;
use math::Orientation;
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// What a pool is: its two tokens, their decimals, its fee tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolFacts {
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    /// `fee()`: parts per million.
    pub fee_pips: u32,
}

/// One direction through one pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Leg {
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub fee_pips: u32,
}

/// The quoter's answer for a move to a price limit: the exact input it
/// consumes, and where the pool ends (the limit, unless liquidity ran out).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reach {
    pub amount_in: U256,
    pub sqrt_after: U256,
}

/// The chain as the arbitrageur sees it — V and the engine's faucet behind
/// one seam, so the rule is tested against a pool without a node.
pub(crate) trait Chain: Send + Sync {
    fn pool_facts(&self, pool: Address) -> BoxFuture<'_, Result<PoolFacts>>;
    fn decimals(&self, token: Address) -> BoxFuture<'_, Result<u8>>;
    /// The pool's `slot0.sqrtPriceX96`.
    fn sqrt_price(&self, pool: Address) -> BoxFuture<'_, Result<U256>>;
    /// The exact input a swap along `leg` to the price limit `target` takes.
    fn input_to_reach(&self, leg: Leg, target: U256) -> BoxFuture<'_, Result<Reach>>;
    /// The account's balance of `token`.
    fn balance(&self, token: Address) -> BoxFuture<'_, Result<U256>>;
    /// The declared mint: set the account's balance of `token` to `amount`.
    fn refill(&self, token: Address, amount: U256) -> BoxFuture<'_, Result<()>>;
    /// Swap up to `amount_in` along `leg`, stopping at the price limit.
    fn swap(&self, leg: Leg, amount_in: U256, target: U256) -> BoxFuture<'_, Result<()>>;
}

/// What the arbitrageur could not do. Each names what an operator changes.
#[derive(Debug, thiserror::Error)]
pub enum Fault {
    /// The move needs more of a token than its declared stock.
    #[error(
        "insufficient inventory: moving {asset}'s pool to {target} needs {needed} of token {token}; \
         the arbitrageur holds {held} and the token's declared stock is {stock} \
         (config/scenario.toml [[chain.999.arbitrageur.stock]]) — nothing was sent"
    )]
    Inventory {
        asset: String,
        target: Decimal,
        token: Address,
        needed: String,
        held: String,
        stock: String,
    },
    /// A token the pool trades has no stock row at all.
    #[error(
        "{asset}'s pool trades token {token}, which has no [[chain.999.arbitrageur.stock]] row in \
         config/scenario.toml: the arbitrageur has nothing declared to spend"
    )]
    NoStock { asset: String, token: Address },
    /// The row's `token_999` is not one of the pool's tokens.
    #[error("[asset.{asset}] token_999 {base} is neither token of pool {pool}")]
    NotInPool {
        asset: String,
        base: Address,
        pool: Address,
    },
    /// The pool has no liquidity all the way to the price.
    #[error("{asset}'s pool has no liquidity to {target}: a swap stops at {reached}")]
    Shallow {
        asset: String,
        target: Decimal,
        reached: String,
    },
    /// The swap spent everything it was given and the pool is still short.
    #[error(
        "{asset}'s pool stopped short of {target} at {reached}: the swap spent all {spent} of token \
         {token} it was given (the pool moved between the quote and the swap)"
    )]
    StoppedShort {
        asset: String,
        target: Decimal,
        reached: String,
        spent: String,
        token: Address,
    },
    /// The venue serves no current price for the pool's market.
    #[error("the venue serves no live price for {market}: {asset}'s pool has no reference")]
    NoReference { asset: String, market: String },
    /// A price the pool cannot be at.
    #[error("{price} is not a price {asset}'s pool can be at")]
    Unpriceable { asset: String, price: String },
    /// The engine's faucet did not set the balance.
    #[error("the engine's faucet could not set the arbitrageur's balance of token {token} (HTTP {status}): {answer}")]
    Faucet {
        token: Address,
        status: u16,
        answer: String,
    },
}

impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        Error::Arbitrage(Box::new(fault))
    }
}

/// A token and its decimals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token {
    address: Address,
    decimals: u8,
}

/// A declared pool with the facts read from the chain.
#[derive(Debug, Clone)]
struct Pool {
    row: ScenarioPool,
    fee_pips: u32,
    orientation: Orientation,
    token0: Token,
    token1: Token,
}

impl Pool {
    fn new(row: ScenarioPool, facts: PoolFacts) -> Result<Self> {
        let base_is_token0 = if row.base == facts.token0 {
            true
        } else if row.base == facts.token1 {
            false
        } else {
            return Err(Fault::NotInPool {
                asset: row.asset,
                base: row.base,
                pool: row.pool,
            }
            .into());
        };
        Ok(Self {
            row,
            fee_pips: facts.fee_pips,
            orientation: Orientation {
                base_is_token0,
                decimals0: facts.decimals0,
                decimals1: facts.decimals1,
            },
            token0: Token {
                address: facts.token0,
                decimals: facts.decimals0,
            },
            token1: Token {
                address: facts.token1,
                decimals: facts.decimals1,
            },
        })
    }

    fn price_at(&self, sqrt: U256) -> Result<Decimal> {
        math::price_at(sqrt, self.orientation).ok_or_else(|| self.unpriceable(sqrt.to_string()))
    }

    fn limit_for(&self, price: Decimal) -> Result<U256> {
        math::sqrt_price_for(price, self.orientation)
            .ok_or_else(|| self.unpriceable(price.to_string()))
    }

    fn unpriceable(&self, price: String) -> Error {
        Fault::Unpriceable {
            asset: self.row.asset.clone(),
            price,
        }
        .into()
    }

    /// The price at `sqrt` for a message: the decimal, or the raw word when
    /// the pool sits where no decimal reaches.
    fn shown(&self, sqrt: U256) -> String {
        math::price_at(sqrt, self.orientation).map_or_else(
            || format!("sqrtPriceX96 {sqrt}"),
            |price| report::shown(price).to_string(),
        )
    }

    /// The direction that moves the pool from `now` to `target`: token1 per
    /// token0 falls when token0 is sold in.
    fn leg(&self, now: U256, target: U256) -> (Leg, Token) {
        let (token_in, token_out) = if target < now {
            (self.token0, self.token1)
        } else {
            (self.token1, self.token0)
        };
        let leg = Leg {
            pool: self.row.pool,
            token_in: token_in.address,
            token_out: token_out.address,
            fee_pips: self.fee_pips,
        };
        (leg, token_in)
    }
}

/// The table's rows with the chain's facts beside them (read once: a pool's
/// tokens and fee tier, a token's decimals, never change).
struct Resolved {
    pools: Vec<Pool>,
    /// Each stock row in the token's own units.
    stock: HashMap<Address, U256>,
    decimals: HashMap<Address, u8>,
}

impl Resolved {
    fn find(&self, selector: &str) -> Result<&Pool> {
        self.pools
            .iter()
            .find(|pool| names(&pool.row, selector))
            .ok_or_else(|| unknown_pool(selector))
    }
}

/// Whether `selector` names the row: its asset name, or its pool address.
fn names(row: &ScenarioPool, selector: &str) -> bool {
    row.asset == selector || Address::from_str(selector).is_ok_and(|address| address == row.pool)
}

fn unknown_pool(selector: &str) -> Error {
    Error::bad_request(format!(
        "`{selector}` is not an asset or a pool of config/scenario.toml's chain-999 rows"
    ))
}

/// A scenario's hold on one pool.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hold {
    until_ms: u64,
    reason: String,
}

/// What one pass found at one pool.
enum Kept {
    /// A scenario holds the pool away from the venue.
    Held,
    /// The venue serves no current price for the pool's market.
    Silent,
    /// Inside its own fee band: nothing to do.
    Inside,
    /// Outside the band, and traded back to the reference.
    Traded(Move),
}

/// The actor. One per simulator, shared by its loop and the control API.
pub(crate) struct Arbitrageur {
    chain: Arc<dyn Chain>,
    feed: Arc<MarketFeed>,
    account: Address,
    interval: Duration,
    rows: Vec<ScenarioPool>,
    stock_rows: Vec<ScenarioStock>,
    resolved: tokio::sync::OnceCell<Resolved>,
    /// One pool move at a time: one account, one nonce sequence, and a quote
    /// that must still describe the pool when its swap is sent.
    turn: tokio::sync::Mutex<()>,
    holds: Mutex<HashMap<Address, Hold>>,
    /// What each pool last had to say (a fault, a silent venue), so a
    /// standing condition speaks once and not once per pass.
    said: Mutex<HashMap<Address, String>>,
    /// Each pool's last move.
    moves: Mutex<HashMap<Address, Move>>,
}

impl Arbitrageur {
    /// The arbitrageur of the table's chain-999 rows, or `None` for a table
    /// that declares no pool there.
    pub(crate) fn from_table(
        table: &ScenarioTable,
        chain: Arc<dyn Chain>,
        feed: Arc<MarketFeed>,
    ) -> Option<Self> {
        let rows = table.pools();
        let declared = table.pool_chain()?;
        if rows.is_empty() {
            return None;
        }
        Some(Self {
            chain,
            feed,
            account: declared.arbitrageur.account,
            interval: Duration::from_millis(declared.arbitrageur.interval_ms),
            rows,
            stock_rows: declared.arbitrageur.stock.clone(),
            resolved: tokio::sync::OnceCell::new(),
            turn: tokio::sync::Mutex::new(()),
            holds: Mutex::new(HashMap::new()),
            said: Mutex::new(HashMap::new()),
            moves: Mutex::new(HashMap::new()),
        })
    }

    /// The pools the passes keep (`arbitrage = true`), for the boot line.
    pub(crate) fn kept(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|row| row.arbitrage)
            .map(|row| format!("{}@{}", row.asset, row.reference))
            .collect()
    }

    /// The loop: one pass per interval, for the life of the process.
    pub(crate) async fn run(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            self.pass(crate::now_ms()).await;
        }
    }

    /// One pass over the kept pools. Idle pools say nothing; a swap is one
    /// line; a fault is an error, once per distinct fault.
    pub(crate) async fn pass(&self, now_ms: u64) {
        let resolved = match self.resolved().await {
            Ok(resolved) => resolved,
            Err(e) => {
                self.say(Address::ZERO, tracing::Level::ERROR, &e.to_string());
                return;
            }
        };
        self.unsay(Address::ZERO);
        for pool in resolved.pools.iter().filter(|pool| pool.row.arbitrage) {
            match self.keep(pool, now_ms).await {
                Ok(Kept::Silent) => {
                    let silent = Fault::NoReference {
                        asset: pool.row.asset.clone(),
                        market: pool.row.reference.clone(),
                    };
                    self.say(pool.row.pool, tracing::Level::WARN, &silent.to_string());
                }
                Ok(Kept::Traded(moved)) => {
                    self.unsay(pool.row.pool);
                    self.record(moved, Cause::Band);
                }
                Ok(Kept::Held | Kept::Inside) => self.unsay(pool.row.pool),
                Err(e) => self.say(pool.row.pool, tracing::Level::ERROR, &e.to_string()),
            }
        }
    }

    /// One pool, one pass: trade it back to the reference when it is outside
    /// its own fee band, and only then.
    async fn keep(&self, pool: &Pool, now_ms: u64) -> Result<Kept> {
        if self.held(&pool.row, now_ms).is_some() {
            return Ok(Kept::Held);
        }
        let Some(reference) = reference(&self.feed, &pool.row.reference, now_ms) else {
            return Ok(Kept::Silent);
        };
        let price = pool.price_at(self.chain.sqrt_price(pool.row.pool).await?)?;
        let outside = math::gap(price, reference)
            .is_some_and(|gap| math::outside_band(gap, pool.fee_pips));
        if !outside {
            return Ok(Kept::Inside);
        }
        self.settle(pool, reference).await.map(Kept::Traded)
    }

    /// The scenario verb's pool step: move `selector`'s pool to `price`, or —
    /// with no price — to the venue's price now. Unconditional: the caller is
    /// a scenario, so the band and a hold do not apply.
    pub(crate) async fn step(
        &self,
        selector: &str,
        price: Option<Decimal>,
        now_ms: u64,
    ) -> Result<Move> {
        let pool = self.resolved().await?.find(selector)?;
        let target = match price {
            Some(price) => price,
            None => {
                reference(&self.feed, &pool.row.reference, now_ms).ok_or_else(|| {
                    Fault::NoReference {
                        asset: pool.row.asset.clone(),
                        market: pool.row.reference.clone(),
                    }
                })?
            }
        };
        match self.settle(pool, target).await {
            Ok(moved) => {
                self.unsay(pool.row.pool);
                self.record(moved.clone(), Cause::Scenario);
                Ok(moved)
            }
            Err(e) => {
                self.say(pool.row.pool, tracing::Level::ERROR, &e.to_string());
                Err(e)
            }
        }
    }

    /// Move the pool to `target`: size the swap with the pool's own quoter,
    /// make sure the account holds the input, send it with the target as the
    /// price limit, and read the pool back. The one way a pool on V is moved.
    async fn settle(&self, pool: &Pool, target: Decimal) -> Result<Move> {
        let _turn = self.turn.lock().await;
        let limit = pool.limit_for(target)?;
        let before = self.chain.sqrt_price(pool.row.pool).await?;
        if before == limit {
            return Ok(Move::already_there(pool, target, before));
        }
        let (leg, token_in) = pool.leg(before, limit);
        let reach = self.chain.input_to_reach(leg, limit).await?;
        if reach.sqrt_after != limit {
            return Err(Fault::Shallow {
                asset: pool.row.asset.clone(),
                target,
                reached: pool.shown(reach.sqrt_after),
            }
            .into());
        }
        let offered = self.fund(pool, token_in, target, reach.amount_in).await?;
        self.chain.swap(leg, offered, limit).await?;
        let after = self.chain.sqrt_price(pool.row.pool).await?;
        let spent = offered.saturating_sub(self.chain.balance(leg.token_in).await?);
        // The limit stopped the swap unless it spent everything it was given:
        // a pool that reads elsewhere a block later was moved by someone else
        // after this swap reached its target, which is not this swap's fault.
        if after != limit && spent >= offered {
            return Err(Fault::StoppedShort {
                asset: pool.row.asset.clone(),
                target,
                reached: pool.shown(after),
                spent: report::whole(spent, token_in.decimals),
                token: token_in.address,
            }
            .into());
        }
        Ok(Move::swapped(pool, target, (before, after), (token_in, spent)))
    }

    /// Make sure the account holds `needed` of the input token, and answer
    /// what it holds. Short of it, the declared stock is minted (the engine's
    /// faucet sets the balance to the row) — or, when the row itself is short
    /// of the move, the move is refused with the amount it needed.
    async fn fund(
        &self,
        pool: &Pool,
        token: Token,
        target: Decimal,
        needed: U256,
    ) -> Result<U256> {
        let held = self.chain.balance(token.address).await?;
        if held >= needed {
            return Ok(held);
        }
        let stock = self.stock_of(pool, token.address).await?;
        if stock < needed {
            return Err(Fault::Inventory {
                asset: pool.row.asset.clone(),
                target,
                token: token.address,
                needed: report::whole(needed, token.decimals),
                held: report::whole(held, token.decimals),
                stock: report::whole(stock, token.decimals),
            }
            .into());
        }
        self.chain.refill(token.address, stock).await?;
        tracing::info!(
            account = %self.account,
            token = %token.address,
            held_before = %report::whole(held, token.decimals),
            needed = %report::whole(needed, token.decimals),
            balance = %report::whole(stock, token.decimals),
            "arbitrageur: inventory refilled to the declared stock (the engine's faucet set the balance)"
        );
        Ok(stock)
    }

    async fn stock_of(&self, pool: &Pool, token: Address) -> Result<U256> {
        self.resolved()
            .await?
            .stock
            .get(&token)
            .copied()
            .ok_or_else(|| {
                Fault::NoStock {
                    asset: pool.row.asset.clone(),
                    token,
                }
                .into()
            })
    }

    /// The rows with the chain's facts, read on first use and kept. A fault
    /// (V still booting, a row the chain contradicts) is retried next time.
    async fn resolved(&self) -> Result<&Resolved> {
        self.resolved.get_or_try_init(|| self.resolve()).await
    }

    async fn resolve(&self) -> Result<Resolved> {
        let mut stock = HashMap::new();
        let mut decimals = HashMap::new();
        for row in &self.stock_rows {
            let places = self.chain.decimals(row.token).await?;
            let unit = U256::from(10u8)
                .checked_pow(U256::from(places))
                .ok_or(Error::Overflow {
                    what: "a stock token's decimals",
                })?;
            let amount = U256::from(row.amount)
                .checked_mul(unit)
                .ok_or(Error::Overflow {
                    what: "a stock row in the token's units",
                })?;
            stock.insert(row.token, amount);
            decimals.insert(row.token, places);
        }
        let mut pools = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let pool = Pool::new(row.clone(), self.chain.pool_facts(row.pool).await?)?;
            for token in [pool.token0.address, pool.token1.address] {
                if !stock.contains_key(&token) {
                    return Err(Fault::NoStock {
                        asset: row.asset.clone(),
                        token,
                    }
                    .into());
                }
            }
            pools.push(pool);
        }
        Ok(Resolved {
            pools,
            stock,
            decimals,
        })
    }

    // ---- holds ------------------------------------------------------------

    /// A scenario holds `selector`'s pool away from the venue for `seconds`:
    /// the passes skip it until then. A hold always expires — a scenario that
    /// ends without releasing it must not leave the pool unkept for good.
    pub(crate) fn hold(
        &self,
        selector: &str,
        seconds: u64,
        reason: &str,
        now_ms: u64,
    ) -> Result<HoldStatus> {
        let row = self.row(selector)?;
        if seconds == 0 {
            return Err(Error::bad_request(
                "a hold needs its length in seconds (it always expires)",
            ));
        }
        let until_ms = now_ms.saturating_add(seconds.saturating_mul(1_000));
        let hold = Hold {
            until_ms,
            reason: reason.to_string(),
        };
        self.holds().insert(row.pool, hold.clone());
        tracing::warn!(
            asset = %row.asset,
            pool = %row.pool,
            seconds,
            reason = %reason,
            "arbitrageur: a scenario holds the pool; it is not traded back until the hold ends"
        );
        Ok(HoldStatus::of(&hold, now_ms))
    }

    /// End `selector`'s hold now. Answers whether there was one.
    pub(crate) fn release(&self, selector: &str) -> Result<bool> {
        let row = self.row(selector)?;
        let released = self.holds().remove(&row.pool).is_some();
        if released {
            tracing::info!(asset = %row.asset, pool = %row.pool, "arbitrageur: the hold is released; the pool is kept again");
        }
        Ok(released)
    }

    /// The pool's live hold. An expired one ends here, with its one line.
    fn held(&self, row: &ScenarioPool, now_ms: u64) -> Option<Hold> {
        let mut holds = self.holds();
        let hold = holds.get(&row.pool)?.clone();
        if now_ms < hold.until_ms {
            return Some(hold);
        }
        holds.remove(&row.pool);
        tracing::info!(asset = %row.asset, pool = %row.pool, reason = %hold.reason, "arbitrageur: the hold expired; the pool is kept again");
        None
    }

    fn row(&self, selector: &str) -> Result<&ScenarioPool> {
        self.rows
            .iter()
            .find(|row| names(row, selector))
            .ok_or_else(|| unknown_pool(selector))
    }

    fn holds(&self) -> std::sync::MutexGuard<'_, HashMap<Address, Hold>> {
        self.holds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- what it says -----------------------------------------------------

    /// Say a standing condition once: again only when its words change.
    fn say(&self, pool: Address, level: tracing::Level, words: &str) {
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        if said.get(&pool).is_some_and(|last| last == words) {
            return;
        }
        said.insert(pool, words.to_string());
        if level == tracing::Level::ERROR {
            tracing::error!(pool = %pool, "arbitrageur: {words}");
        } else {
            tracing::warn!(pool = %pool, "arbitrageur: {words}");
        }
    }

    fn unsay(&self, pool: Address) {
        self.said
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&pool);
    }

    /// The one line a swap gets, and its place in the status.
    fn record(&self, moved: Move, cause: Cause) {
        if moved.swapped {
            cause.log(&moved);
        }
        self.moves
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(moved.pool, moved);
    }
}

/// Why a pool was swapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A pass found it outside its own fee band.
    Band,
    /// The scenario verb's pool step asked for it.
    Scenario,
}

impl Cause {
    /// The swap's one line: the pool, the price before, the reference (or the
    /// scenario's price), the price after, the amount in.
    fn log(self, moved: &Move) {
        match self {
            Cause::Band => tracing::info!(
                asset = %moved.asset,
                pool = %moved.pool,
                price_before = %moved.price_before,
                reference = %moved.target,
                price_after = %moved.price_after,
                amount_in = %moved.amount_in,
                token_in = %moved.token_in,
                "arbitrageur: pool outside its fee band, swapped to the venue's price"
            ),
            Cause::Scenario => tracing::info!(
                asset = %moved.asset,
                pool = %moved.pool,
                price_before = %moved.price_before,
                target = %moved.target,
                price_after = %moved.price_after,
                amount_in = %moved.amount_in,
                token_in = %moved.token_in,
                "arbitrageur: pool swapped by a scenario's step"
            ),
        }
    }
}

/// The venue's price for `market`, when the venue is speaking: a perp's
/// oracle or a spot pair's mid no older than the market plane's staleness
/// window, or a scenario's held price (the scenario's present, never stale).
/// `None` is a silent venue — stalled, down, or a market it does not carry —
/// and a pool is not traded against a price nobody is quoting.
///
/// A held price is followed in either posture (owned or market) when it holds
/// the whole asset; a perp-only hold (`make basis`) is not: the pool stays on
/// the live market underneath, which is the basis the move opens.
pub(crate) fn reference(feed: &MarketFeed, market: &str, now_ms: u64) -> Option<Decimal> {
    if let Some(held) = feed.asset_hold_oracle(market) {
        return Some(held);
    }
    let (price, age_ms) = match feed.live_oracle(market) {
        Some(oracle) => (oracle, feed.stale_ms(market, now_ms)?),
        None => (feed.live_mark(market)?, feed.mids_age_ms(now_ms)?),
    };
    (age_ms <= MarketFeed::MAX_STALE_MS && price > Decimal::ZERO).then_some(price)
}
