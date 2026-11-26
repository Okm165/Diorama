//! The rule, against a pool without a node: a constant-liquidity v3 pool and a
//! faucet behind the [`Chain`] seam, and the simulator's own market feed as
//! the venue. Every number a test starts from is one the live substrate
//! showed on 2026-11-25.
use super::*;
use crate::feed::hold::{Hold, Posture, Scope};
use crate::feed::PriceOverride;
use alloy_primitives::{address, U512};

const WHYPE: Address = address!("5555555555555555555555555555555555555555");
const USDC: Address = address!("b88339CB7199b77E23DB6E890353E22632Ba630f");
const USDT0: Address = address!("B8CE59FC3717ada4C02eaDF9682A9e934F625ebb");
const WHYPE_POOL: Address = address!("e712D505572b3f84C1B4deB99E1BeAb9dd0E23c9");
const USDT_POOL: Address = address!("55443b2A8Ee28dc35172d9e7D8982b4282415356");
/// The live pools' in-range liquidity.
const WHYPE_LIQUIDITY: u128 = 305_317_473_717_995_395;
const USDT_LIQUIDITY: u128 = 41_855_673_686_288;

const NOW: u64 = 1_795_640_000_000;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).expect("a decimal")
}

/// The table under test: both chain-999 pools, the stock given per test.
fn table(whype_kept: bool, stock: &[(Address, u64)]) -> ScenarioTable {
    let stock: String = stock
        .iter()
        .map(|(token, amount)| {
            format!("[[chain.999.arbitrageur.stock]]\ntoken = \"{token}\"\namount = {amount}\n")
        })
        .collect();
    let src = format!(
        r#"
[chain.999]
swap_router = "0x6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77"
swap_quoter = "0x03A918028f22D9E1473B7959C927AD7425A45C7C"

[chain.999.arbitrageur]
account = "0x00000000000000000000000000000000005ce0a1"
interval_ms = 2000
gas_stipend_wei = "1000000000000000000"

{stock}
[asset.WHYPE]
venue = "HYPE @107"
pool_999 = "{WHYPE_POOL}"
token_999 = "{WHYPE}"
arbitrage = {whype_kept}

[asset.USDT]
venue = "@166"
pool_999 = "{USDT_POOL}"
token_999 = "{USDT0}"
arbitrage = true
"#
    );
    ScenarioTable::parse(&src, "test").expect("the test table loads")
}

const FULL_STOCK: [(Address, u64); 3] = [(USDC, 1_000_000), (WHYPE, 16_000), (USDT0, 1_000_000)];

struct FakePool {
    facts: PoolFacts,
    sqrt: U256,
    liquidity: u128,
    /// Where the pool's liquidity ends on the way down (`None` = nowhere).
    floor: Option<U256>,
}

#[derive(Default)]
struct FakeState {
    pools: HashMap<Address, FakePool>,
    balances: HashMap<Address, U256>,
    refills: Vec<(Address, U256)>,
    /// `(pool, token in, amount spent)` per sent swap.
    swaps: Vec<(Address, Address, U256)>,
    faucet_down: bool,
    /// Somebody else's swap landing right after a quote: the pool is here
    /// when the quoted swap is sent.
    after_quote: Option<U256>,
}

/// A pool whose liquidity is constant across the range a test moves it, a
/// balance sheet, and a faucet.
#[derive(Default)]
struct FakeChain {
    state: Mutex<FakeState>,
}

impl FakeChain {
    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_pool(self, pool: Address, facts: PoolFacts, liquidity: u128, sqrt: U256) -> Self {
        self.state().pools.insert(
            pool,
            FakePool {
                facts,
                sqrt,
                liquidity,
                floor: None,
            },
        );
        self
    }

    fn give(&self, token: Address, whole: u64, decimals: u8) {
        let raw = U256::from(whole) * U256::from(10u8).pow(U256::from(decimals));
        self.state().balances.insert(token, raw);
    }

    /// Somebody else's swap: the pool is at `sqrt` now.
    fn push(&self, pool: Address, sqrt: U256) {
        self.state().pools.get_mut(&pool).expect("the pool").sqrt = sqrt;
    }

    fn swaps(&self) -> usize {
        self.state().swaps.len()
    }

    /// The input a move from `now` to `target` takes, fee included.
    fn need(pool: &FakePool, target: U256) -> U256 {
        let (now, target, liquidity) = (U512::from(pool.sqrt), U512::from(target), U512::from(pool.liquidity));
        let q96 = U512::from(1u8) << 96usize;
        let net = if target > now {
            (liquidity * (target - now)).div_ceil(q96)
        } else {
            (liquidity * q96 * (now - target)).div_ceil(now * target)
        };
        let fee = U512::from(pool.facts.fee_pips);
        let million = U512::from(1_000_000u32);
        U256::uint_try_from((net * million).div_ceil(million - fee)).expect("fits")
    }
}

use alloy_primitives::ruint::UintTryFrom;

impl Chain for FakeChain {
    fn pool_facts(&self, pool: Address) -> BoxFuture<'_, Result<PoolFacts>> {
        let facts = self.state().pools.get(&pool).map(|p| p.facts);
        Box::pin(async move { facts.ok_or_else(|| Error::bad_request("no such pool")) })
    }

    fn decimals(&self, token: Address) -> BoxFuture<'_, Result<u8>> {
        Box::pin(async move { Ok(if token == WHYPE { 18 } else { 6 }) })
    }

    fn sqrt_price(&self, pool: Address) -> BoxFuture<'_, Result<U256>> {
        let sqrt = self.state().pools.get(&pool).map(|p| p.sqrt);
        Box::pin(async move { sqrt.ok_or_else(|| Error::bad_request("no such pool")) })
    }

    fn input_to_reach(&self, leg: Leg, target: U256) -> BoxFuture<'_, Result<Reach>> {
        let mut state = self.state();
        let pool = &state.pools[&leg.pool];
        let reached = match pool.floor {
            Some(floor) if target < floor => floor,
            _ => target,
        };
        let reach = Reach {
            amount_in: Self::need(pool, reached),
            sqrt_after: reached,
        };
        if let Some(moved) = state.after_quote.take() {
            state.pools.get_mut(&leg.pool).expect("the pool").sqrt = moved;
        }
        Box::pin(async move { Ok(reach) })
    }

    fn balance(&self, token: Address) -> BoxFuture<'_, Result<U256>> {
        let held = self.state().balances.get(&token).copied().unwrap_or_default();
        Box::pin(async move { Ok(held) })
    }

    fn refill(&self, token: Address, amount: U256) -> BoxFuture<'_, Result<()>> {
        let mut state = self.state();
        let outcome = if state.faucet_down {
            Err(Fault::Faucet {
                token,
                status: 503,
                answer: "down".into(),
            }
            .into())
        } else {
            state.balances.insert(token, amount);
            state.refills.push((token, amount));
            Ok(())
        };
        Box::pin(async move { outcome })
    }

    fn swap(&self, leg: Leg, amount_in: U256, target: U256) -> BoxFuture<'_, Result<()>> {
        let mut state = self.state();
        let need = Self::need(&state.pools[&leg.pool], target);
        let spent = need.min(amount_in);
        let pool = state.pools.get_mut(&leg.pool).expect("the pool");
        // The price limit ends the swap; an input short of the move ends it
        // first, part of the way there.
        pool.sqrt = if spent == need {
            target
        } else if target > pool.sqrt {
            pool.sqrt + (target - pool.sqrt) * spent / need
        } else {
            pool.sqrt - (pool.sqrt - target) * spent / need
        };
        let held = state.balances.entry(leg.token_in).or_default();
        *held -= spent;
        state.swaps.push((leg.pool, leg.token_in, spent));
        Box::pin(async move { Ok(()) })
    }
}

const WHYPE_FACTS: PoolFacts = PoolFacts {
    token0: WHYPE,
    token1: USDC,
    decimals0: 18,
    decimals1: 6,
    fee_pips: 3000,
};
const USDT_FACTS: PoolFacts = PoolFacts {
    token0: USDC,
    token1: USDT0,
    decimals0: 6,
    decimals1: 6,
    fee_pips: 100,
};
const WHYPE_ORIENTATION: Orientation = Orientation {
    base_is_token0: true,
    decimals0: 18,
    decimals1: 6,
};
const USDT_ORIENTATION: Orientation = Orientation {
    base_is_token0: false,
    decimals0: 6,
    decimals1: 6,
};

fn whype_at(price: &str) -> U256 {
    math::sqrt_price_for(d(price), WHYPE_ORIENTATION).expect("a limit")
}
fn usdt_at(price: &str) -> U256 {
    math::sqrt_price_for(d(price), USDT_ORIENTATION).expect("a limit")
}

/// The venue: HYPE's oracle and the USDT0/USDC pair's mid, heard at `NOW`.
fn venue(hype_oracle: &str, usdt_mid: &str) -> Arc<MarketFeed> {
    let feed = MarketFeed::memory(vec!["HYPE".into()]);
    feed.put_ctx("HYPE".into(), crate::wire::test_ctx(hype_oracle, hype_oracle), NOW);
    feed.put_spot_meta(crate::wire::SpotMeta {
        tokens: vec![],
        universe: vec![crate::wire::SpotPair {
            tokens: [268, 0],
            name: "@166".into(),
            index: 166,
            is_canonical: false,
        }],
    });
    feed.put_mids(
        std::collections::BTreeMap::from([("@166".to_string(), d(usdt_mid))]),
        NOW,
    );
    Arc::new(feed)
}

struct World {
    chain: Arc<FakeChain>,
    feed: Arc<MarketFeed>,
    arbitrageur: Arbitrageur,
}

impl World {
    /// Both pools where the fork pin left them, the venue where it was at the
    /// evidence, a funded account.
    fn new(whype_pool: &str, hype_oracle: &str) -> Self {
        Self::with_table(&table(true, &FULL_STOCK), whype_pool, hype_oracle)
    }

    fn with_table(table: &ScenarioTable, whype_pool: &str, hype_oracle: &str) -> Self {
        let chain = Arc::new(
            FakeChain::default()
                .with_pool(WHYPE_POOL, WHYPE_FACTS, WHYPE_LIQUIDITY, whype_at(whype_pool))
                .with_pool(USDT_POOL, USDT_FACTS, USDT_LIQUIDITY, usdt_at("0.998975")),
        );
        chain.give(USDC, 1_000_000, 6);
        chain.give(WHYPE, 16_000, 18);
        chain.give(USDT0, 1_000_000, 6);
        let feed = venue(hype_oracle, "0.998975");
        let arbitrageur = Arbitrageur::from_table(table, chain.clone(), feed.clone())
            .expect("the table declares pools");
        Self {
            chain,
            feed,
            arbitrageur,
        }
    }

    fn hype_oracle(&self, price: &str, at_ms: u64) {
        self.feed
            .put_ctx("HYPE".into(), crate::wire::test_ctx(price, price), at_ms);
    }

    async fn whype_price(&self) -> Decimal {
        let sqrt = self.chain.sqrt_price(WHYPE_POOL).await.expect("slot0");
        math::price_at(sqrt, WHYPE_ORIENTATION).expect("a price")
    }

    async fn whype_gap(&self, reference: &str) -> Decimal {
        math::gap(self.whype_price().await, d(reference)).expect("a gap")
    }

    async fn state_of(&self, asset: &str, now_ms: u64) -> report::PoolStatus {
        let status = self.arbitrageur.status(now_ms).await;
        status
            .pools
            .into_iter()
            .find(|pool| pool.asset == asset)
            .expect("the pool is declared")
    }
}

/// On the reference to within the limit's own flooring.
fn at_reference(gap: Decimal) -> bool {
    gap.abs() < d("0.000000000001")
}

// ---- the band -------------------------------------------------------------

#[tokio::test]
async fn a_pool_inside_its_own_fee_band_is_left_alone() {
    // 61.80 against 61.932 is −0.21 %: inside 0.30 %.
    let world = World::new("61.80", "61.932");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0, "nothing trades inside the band");
    assert_eq!(world.state_of("WHYPE", NOW).await.state, "inside");
}

/// Today's evidence: the pool at 61.210960, the venue's HYPE oracle at
/// 61.9995, −1.272 %. One pass trades it to the reference — not to the band's
/// edge — and the next pass has nothing to do.
#[tokio::test]
async fn a_pool_outside_its_band_is_swapped_to_the_reference_not_to_the_edge() {
    let world = World::new("61.210960", "61.9995");
    assert_eq!(world.state_of("WHYPE", NOW).await.state, "outside");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    let gap = world.whype_gap("61.9995").await;
    assert!(at_reference(gap), "the pool is at the reference, gap {gap}");
    // Bought back up with USDC: the pool was cheap.
    let (pool, token_in, spent) = world.chain.state().swaps[0];
    assert_eq!((pool, token_in), (WHYPE_POOL, USDC));
    assert!(spent > U256::ZERO);
    let status = world.state_of("WHYPE", NOW).await;
    assert_eq!(status.state, "inside");
    let moved = status.last_move.expect("the swap is reported");
    assert_eq!(moved.price_before, d("61.21096"));
    assert_eq!(moved.target, d("61.9995"));
    assert_eq!(moved.price_after, d("61.9995"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1, "an idle pass sends nothing");
}

/// The margin the reference buys: after a correction the venue may tick the
/// whole fee tier either way before the pool is outside again.
#[tokio::test]
async fn after_a_correction_the_next_oracle_ticks_stay_inside_the_band() {
    let world = World::new("61.210960", "62.000");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    for tick in ["62.050", "62.180", "61.830", "61.815"] {
        world.hype_oracle(tick, NOW);
        world.arbitrageur.pass(NOW).await;
        assert_eq!(world.chain.swaps(), 1, "{tick} is inside 0.30 % of 62.000");
    }
    // 62.20 is 0.32 % above where the pool was left.
    world.hype_oracle("62.200", NOW);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 2);
    assert!(at_reference(world.whype_gap("62.200").await));
}

/// USDT0/USDC is held to the venue's pair, not to parity: 0.998867 (the fork
/// pin) against the pair's 0.998975 is 1.1 bp, outside the pool's 1 bp tier,
/// and the swap ends at the pair's price. The asset is `token1` here, so this
/// is also the other orientation.
#[tokio::test]
async fn the_stable_pool_is_held_to_the_venues_pair_not_to_parity() {
    let world = World::new("61.932", "61.932");
    world.chain.push(USDT_POOL, usdt_at("0.998867"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    // USDT0 was cheap in the pool: USDC goes in.
    assert_eq!(world.chain.state().swaps[0].1, USDC);
    let sqrt = world.chain.sqrt_price(USDT_POOL).await.expect("slot0");
    let price = math::price_at(sqrt, USDT_ORIENTATION).expect("a price");
    assert!(at_reference(math::gap(price, d("0.998975")).expect("a gap")));
    assert!(math::outside_band(math::gap(price, Decimal::ONE).expect("a gap"), 100));
}

// ---- scenarios ------------------------------------------------------------

/// A scenario that moves the oracle is followed: `make price` owns the
/// venue's market at a number and the pool is traded there — down as well as
/// up, selling the asset in.
#[tokio::test]
async fn a_scenario_that_moves_the_oracle_is_followed() {
    let world = World::new("61.932", "61.932");
    let shock = PriceOverride {
        mark: d("55.7388"),
        oracle: d("55.7388"),
    };
    world.feed.own_price("HYPE", shock).expect("the scenario owns HYPE");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    assert_eq!(world.chain.state().swaps[0].1, WHYPE, "the asset is sold in");
    assert!(at_reference(world.whype_gap("55.7388").await));
    // An owned price is the scenario's present: an hour on, with the live
    // plane long silent, it is still the reference.
    let later = NOW + 3_600_000;
    world.chain.push(WHYPE_POOL, whype_at("57.0"));
    world.arbitrageur.pass(later).await;
    assert!(at_reference(world.whype_gap("55.7388").await));
    // Handed back (`make price-reset`), the live oracle is the reference.
    world.feed.clear_price("HYPE").expect("handed back");
    world.hype_oracle("61.5", later);
    world.arbitrageur.pass(later).await;
    assert!(at_reference(world.whype_gap("61.5").await));
}

/// The controlled-test posture is followed exactly like the owned one: a
/// market-mode `make price` moves the pool with the venue.
#[tokio::test]
async fn a_market_mode_scenario_is_followed_like_an_owned_one() {
    let world = World::new("61.932", "61.932");
    let hold = Hold {
        posture: Posture::Market,
        scope: Scope::Asset,
        since_ms: NOW,
        reason: "make price ASSET=WHYPE PCT=-10 MODE=market".into(),
        book: false,
    };
    let shock = PriceOverride {
        mark: d("55.7388"),
        oracle: d("55.7388"),
    };
    world.feed.hold_price("HYPE", shock, hold).expect("held");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    assert!(at_reference(world.whype_gap("55.7388").await));
}

/// A basis move (`make basis`) holds the venue's perp alone: the pool is not
/// traded toward it and keeps following the live market underneath, so the
/// perp opens a basis against the pool and the chain feed.
#[tokio::test]
async fn a_perp_only_basis_move_leaves_the_pool_on_the_live_market() {
    let world = World::new("61.932", "61.932");
    let hold = Hold {
        posture: Posture::Market,
        scope: Scope::Perp,
        since_ms: NOW,
        reason: "make basis ASSET=WHYPE BP=+80 MODE=market".into(),
        book: false,
    };
    let widened = PriceOverride {
        mark: d("62.427456"),
        oracle: d("62.427456"),
    };
    world.feed.hold_price("HYPE", widened, hold).expect("held");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0, "the pool is not traded toward the perp");
    assert!(at_reference(world.whype_gap("61.932").await));
    // The live market keeps being the pool's reference while the perp is held.
    world.hype_oracle("61.0", NOW + 2_000);
    world.arbitrageur.pass(NOW + 2_000).await;
    assert!(at_reference(world.whype_gap("61.0").await));
}

/// A swap that moves the pool away from the venue — a liquidation's sale —
/// is traded back, so the next sale starts from the oracle's price.
#[tokio::test]
async fn a_liquidations_sale_is_traded_back() {
    let world = World::new("61.932", "61.932");
    world.chain.push(WHYPE_POOL, whype_at("60.70"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    assert!(at_reference(world.whype_gap("61.932").await));
}

/// A scenario that dislocates the pool holds it: the scenario's own step
/// puts the pool 5 % under the venue, and the passes leave it there until
/// the hold's expiry — then trade it back.
#[tokio::test]
async fn a_held_pool_keeps_its_dislocation_until_the_hold_expires() {
    let world = World::new("61.932", "61.932");
    let hold = world
        .arbitrageur
        .hold("WHYPE", 600, "thin-pool drill", NOW)
        .expect("held");
    assert_eq!((hold.until_ms, hold.seconds_left), (NOW + 600_000, 600));
    let moved = world
        .arbitrageur
        .step("WHYPE", Some(d("58.8354")), NOW)
        .await
        .expect("the scenario's own step moves a held pool");
    assert!(moved.swapped);
    // The venue keeps speaking throughout: the hold is what stops the trade.
    for elapsed in [0, 2_000, 599_999, 300_000] {
        world.hype_oracle("61.932", NOW + elapsed);
        world.arbitrageur.pass(NOW + elapsed).await;
        assert_eq!(world.chain.swaps(), 1, "held at +{elapsed} ms");
    }
    let midway = world.state_of("WHYPE", NOW + 300_000).await;
    assert_eq!(midway.state, "held");
    let served = midway.hold.expect("the hold is served");
    assert_eq!((served.seconds_left, served.reason.as_str()), (300, "thin-pool drill"));
    assert_eq!(midway.gap, Some(d("-0.05")));
    // The other pool is not held.
    assert_eq!(world.state_of("USDT", NOW).await.state, "inside");
    world.hype_oracle("61.932", NOW + 600_000);
    world.arbitrageur.pass(NOW + 600_000).await;
    assert_eq!(world.chain.swaps(), 2, "the hold expired");
    assert!(at_reference(world.whype_gap("61.932").await));
    assert_eq!(world.state_of("WHYPE", NOW + 600_000).await.state, "inside");
}

#[tokio::test]
async fn a_release_ends_a_hold_at_once() {
    let world = World::new("60.70", "61.932");
    world.arbitrageur.hold(&WHYPE_POOL.to_string(), 600, "drill", NOW).expect("held by address");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    assert!(world.arbitrageur.release("WHYPE").expect("known"));
    assert!(!world.arbitrageur.release("WHYPE").expect("known"), "nothing left to release");
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
}

#[tokio::test]
async fn a_hold_needs_an_expiry_and_a_declared_pool() {
    let world = World::new("61.932", "61.932");
    assert!(world.arbitrageur.hold("WHYPE", 0, "forever", NOW).is_err());
    assert!(world.arbitrageur.hold("WBTC", 60, "no such pool", NOW).is_err());
    assert!(world.arbitrageur.step("WBTC", None, NOW).await.is_err());
}

/// A venue nobody is hearing is no reference: a stalled plane's last oracle
/// ages out of the staleness window and the pool is not traded against it.
#[tokio::test]
async fn a_silent_venue_is_no_reference() {
    let world = World::new("60.70", "61.932");
    let stale = NOW + MarketFeed::MAX_STALE_MS + 1;
    world.arbitrageur.pass(stale).await;
    assert_eq!(world.chain.swaps(), 0);
    let status = world.state_of("WHYPE", stale).await;
    assert_eq!(status.state, "silent");
    assert!(status.said.expect("said once").contains("no live price for HYPE"));
    assert!(matches!(
        world.arbitrageur.step("WHYPE", None, stale).await,
        Err(Error::Arbitrage(fault)) if matches!(*fault, Fault::NoReference { .. })
    ));
    // The venue speaks again: the pool is kept again and the note is gone.
    world.hype_oracle("61.932", stale);
    world.arbitrageur.pass(stale).await;
    assert_eq!(world.chain.swaps(), 1);
    assert_eq!(world.state_of("WHYPE", stale).await.said, None);
}

/// `arbitrage = false`: the passes leave the pool to drift, and the scenario
/// verb's step still moves it — through the same sender.
#[tokio::test]
async fn a_pool_that_is_not_kept_drifts_and_the_scenario_step_still_moves_it() {
    let world = World::with_table(&table(false, &FULL_STOCK), "60.70", "61.932");
    assert_eq!(world.arbitrageur.kept(), vec!["USDT@@166".to_string()]);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    assert_eq!(world.state_of("WHYPE", NOW).await.state, "off");
    let moved = world.arbitrageur.step("WHYPE", None, NOW).await.expect("the step");
    assert!(moved.swapped);
    assert!(at_reference(world.whype_gap("61.932").await));
}

/// The scenario's step lands on the exact word a price maps to, and a second
/// step to the same price sends nothing.
#[tokio::test]
async fn a_step_to_a_price_is_exact_and_sends_nothing_twice() {
    let world = World::new("61.932", "61.932");
    let first = world.arbitrageur.step("WHYPE", Some(d("52")), NOW).await.expect("moved");
    assert!(first.swapped);
    assert_eq!(world.chain.sqrt_price(WHYPE_POOL).await.expect("slot0"), whype_at("52"));
    let again = world.arbitrageur.step("WHYPE", Some(d("52")), NOW).await.expect("a no-op");
    assert!(!again.swapped);
    assert_eq!(world.chain.swaps(), 1);
}

// ---- inventory ------------------------------------------------------------

/// Short of a move's input, the account is refilled to the declared stock —
/// once, by the faucet — and the swap goes through.
#[tokio::test]
async fn inventory_short_of_a_move_is_refilled_to_the_declared_stock() {
    let world = World::new("61.210960", "61.9995");
    world.chain.give(USDC, 100, 6);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 1);
    let million_usdc = U256::from(1_000_000_000_000u64);
    assert_eq!(world.chain.state().refills, vec![(USDC, million_usdc)]);
    // The stock now funds the next move without the faucet.
    world.chain.push(WHYPE_POOL, whype_at("61.21"));
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 2);
    assert_eq!(world.chain.state().refills.len(), 1);
}

/// A move that needs more than the declared stock is a loud fault naming the
/// amount: nothing is minted, nothing is sent, and the status carries it.
#[tokio::test]
async fn a_move_the_declared_stock_cannot_fund_is_refused_with_the_amount_needed() {
    let small = [(USDC, 1_000), (WHYPE, 16_000), (USDT0, 1_000_000)];
    let world = World::with_table(&table(true, &small), "61.210960", "61.9995");
    world.chain.give(USDC, 250, 6);
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0, "nothing is sent");
    assert!(world.chain.state().refills.is_empty(), "nothing is minted");
    let said = world.state_of("WHYPE", NOW).await.said.expect("the fault stands");
    assert!(said.starts_with("insufficient inventory"), "{said}");
    assert!(said.contains("the arbitrageur holds 250 and the token's declared stock is 1000"), "{said}");
    // The amount the move needed, to the token's last unit.
    let needed = FakeChain::need(&world.chain.state().pools[&WHYPE_POOL], whype_at("61.9995"));
    assert!(said.contains(&format!("needs {} of token {USDC}", report::whole(needed, 6))), "{said}");
    // The scenario's step is refused the same way, as a typed fault.
    let refused = world.arbitrageur.step("WHYPE", None, NOW).await;
    assert!(matches!(refused, Err(Error::Arbitrage(fault)) if matches!(*fault, Fault::Inventory { .. })));
}

#[tokio::test]
async fn a_faucet_that_does_not_deal_is_a_fault_and_nothing_is_sent() {
    let world = World::new("61.210960", "61.9995");
    world.chain.give(USDC, 0, 6);
    world.chain.state().faucet_down = true;
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    let said = world.state_of("WHYPE", NOW).await.said.expect("the fault stands");
    assert!(said.contains("the engine's faucet could not set"), "{said}");
}

/// The pool moves away between the quote and the swap, and the account held
/// only what the quote asked for: the swap spends all of it, ends short, and
/// says so with what it spent.
#[tokio::test]
async fn a_swap_that_spends_everything_and_falls_short_is_a_fault() {
    let world = World::new("61.210960", "61.9995");
    let quoted = FakeChain::need(&world.chain.state().pools[&WHYPE_POOL], whype_at("61.9995"));
    world.chain.state().balances.insert(USDC, quoted);
    world.chain.state().after_quote = Some(whype_at("60.0"));
    let refused = world.arbitrageur.step("WHYPE", None, NOW).await;
    let Err(Error::Arbitrage(fault)) = refused else {
        panic!("expected a fault, got {refused:?}");
    };
    assert!(matches!(*fault, Fault::StoppedShort { .. }), "{fault}");
    let spent = report::whole(quoted, 6);
    assert!(fault.to_string().contains(&format!("spent all {spent} of token {USDC}")), "{fault}");
    assert!(world.whype_price().await < d("61.9995"));
}

// ---- the pool and the table ------------------------------------------------

#[tokio::test]
async fn a_pool_with_no_liquidity_to_the_price_is_a_fault_and_nothing_is_sent() {
    let world = World::new("61.932", "61.932");
    world.chain.state().pools.get_mut(&WHYPE_POOL).expect("the pool").floor = Some(whype_at("50"));
    let refused = world.arbitrageur.step("WHYPE", Some(d("40")), NOW).await;
    let Err(Error::Arbitrage(fault)) = refused else {
        panic!("expected a fault, got {refused:?}");
    };
    assert!(fault.to_string().contains("has no liquidity to 40: a swap stops at 50"), "{fault}");
    assert_eq!(world.chain.swaps(), 0);
}

#[tokio::test]
async fn a_row_the_chain_contradicts_is_a_fault_not_a_guess() {
    // token_999 is not one of the pool's tokens.
    let world = World::new("61.932", "61.932");
    world.chain.state().pools.get_mut(&WHYPE_POOL).expect("the pool").facts.token0 = USDT0;
    world.arbitrageur.pass(NOW).await;
    assert_eq!(world.chain.swaps(), 0);
    let status = world.arbitrageur.status(NOW).await;
    assert!(status.fault.expect("the table fault").contains("is neither token of pool"));
    assert!(status.pools.iter().all(|pool| pool.state == "unread"));

    // A token a pool trades has no stock row.
    let unstocked = [(USDC, 1_000_000), (WHYPE, 16_000)];
    let world = World::with_table(&table(true, &unstocked), "61.932", "61.932");
    let status = world.arbitrageur.status(NOW).await;
    let fault = status.fault.expect("the table fault");
    assert!(fault.contains(&format!("USDT's pool trades token {USDT0}, which has no")), "{fault}");
}

/// The status document's shape: what `make substrate-attest` reads by name.
#[tokio::test]
async fn the_status_document_names_the_pools_the_holds_and_the_inventory() {
    let world = World::new("61.210960", "61.9995");
    world.arbitrageur.hold("USDT", 120, "depeg drill", NOW).expect("held");
    let doc = serde_json::to_value(world.arbitrageur.status(NOW).await).expect("json");
    assert_eq!(doc["account"], "0x00000000000000000000000000000000005ce0a1");
    assert_eq!(doc["interval_ms"], 2000);
    let whype = &doc["pools"][1];
    assert_eq!(whype["asset"], "WHYPE");
    assert_eq!(whype["pool"], serde_json::json!(WHYPE_POOL));
    assert_eq!(whype["reference_market"], "HYPE");
    assert_eq!(whype["arbitrage"], true);
    assert_eq!(whype["state"], "outside");
    assert_eq!(whype["fee_pips"], 3000);
    assert_eq!(whype["price"], "61.21096");
    assert_eq!(whype["reference"], "61.9995");
    assert_eq!(whype["gap"], "-0.01271849");
    let usdt = &doc["pools"][0];
    assert_eq!(usdt["state"], "held");
    assert_eq!(usdt["hold"]["seconds_left"], 120);
    assert_eq!(usdt["hold"]["reason"], "depeg drill");
    assert_eq!(doc["inventory"][0]["balance"], "1000000");
    assert_eq!(doc["inventory"][0]["stock"], "1000000");
}

/// A deployment without the table has no pool routes to answer.
#[tokio::test]
async fn a_simulator_without_the_table_refuses_the_pool_routes() {
    let state = Arc::new(
        crate::api::ApiState::new(
            venue("61.932", "0.998975"),
            Arc::new(crate::sim::Sim::memory()),
            crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).expect("a client"),
            None,
            None,
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .expect("the state"),
    );
    let refused = crate::api::arbitrage::status(axum::extract::State(state)).await;
    assert!(matches!(refused, Err(Error::NotConfigured { .. })));
}
