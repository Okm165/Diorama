//! The account plane's model: accounts, positions, and the pure math that
//! turns them into the venue's served shapes.
//!
//! The internal truth is the *inputs* — the perp wallet's raw USDC balance,
//! positions with entry prices, spot balances — and every served figure is
//! computed from them against the live marks, so the identity the consumer gates on
//! (`accountValue == totalRawUsd + Σ signed(positionValue)`) holds by
//! construction:
//!
//! ```text
//! totalRawUsd   = balance − Σ szi·entryPx
//! accountValue  = balance + Σ szi·(mark − entryPx) = totalRawUsd + Σ szi·mark
//! ```
//!
//! (verified exact on the live sample, `wire::tests::live_sample_identity_holds`).
use super::ledger::{shared, FillEffect, UserFill, UserFunding};
use super::seed::AccountSeed;
use crate::error::{Error, Result};
use crate::feed::dex::dex_of_coin;
use crate::feed::{MarketFeed, Prices};
use crate::wire::{
    decimal_nano, AssetCtx, AssetPosition, ClearinghouseState, CumFunding, Leverage, LeverageType,
    MarginSummary, Position as WirePosition, PositionKind, SpotBalance, UserAbstraction,
};
use alloy_primitives::Address;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The margin mode's wire string (the venue's own vocabulary): one spelling.
pub(crate) const ISOLATED_MARGIN: &str = "isolated margin";

/// The checked-money contexts, one spelling each (they name the field in every
/// overflow/zero-division fault).
pub(crate) const COST_BASIS: &str = "cost basis";
pub(crate) const FILL_NOTIONAL: &str = "fill notional";

/// One recorded API wallet (the agent identity the account's owner registers).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct AgentWallet {
    pub wallet: Address,
    pub name: String,
}

/// One dex's clearinghouse ledger of an account: the raw collateral balance
/// (before cost basis; USDC on the default dex, the dex's own collateral
/// token on a builder dex) and the sim clock (ms) its funding was last
/// accrued to. The real venue keeps one such clearinghouse per (user, dex).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct DexLedger {
    #[serde(default)]
    pub balance: Decimal,
    /// The sim clock (ms) funding was last accrued to (0 = never).
    #[serde(default)]
    pub funded_at_ms: u64,
}

/// One simulated account (persisted). The fields are the *inputs*; the wire
/// shape is derived per read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct Account {
    /// The perp clearinghouses, one per dex (`""` = the default dex). Cross
    /// margin of different dexes never shares: each ledger funds only its own
    /// dex's positions.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub perps: BTreeMap<String, DexLedger>,
    /// The single USDC balance a state file written before the per-dex
    /// ledgers carries. Read on load and folded into `perps[""]` by
    /// [`Account::migrate_legacy`]; never written back.
    #[serde(default, rename = "perp_balance", skip_serializing)]
    pub(crate) legacy_perp_balance: Option<Decimal>,
    /// The single funding stamp of the same older files (see above).
    #[serde(default, rename = "funded_at_ms", skip_serializing)]
    pub(crate) legacy_funded_at_ms: Option<u64>,
    #[serde(default)]
    pub positions: BTreeMap<String, Position>,
    /// Spot balances by token index (USDC = 0).
    #[serde(default)]
    pub spot: BTreeMap<u32, SpotEntry>,
    #[serde(default = "default_mode")]
    pub mode: UserAbstraction,
    /// The fills this account made, oldest first, bounded (`userFills`).
    /// History only: no account figure reads it.
    #[serde(
        default,
        skip_serializing_if = "shared::is_empty",
        serialize_with = "shared::serialize",
        deserialize_with = "shared::deserialize"
    )]
    pub fills: std::sync::Arc<std::collections::VecDeque<UserFill>>,
    /// The funding payments this account made, oldest first, bounded
    /// (`userFunding`). History only.
    #[serde(
        default,
        skip_serializing_if = "shared::is_empty",
        serialize_with = "shared::serialize",
        deserialize_with = "shared::deserialize"
    )]
    pub fundings: std::sync::Arc<std::collections::VecDeque<UserFunding>>,
    /// API wallets the CoreWriter registered for this account.
    #[serde(default)]
    pub agents: Vec<AgentWallet>,
    /// The builder fees this account approved (CoreWriter action 12 /
    /// `approveBuilderFee`): builder address to the approved maximum fee rate,
    /// in tenths of a basis point. A later approval for the same builder
    /// overwrites; an approval of 0 revokes (the entry is removed). A plain
    /// map, not an `Arc`: an account approves a handful of builders, so the
    /// clone every read takes is a few entries (unlike the ledgers below).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub builder_approvals: BTreeMap<Address, u64>,
    /// The UTC day (epoch days) of the last scheduled-cancel fire, and the
    /// day's count — the venue caps triggers at 10 per day, reset at 00:00
    /// UTC (docs).
    #[serde(default)]
    pub schedule_fire_day: u64,
    #[serde(default)]
    pub schedule_fires: u32,
    /// The per-coin leverage setting (`updateLeverage`): applied to a
    /// position when it opens, and to an open position immediately — the
    /// venue's own behavior (the setting outlives the position).
    #[serde(default)]
    pub leverage_settings: BTreeMap<String, LeverageSetting>,
    /// The control fixture: the merged `/control/state` patch, when the
    /// harness has set one. The control surface serves it (what the scenario
    /// set is what it reads back — the consumer's `resolved_equity` assertions);
    /// `/info` never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<AccountSeed>,
}

fn default_mode() -> UserAbstraction {
    UserAbstraction::Default
}

/// Credit (negative: debit) one dex's ledger in the ledger map itself, so a
/// caller holding a borrow of the account's positions can still settle cash
/// (a disjoint-field borrow, which a method on the whole account is not).
pub(crate) fn credit_ledger(
    perps: &mut BTreeMap<String, DexLedger>,
    dex: &str,
    amount: Decimal,
    what: &'static str,
) -> Result<Decimal> {
    let ledger = perps.entry(dex.to_string()).or_default();
    ledger.balance = add(ledger.balance, amount, what)?;
    Ok(ledger.balance)
}

/// The ledger map of a default-dex-only account (the tests' shorthand).
#[cfg(test)]
pub(crate) fn default_perps(balance: Decimal, funded_at_ms: u64) -> BTreeMap<String, DexLedger> {
    BTreeMap::from([(
        String::new(),
        DexLedger {
            balance,
            funded_at_ms,
        },
    )])
}

impl Account {
    /// Fold the legacy single balance and funding stamp (a state file written
    /// before the per-dex ledgers) into the default dex's ledger. Idempotent:
    /// the legacy fields are consumed, and a ledger the file already carries
    /// wins over them.
    pub(crate) fn migrate_legacy(&mut self) {
        let balance = self.legacy_perp_balance.take();
        let stamp = self.legacy_funded_at_ms.take();
        if balance.is_none() && stamp.is_none() {
            return;
        }
        if self.perps.contains_key("") {
            return;
        }
        self.perps.insert(
            String::new(),
            DexLedger {
                balance: balance.unwrap_or_default(),
                funded_at_ms: stamp.unwrap_or_default(),
            },
        );
    }

    /// Fold the agent list a wallet-dedup era wrote into the name-binding
    /// shape: **the last row per name wins** (the rows were appended in
    /// approval order, so the last is the newest binding — a revocation's
    /// `DEAD_ADDRESS` row supersedes the agent it retired). The superseded
    /// rows kept a revoked key authenticating after the full liquidation
    /// waterfall (measured 2026-11-23).
    pub(crate) fn normalize_agent_bindings(&mut self) {
        if self.agents.len() < 2 {
            return;
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut kept: Vec<AgentWallet> = Vec::with_capacity(self.agents.len());
        for wallet in self.agents.drain(..).rev() {
            if seen.insert(wallet.name.clone()) {
                kept.push(wallet);
            }
        }
        kept.reverse();
        self.agents = kept;
    }

    /// The dex's raw collateral balance (zero for a dex the account never
    /// funded).
    pub(crate) fn perp_balance(&self, dex: &str) -> Decimal {
        self.perps.get(dex).map_or(Decimal::ZERO, |l| l.balance)
    }

    /// The dex's ledger, created empty on first touch.
    pub(crate) fn ledger_mut(&mut self, dex: &str) -> &mut DexLedger {
        self.perps.entry(dex.to_string()).or_default()
    }

    /// The dex's balance for mutation (the ledger is created on first touch).
    pub(crate) fn perp_balance_mut(&mut self, dex: &str) -> &mut Decimal {
        &mut self.ledger_mut(dex).balance
    }

    /// The sim clock (ms) the dex's funding was last accrued to (0 = never).
    pub(crate) fn funded_at_ms(&self, dex: &str) -> u64 {
        self.perps.get(dex).map_or(0, |l| l.funded_at_ms)
    }

    /// Credit (or, negative, debit) the dex's balance, naming the context in
    /// an overflow; the new balance is returned.
    pub(crate) fn credit_perp(
        &mut self,
        dex: &str,
        amount: Decimal,
        what: &'static str,
    ) -> Result<Decimal> {
        credit_ledger(&mut self.perps, dex, amount, what)
    }

    /// The unified account's **one balance per collateral token** (docs, account
    /// abstraction modes: "single balance for each asset. This balance
    /// collateralizes all cross margin positions in that asset and is unified
    /// with spot balance in that asset"; the info endpoint: the spot
    /// clearinghouse state "is the source of truth for trading account balance
    /// across spot and perps"). Every dex's cash moves into the spot balance of
    /// the token the dex margins against, in both directions: a surplus is
    /// credited, a deficit is debited.
    ///
    /// Measured on the live venue's testnet at the mode switch (2026-11-18):
    /// perp-class USDC and a USDC HIP-3 dex's balance both merge into spot,
    /// nothing is lost, and open positions and resting orders stay untouched
    /// (their margin then reads as spot `hold`); a ledger whose collateral token
    /// is not USDC follows the same rule (12.99818 USDH on the `flxn` dex became
    /// 12.99818 USDH on spot, nothing converted to USDC). Measured on mainnet
    /// after trading (2026-11-26, a flat unified account whose last 2,000 fills
    /// carry 1,959 perp closes and +2,396,264 of closed pnl): the perp summary
    /// reads `accountValue 0.0`, `totalRawUsd 0.0` and
    /// `tokenToAvailableAfterMaintenance` equals the spot `total` — realized
    /// pnl, fees and funding settle in the spot balance and nothing stays in a
    /// perp class.
    ///
    /// The dex's cash is `ledger + isolated margin` ([`dex_margin`]): an
    /// isolated open parks its margin on the position, and it is still inside
    /// the spot `total` (the docs' ratio: `available = spotTotal −
    /// isolatedMargin`), so an isolated leg leaves the ledger at minus its
    /// margin and moves nothing.
    ///
    /// A deficit is paid from what the spot balance holds beyond its resting
    /// orders' reserve; the part it cannot pay stays a negative ledger — the
    /// account is under water, and that is the waterfall's to resolve, never a
    /// negative spot balance. A dex whose token the registry cannot name is left
    /// alone. Returns whether anything moved.
    pub(crate) fn fold_ledgers_into_spot(&mut self, feed: &MarketFeed) -> Result<bool> {
        let mut any = false;
        let dexs: Vec<String> = self.perps.keys().cloned().collect();
        for dex in dexs {
            let token = feed.collateral_token_of(&dex);
            let Some(coin) = feed.token_name(token) else {
                continue;
            };
            let (_, isolated) = dex_margin(self, &dex)?;
            let cash = add(self.perp_balance(&dex), isolated, "unified dex cash")?;
            let moved = if cash.is_sign_negative() {
                -(-cash).min(self.spot_beyond_reserve(token))
            } else {
                cash
            };
            if moved.is_zero() {
                continue;
            }
            credit_entry(
                self,
                crate::sim::TokenRef {
                    index: token,
                    coin: &coin,
                },
                moved,
                "unified balance: perp ledger into spot",
            )?;
            let ledger = self.perp_balance_mut(&dex);
            *ledger = sub(*ledger, moved, "unified balance: perp ledger into spot")?;
            any = true;
        }
        Ok(self.collateral_balance_to_wei(feed) || any)
    }

    /// A unified account's collateral balance is an amount of the token: a
    /// whole number of its wei (`weiDecimals`, 8 for USDC). The ledgers' own
    /// arithmetic is exact decimals — a fee is `notional × rate`, a funding
    /// payment `size × oracle × rate` — and once those settle into the spot
    /// balance the total carried digits no token amount has. The balance keeps
    /// the whole wei, rounded down as the spot-balance precompile already reads
    /// it; the fraction of a wei is not an amount the venue's ledger holds.
    ///
    /// Measured 2026-11-26, a flat unified account after an enforcement recall:
    /// the stored total was `0.0000004174697557321225879681`, served as `total
    /// 0.000000417` (the wire's nine digits) beside
    /// `tokenToAvailableAfterMaintenance 0.0000004174697557321225879681`, and as
    /// 41 wei by the precompile — three figures for one balance, and a consumer
    /// that holds the venue to `available + maintenance == balance` refused the
    /// read. The live venue (2026-11-26, three unified accounts with open
    /// positions): `total 1004.29863968`, maintenance `17.287138`, available
    /// `987.01150168` — the balance and the available figure both at the
    /// token's eight digits, the identity exact.
    ///
    /// A resting order's reserve is never cut into, and a token the registry
    /// does not describe is left as it is. Returns whether a balance changed.
    fn collateral_balance_to_wei(&mut self, feed: &MarketFeed) -> bool {
        let mut tokens: Vec<u32> = feed
            .dex_collateral_tokens()
            .into_iter()
            .map(|(_, token)| token)
            .collect();
        tokens.push(COLLATERAL_TOKEN);
        let mut any = false;
        for token in tokens {
            let (Some(decimals), Some(entry)) =
                (feed.wei_decimals_of(token), self.spot.get_mut(&token))
            else {
                continue;
            };
            let whole = entry
                .total
                .round_dp_with_strategy(decimals, RoundingStrategy::ToNegativeInfinity);
            if whole != entry.total && whole >= entry.hold {
                entry.total = whole;
                any = true;
            }
        }
        any
    }

    /// What the spot balance of `token` holds beyond its resting orders'
    /// reserve (never negative): the most a perp deficit can take from it.
    fn spot_beyond_reserve(&self, token: u32) -> Decimal {
        self.spot.get(&token).map_or(Decimal::ZERO, |entry| {
            (entry.total - entry.hold.max(Decimal::ZERO)).max(Decimal::ZERO)
        })
    }

    /// Keep a unified account at its one balance after a settlement (a fill's
    /// realized pnl and fees, a funding payment, a margin release): the merge
    /// the mode switch runs ([`Self::fold_ledgers_into_spot`]). A standard
    /// account's ledgers are its balances and stay where they are. Returns
    /// whether anything moved.
    pub(crate) fn settle_unified(&mut self, feed: &MarketFeed) -> Result<bool> {
        if self.mode != UserAbstraction::UnifiedAccount {
            return Ok(false);
        }
        self.fold_ledgers_into_spot(feed)
    }

    /// The dexes the account holds a non-flat position in, sorted (`""`
    /// first). The waterfall walks these: a balance alone carries no risk.
    pub(crate) fn position_dexs(&self) -> Vec<String> {
        let dexs: std::collections::BTreeSet<&str> = self
            .positions
            .iter()
            .filter(|(_, p)| !p.szi.is_zero())
            .map(|(coin, _)| dex_of_coin(coin))
            .collect();
        dexs.into_iter().map(str::to_string).collect()
    }

    /// The dexes the account has a clearinghouse in: one with a ledger (it was
    /// funded or traded) or a position. Sorted, `""` first.
    pub(crate) fn dexs_with_activity(&self) -> Vec<String> {
        let mut dexs: std::collections::BTreeSet<String> = self.perps.keys().cloned().collect();
        dexs.extend(
            self.positions
                .keys()
                .map(|coin| dex_of_coin(coin).to_string()),
        );
        dexs.into_iter().collect()
    }
}

/// One `updateLeverage` setting (the venue stores cross/isolated + value; it
/// outlives the position, exactly as the venue's does).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeverageSetting {
    /// The margin mode (the wire's `isCross`, named; the aliases and the
    /// tolerant `LeverageType` deserializer migrate pre-enum state files).
    #[serde(alias = "isCross", alias = "is_cross")]
    pub mode: crate::wire::LeverageType,
    pub leverage: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Position {
    /// Signed size (negative = short).
    pub szi: Decimal,
    /// Size-weighted entry price.
    pub entry_px: Decimal,
    pub leverage: LeverageType,
    pub leverage_value: u32,
    /// The initial margin held (seeded; the matching lane maintains it).
    pub margin_used: Decimal,
    /// The isolated margin the account moved onto this position
    /// (`updateIsolatedMargin`; the docs' `leverage.rawUsd`). When set, it is
    /// the position's margin — the derived cross figure does not apply.
    #[serde(default)]
    pub isolated_margin: Decimal,
    /// Cumulative funding, sign = balance delta (negative = paid).
    #[serde(default)]
    pub funding_all_time: Decimal,
    #[serde(default)]
    pub funding_since_open: Decimal,
    #[serde(default)]
    pub funding_since_change: Decimal,
}

impl Position {
    /// The wire `positionValue`: unsigned, |szi|·mark.
    pub fn position_value(&self, mark: Decimal) -> Result<Decimal> {
        mul(self.szi.abs(), mark, "position value")
    }

    /// Unrealized PnL at the mark: szi·(mark − entry).
    pub fn unrealized_pnl(&self, mark: Decimal) -> Result<Decimal> {
        mul(
            self.szi,
            sub(mark, self.entry_px, "mark − entry")?,
            "unrealized PnL",
        )
    }

    /// The cost basis: szi·entry.
    pub fn cost_basis(&self) -> Result<Decimal> {
        mul(self.szi, self.entry_px, COST_BASIS)
    }

    /// The position's direction (a flat size reads as long — the callers
    /// guard the flat case).
    pub(crate) fn direction(&self) -> Direction {
        if self.szi.is_sign_negative() {
            Direction::Short
        } else {
            Direction::Long
        }
    }
}

/// Which way a position is on (the ADL ranking's opposite-side test, the
/// vault's same-side take).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Long,
    Short,
}

impl Direction {
    /// The side the position was entered on (a long bought; the closes flip).
    pub(crate) fn entry_side(self) -> crate::sim::order::Side {
        match self {
            Direction::Long => crate::sim::order::Side::Buy,
            Direction::Short => crate::sim::order::Side::Sell,
        }
    }
}

/// Checked money arithmetic: rust_decimal panics on overflow (and on
/// division by zero), and a panic under the state lock poisons the account
/// plane for the process's life. Every step an input can reach goes through
/// these.
pub fn add(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_add(b)
        .ok_or(crate::error::Error::Overflow { what })
}

pub fn sub(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_sub(b)
        .ok_or(crate::error::Error::Overflow { what })
}

pub(crate) fn mul(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_mul(b)
        .ok_or(crate::error::Error::Overflow { what })
}

/// Checked division: `Decimal`'s `/` panics on a zero divisor, so the
/// divisor is named when it refuses.
pub(crate) fn div(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_div(b)
        .ok_or(crate::error::Error::DivideByZero { what })
}

/// `a / b`, or `fallback` when the divisor is zero: the sim's shape for a
/// ratio whose denominator may legitimately be absent (a position with no
/// margin, a notional with no fill, a mark not yet polled). The fallback is
/// the domain's reading of "absent" — the one place a raw `/` is allowed,
/// because the guard is right here.
pub(crate) fn ratio_or(a: Decimal, b: Decimal, fallback: Decimal) -> Decimal {
    if b.is_zero() {
        fallback
    } else {
        a / b
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct SpotEntry {
    pub coin: String,
    pub total: Decimal,
    #[serde(default)]
    pub hold: Decimal,
    #[serde(default)]
    pub entry_ntl: Decimal,
}

/// The account's spot entry for `token`, created zeroed on first touch — the
/// one place the entry's shape is built (the deal, the bridge's credit and
/// the USD class transfer's two directions all go through it).
pub(crate) fn spot_entry<'a>(
    account: &'a mut Account,
    token: crate::sim::TokenRef<'_>,
) -> &'a mut SpotEntry {
    account
        .spot
        .entry(token.index)
        .or_insert_with(|| SpotEntry {
            coin: token.coin.to_string(),
            total: Decimal::ZERO,
            hold: Decimal::ZERO,
            entry_ntl: Decimal::ZERO,
        })
}

/// Credit a spot entry by `amount`, naming the context in the error; the new
/// total is returned (the deal serves it). The spot lane's one credit.
pub(crate) fn credit_entry(
    account: &mut Account,
    token: crate::sim::TokenRef<'_>,
    amount: Decimal,
    what: &'static str,
) -> Result<Decimal> {
    let entry = spot_entry(account, token);
    entry.total = add(entry.total, amount, what)?;
    Ok(entry.total)
}

/// Settle one spot **taker** fill into the account's spot ledger.
///
/// The buyer pays the quote token and receives the base; the seller the
/// reverse. Hyperliquid charges spot fees in the token **received** (the base
/// on a buy, the quote on a sell), so the credited amount is net of the fee
/// while the ledger's `fee` stays the USD figure. `entryNtl` is the base's
/// cost basis: it grows by the buy's notional and shrinks pro rata on a sell.
///
/// Holds belong to the resting lane; an IOC never touches them. A balance the
/// account does not have is refused **before** any write (the caller runs this
/// on the account that will keep the result, and a refusal returns early).
/// The spot fee in the **token the fill delivers**.
///
/// The venue charges spot fees in the received token (HL's own rule), so the wire
/// pair `fee` / `feeToken` must agree in units. A buy receives the base token, so
/// its fee is the quote fee divided by the price; a sell receives the quote token,
/// so the quote fee is already the received amount. The ledger deduction is
/// unchanged — [`settle_spot_fill`]/[`settle_spot_maker`] take the quote value and
/// convert. Recording the quote value under the base token made a spot buy's fee
/// read ~price× too large (measured 2026-11-22: `0.0116354` reported under `UETH`
/// where the account's UETH fell by exactly `0.000007`).
pub(crate) fn spot_fee_in_received(fee_quote: Decimal, px: Decimal, side: super::order::Side) -> Result<Decimal> {
    match side {
        super::order::Side::Buy => div(fee_quote, px, "spot fee in base"),
        super::order::Side::Sell => Ok(fee_quote),
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one money rule in one place: both directions and their balance checks; splitting it hides the debit/credit pairing"
)]
pub(crate) fn settle_spot_fill(
    account: &mut Account,
    base: crate::sim::TokenRef<'_>,
    quote: crate::sim::TokenRef<'_>,
    side: crate::sim::order::Side,
    quantity: Decimal,
    px: Decimal,
    fee_usd: Decimal,
) -> Result<FillEffect> {
    use crate::sim::order::Side;
    if quantity <= Decimal::ZERO {
        return Err(crate::error::Error::bad_request("Order size must be positive."));
    }
    let free = |account: &Account, index: u32| -> Decimal {
        account
            .spot
            .get(&index)
            .map(|entry| entry.total - entry.hold)
            .unwrap_or(Decimal::ZERO)
    };
    let notional = mul(quantity, px, "spot notional")?;
    match side {
        Side::Buy => {
            if free(account, quote.index) < notional {
                return Err(crate::error::Error::bad_request(format!(
                    "Insufficient {} balance to buy {}.",
                    quote.coin, base.coin
                )));
            }
            let received = sub(quantity, div(fee_usd, px, "spot fee in base")?, "spot fee in base")?;
            if received <= Decimal::ZERO {
                return Err(crate::error::Error::bad_request(
                    "The fee consumes the whole spot fill.",
                ));
            }
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = sub(quote_entry.total, notional, "spot quote debit")?;
            let base_entry = spot_entry(account, base);
            base_entry.total = add(base_entry.total, received, "spot base credit")?;
            base_entry.entry_ntl = add(base_entry.entry_ntl, notional, "spot cost basis")?;
        }
        Side::Sell => {
            if free(account, base.index) < quantity {
                return Err(crate::error::Error::bad_request(format!(
                    "Insufficient {} balance to sell.",
                    base.coin
                )));
            }
            let proceeds = sub(notional, fee_usd, "spot fee in quote")?;
            if proceeds < Decimal::ZERO {
                return Err(crate::error::Error::bad_request(
                    "The fee exceeds the spot fill's proceeds.",
                ));
            }
            let base_entry = spot_entry(account, base);
            let old = base_entry.total;
            let new = sub(old, quantity, "spot base debit")?;
            base_entry.entry_ntl = if old > Decimal::ZERO {
                mul(
                    base_entry.entry_ntl,
                    ratio_or(new, old, Decimal::ZERO),
                    "spot cost basis",
                )?
            } else {
                Decimal::ZERO
            };
            base_entry.total = new;
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = add(quote_entry.total, proceeds, "spot quote credit")?;
        }
    }
    Ok(FillEffect {
        start_position: Decimal::ZERO,
        closed_pnl: Decimal::ZERO,
        dir: match side {
            Side::Buy => "Buy",
            Side::Sell => "Sell",
        },
    })
}

/// Reserve `amount` of the token's spot balance for a resting order: the
/// free balance (total − hold) must cover it; the venue's spot `hold` is a
/// reservation on the total, not a second balance.
pub(crate) fn spot_reserve(
    account: &mut Account,
    token: crate::sim::TokenRef<'_>,
    amount: Decimal,
) -> Result<()> {
    if amount <= Decimal::ZERO {
        return Ok(());
    }
    // The ref carries the token's served name: this call creates the entry
    // when the account never held the token, and an empty name would serve
    // `coin: ""` on spotClearinghouseState (measured 2026-11-23).
    let entry = spot_entry(account, token);
    let free = sub(entry.total, entry.hold, "spot free")?;
    if free < amount {
        return Err(crate::error::Error::bad_request(
            "Insufficient spot balance to rest the order.",
        ));
    }
    entry.hold = add(entry.hold, amount, "spot hold")?;
    Ok(())
}

/// Settle one spot **maker** fill against its own hold: the maker's side
/// decides the token flow (a buy maker spends the reserved quote and receives
/// the base net of the maker fee; a sell the reverse), and the hold releases
/// by the filled amount. The fee is charged in the token **received** — the
/// venue's spot rule — so the buy's base arrives net of `fee / px`.
#[allow(
    clippy::too_many_arguments,
    reason = "one money rule in one place: both directions, their hold release and cost basis"
)]
pub(crate) fn settle_spot_maker(
    account: &mut Account,
    side: crate::sim::order::Side,
    hold: Option<crate::sim::order::SpotHold>,
    px: Decimal,
    notional: Decimal,
    quantity: Decimal,
    fee: Decimal,
    base: crate::sim::TokenRef<'_>,
    quote: crate::sim::TokenRef<'_>,
) -> Result<FillEffect> {
    // The refs carry the tokens' served names: a side's credit creates the
    // entry when the account never held the token, and an empty name would
    // serve `coin: ""` on spotClearinghouseState (measured 2026-11-23). The
    // hold's token is one of the pair (a buy reserved quote, a sell base).
    let hold_ref = |hold: &crate::sim::order::SpotHold| {
        if hold.token == quote.index {
            quote
        } else {
            base
        }
    };
    match side {
        crate::sim::order::Side::Buy => {
            if let Some(h) = hold {
                let entry = spot_entry(account, hold_ref(&h));
                entry.hold = sub(entry.hold, notional.min(entry.hold), "spot hold release")?;
            }
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = sub(quote_entry.total, notional, "spot maker quote debit")?;
            let received = sub(quantity, div(fee, px, "spot maker fee in base")?, "spot maker fee")?;
            let base_entry = spot_entry(account, base);
            base_entry.total = add(base_entry.total, received, "spot maker base credit")?;
            base_entry.entry_ntl = add(base_entry.entry_ntl, notional, "spot maker cost basis")?;
        }
        crate::sim::order::Side::Sell => {
            if let Some(h) = hold {
                let entry = spot_entry(account, hold_ref(&h));
                entry.hold = sub(entry.hold, quantity.min(entry.hold), "spot hold release")?;
            }
            let base_entry = spot_entry(account, base);
            let old = base_entry.total;
            let new = sub(old, quantity, "spot maker base debit")?;
            base_entry.entry_ntl = if old > Decimal::ZERO {
                mul(base_entry.entry_ntl, ratio_or(new, old, Decimal::ZERO), "spot maker basis")?
            } else {
                Decimal::ZERO
            };
            base_entry.total = new;
            let proceeds = sub(notional, fee, "spot maker proceeds")?;
            let quote_entry = spot_entry(account, quote);
            quote_entry.total = add(quote_entry.total, proceeds, "spot maker quote credit")?;
        }
    }
    Ok(FillEffect {
        start_position: Decimal::ZERO,
        closed_pnl: Decimal::ZERO,
        dir: match side {
            crate::sim::order::Side::Buy => "Buy",
            crate::sim::order::Side::Sell => "Sell",
        },
    })
}

/// The computed account figures, one pass over the positions.
pub(crate) struct AccountView {
    pub margin_summary: MarginSummary,
    /// The perp wallet's own cash-and-pnl figure, **without** the unified
    /// summary's carried spot hold. The order lane and the waterfall read this
    /// (the figure they have always used); the served `margin_summary` is the
    /// real venue's shape.
    pub(crate) perp_account_value: Decimal,
    /// The cross leg's own cash-and-pnl figure, without the unified carry
    /// (the served `cross_margin_summary` adds the dex's spot-held margin).
    /// The waterfall's cross equity reads this; the spot side supplies the
    /// held collateral there ([`unified_equity`]).
    pub(crate) perp_cross_value: Decimal,
    pub cross_margin_summary: MarginSummary,
    pub cross_maintenance_margin_used: Decimal,
    pub withdrawable: Decimal,
    pub asset_positions: Vec<AssetPosition>,
    /// Per-position facts for the liquidation check (not served): the same
    /// pass that builds the served rows, so the check reuses their marks and
    /// maintenance instead of recomputing them. A missing entry means exactly
    /// "flat row" — the view skips flat rows, and a missing *price* fails the
    /// view outright ([`PositionFacts::of`]). The waterfall reads one entry
    /// per isolated leg (`Sim::check_account`).
    pub(crate) facts: BTreeMap<String, PositionFacts>,
}

/// One position's derived facts: the feed's mark, the unsigned notional
/// (`position_value`) and the maintenance requirement at that mark. Computed
/// once, consumed by both the totals and the served row.
pub(crate) struct PositionFacts {
    pub(crate) mark: Decimal,
    pub(crate) value: Decimal,
    pub(crate) maintenance: Decimal,
}

impl PositionFacts {
    fn of(
        coin: &str,
        p: &Position,
        feed: &MarketFeed,
        meta: Option<&crate::wire::Meta>,
    ) -> Result<Self> {
        let Prices { mark, .. } =
            feed.required_prices(coin)
                .ok_or_else(|| crate::error::Error::NoMarket {
                    coin: coin.to_string(),
                })?;
        let value = p.position_value(mark)?;
        let maintenance = maintenance_margin(coin, value, meta)?;
        Ok(Self {
            mark,
            value,
            maintenance,
        })
    }
}

/// The running totals over the non-flat positions — the account summary's
/// inputs, one accumulator instead of eight locals.
#[derive(Default)]
struct PositionTotals {
    notional: Decimal,
    margin: Decimal,
    signed_value: Decimal,
    cost_basis: Decimal,
    cross_notional: Decimal,
    cross_margin: Decimal,
    cross_maintenance: Decimal,
    isolated_margin: Decimal,
    /// The isolated positions' own equity, `margin + unrealized pnl`: what the
    /// venue serves as an isolated position's `marginUsed` and carves out of
    /// the cross summary (the cross figure is the free cash alone: an isolated
    /// position's pnl is its own).
    isolated_equity: Decimal,
    /// The isolated positions' signed value (`Σ sign(szi)·positionValue`):
    /// the cross summary's raw balance subtracts the margins and adds this
    /// back (measured live).
    isolated_signed: Decimal,
}

impl PositionTotals {
    fn add(&mut self, p: &Position, facts: &PositionFacts) -> Result<()> {
        let signed = match p.direction() {
            Direction::Long => facts.value,
            Direction::Short => -facts.value,
        };
        self.notional = add(self.notional, facts.value, "total notional")?;
        // An isolated position's `marginUsed` is its equity (margin plus
        // unrealized pnl), measured live: `rawUsd + positionValue` of the row.
        let served_margin = match p.leverage {
            LeverageType::Cross => p.margin_used,
            LeverageType::Isolated => add(
                p.margin_used,
                p.unrealized_pnl(facts.mark)?,
                "isolated equity",
            )?,
        };
        self.margin = add(self.margin, served_margin, "total margin")?;
        self.signed_value = add(self.signed_value, signed, "signed value")?;
        self.cost_basis = add(self.cost_basis, p.cost_basis()?, COST_BASIS)?;
        if p.leverage == LeverageType::Cross {
            self.cross_notional = add(self.cross_notional, facts.value, "cross notional")?;
            self.cross_margin = add(self.cross_margin, p.margin_used, "cross margin")?;
            self.cross_maintenance = add(
                self.cross_maintenance,
                facts.maintenance,
                "cross maintenance",
            )?;
        } else {
            self.isolated_margin = add(self.isolated_margin, p.margin_used, ISOLATED_MARGIN)?;
            self.isolated_equity = add(self.isolated_equity, served_margin, ISOLATED_MARGIN)?;
            self.isolated_signed = add(self.isolated_signed, signed, "isolated signed value")?;
        }
        Ok(())
    }
}

/// One served row for a non-flat position.
fn position_row(
    coin: &str,
    p: &Position,
    facts: &PositionFacts,
    meta: Option<&crate::wire::Meta>,
) -> Result<AssetPosition> {
    let u_pnl = p.unrealized_pnl(facts.mark)?;
    // A position with no margin reads ROE 0 (the ratio's absent-denominator
    // fallback; `ratio_or` is where a raw `/` is allowed).
    let roe = ratio_or(u_pnl, p.margin_used, Decimal::ZERO);
    // The cross row's price needs the leg's equity and every other cross
    // position's maintenance, which only the whole walk knows: `view` fills it
    // once the totals are in (`fill_cross_liquidation_px`).
    let liquidation_px = match p.leverage {
        LeverageType::Isolated => isolated_liquidation_px(coin, p, facts, meta)?,
        LeverageType::Cross => None,
    };
    Ok(AssetPosition {
        kind: PositionKind::OneWay,
        position: WirePosition {
            coin: coin.to_string(),
            entry_px: Some(p.entry_px),
            leverage: Leverage {
                kind: p.leverage,
                value: p.leverage_value,
                // The isolated carve-out only: the venue omits it on a cross
                // position.
                // `marginUsed` less the position's signed value: a short's raw
                // balance is positive (it holds the proceeds), measured live.
                raw_usd: (p.leverage == LeverageType::Isolated).then(|| {
                    let signed = match p.direction() {
                        Direction::Long => facts.value,
                        Direction::Short => -facts.value,
                    };
                    p.margin_used + u_pnl - signed
                }),
            },
            liquidation_px,
            margin_used: match p.leverage {
                LeverageType::Cross => p.margin_used,
                LeverageType::Isolated => p.margin_used + u_pnl,
            },
            // The live bound for a tracked coin; for a coin the meta does not
            // carry (a seeded position outside the markets) the position's own
            // leverage — a value we know, never a fabricated bound.
            max_leverage: maintenance_tiers(coin, meta)
                .map(|tiers| tier_at(&tiers, facts.value).max_leverage)
                .unwrap_or(p.leverage_value),
            position_value: facts.value,
            return_on_equity: roe,
            szi: p.szi,
            unrealized_pnl: u_pnl,
            // The venue's wire field is a **cost** accumulator (positive =
            // paid); the sim's internal figure is the balance delta (positive
            // = received). The two must not be conflated: the equity is
            // correct either way, but a consumer that reads `cumFunding` as a
            // cost would invert every funding attribution.
            cum_funding: CumFunding {
                all_time: -p.funding_all_time,
                since_open: -p.funding_since_open,
                since_change: -p.funding_since_change,
            },
        },
    })
}

/// Assemble the account view from the walked totals: the identity holds by
/// construction (`accountValue == totalRawUsd + Σ signed(positionValue)`), and
/// the cross view carves isolated margin out (measured exact on the live
/// sample); with no isolated positions it equals the margin summary.
#[allow(clippy::too_many_arguments)] // one explicit input per part of the view; the caller owns each
fn assemble(
    account: &Account,
    dex: &str,
    totals: &PositionTotals,
    rows: Vec<AssetPosition>,
    facts: BTreeMap<String, PositionFacts>,
    held_on_spot: Decimal,
) -> Result<AccountView> {
    // The venue's `marginSummary` is the **perp sub-ledger's** summary. A
    // unified account's spot collateral is a separate ledger: the committed
    // `clearinghouseState_unified_spot_only.json` carries `accountValue = 0`
    // beside a 2995.67224054 USDC spot balance, and the unified reconciliation
    // is `availableAfterMaintenance + maintenance == the spot balance`, not a
    // term of the perp identity. Adding spot here double-counted it (and left
    // a negative perp balance when the spot was later bridged: the live `cf16`
    // recovery moved 240.510247 spot and the served perp equity went to
    // −240.510247). The perp summary is the perp wallet alone.
    //
    // The venue's totals, measured live (probe, two isolated accounts): the
    // *total* carries the isolated margins as cash — they are the trader's
    // equity, parked on their positions — so
    // `accountValue = totalRawUsd + Σ sign·positionValue` holds with them
    // included; and the cross summary is the total minus the isolated legs'
    // contribution: value minus their margins, raw minus (margin − signed
    // value).
    let cash = account.perp_balance(dex) + totals.isolated_margin;
    let perp_total_raw = cash - totals.cost_basis;
    // The perp wallet's own value: the figure every trigger reads. It keeps the
    // legacy ledger convention (an isolated open debits the ledger by its
    // margin, which `cash` adds back).
    let perp_account_value = perp_total_raw + totals.signed_value;
    // The **served** unified summary carries the spot `hold` as cash. The real
    // venue's perp `accountValue` is `hold + unrealized` for a unified account:
    // the committed capture reads spot `161.455092` with hold/perp
    // `12.955364`, and the `0x75b9` book reads hold `140.678682` with perp
    // `−108.417391`. The consumer's whole is
    // `(spot_total − spot_hold) + perp_account_value`; a summary that omits
    // the hold understates the account by the whole position margin — the live
    // `para:SMH` book measured `41.209924` where the venue equity was
    // `42.4400`, short by its `1.23126` hold.
    //
    // **The hold is every position's margin on the dex, not only the isolated
    // ones.** Measured live (2026-11-22) on a cross position after an account
    // was switched to unified: the cash folded to spot (perp ledger 0), spot
    // `294.76203024` with hold `290.99832`, and the perp summary served
    // `−9.0528` (unrealized only) — so the consumer's whole read `−5.29` for
    // an account whose equity was `285.71`, short by exactly the cross margin.
    // The isolated-only add was the `para:SMH` book's shape and missed this.
    // A cross margin and an isolated margin are both `p.margin_used`, both
    // held on the collateral token (`unified_hold` sums both), so both are
    // carried here; `cash` already re-adds the isolated margin the open
    // debited, and the served add is what the spot `hold` subtracts from the
    // spot side. The add is **served-only**: `perp_account_value` above keeps
    // the order lane and the waterfall exactly where they were.
    let carry = match account.mode {
        UserAbstraction::UnifiedAccount => held_on_spot,
        _ => Decimal::ZERO,
    };
    let served_cash = add(cash, carry, "served spot hold")?;
    let total_raw = served_cash - totals.cost_basis;
    let account_value = total_raw + totals.signed_value;
    let margin_summary = MarginSummary {
        account_value,
        total_ntl_pos: totals.notional,
        total_raw_usd: total_raw,
        total_margin_used: totals.margin,
    };
    let cross_account_value = perp_account_value - totals.isolated_equity;
    let cross_raw = perp_total_raw - totals.isolated_equity + totals.isolated_signed;
    // The served cross summary carries the same hold: the venue's own split
    // is `marginSummary.accountValue == crossMarginSummary.accountValue + Σ
    // isolated marginUsed` (the committed isolated capture: 5182.630929 =
    // 506.558763 + 4676.072166, exact; the cross capture serves the two
    // summaries equal). Carrying the hold into the total alone served a
    // unified isolated book's cross leg at minus its isolated margin
    // (measured 2026-11-24: `0xc86c` cross `−3.608214152` — the open debited
    // a ledger the unified switch had emptied — where the venue keeps the
    // cross leg at its own cash). Served-only, like the total's add:
    // `perp_cross_value` keeps the waterfall and `withdrawable` on the
    // ledger's figure (the spot side already counts the held margin there).
    let cross_margin_summary = MarginSummary {
        account_value: add(cross_account_value, carry, "served cross hold")?,
        total_ntl_pos: totals.cross_notional,
        total_raw_usd: add(cross_raw, carry, "served cross hold")?,
        total_margin_used: totals.cross_margin,
    };
    Ok(AccountView {
        margin_summary,
        perp_account_value,
        perp_cross_value: cross_account_value,
        cross_margin_summary,
        cross_maintenance_margin_used: totals.cross_maintenance,
        withdrawable: withdrawable_of(cross_account_value, totals)?,
        asset_positions: rows,
        facts,
    })
}

/// The docs' transfer rule (margining): "Unrealized pnl can be withdrawn
/// from isolated positions or cross account, but only if the remaining margin
/// is at least 10% of the total notional position value of all open
/// positions. The margin remaining must also meet the initial margin
/// requirement, i.e. `transfer_margin_required = max(initial_margin_required,
/// 0.1 * total_position_value)`" — and "transferring" includes isolated
/// margin transfers. One home for the rule: the served `withdrawable` (the
/// cross summary's scope — isolated margins are the positions' own; the info
/// endpoint's own example pins the flat case) and the isolated removal's
/// floor (`transfer_floor`).
pub(crate) fn transfer_floor_of(notional: Decimal, initial: Decimal) -> Result<Decimal> {
    let ten = mul(notional, Decimal::new(1, 1), "transfer floor")?;
    Ok(initial.max(ten))
}

/// One position's transfer floor at the served mark: the same rule, at the
/// position's granularity (the isolated removal's check).
pub(crate) fn transfer_floor(p: &Position, mark: Decimal) -> Result<Decimal> {
    let notional = mul(p.szi.abs(), mark, "position notional")?;
    let initial = div(
        notional,
        Decimal::from(p.leverage_value.max(1)),
        "initial margin",
    )?;
    transfer_floor_of(notional, initial)
}

fn withdrawable_of(cross_account_value: Decimal, totals: &PositionTotals) -> Result<Decimal> {
    let floor = transfer_floor_of(totals.cross_notional, totals.cross_margin)?;
    Ok(sub(cross_account_value, floor, "withdrawable")?.max(Decimal::ZERO))
}

/// Compute one dex's served figures at the feed's current marks: the dex's
/// own ledger, its positions only, margined against the dex's own meta. The
/// venue keeps one clearinghouse per (user, dex) and cross margin never
/// crosses dexes.
pub(crate) fn view(account: &Account, feed: &MarketFeed, dex: &str) -> Result<AccountView> {
    let meta = feed.meta_of(dex);
    let meta = meta.as_ref();
    let mut totals = PositionTotals::default();
    let mut rows = Vec::with_capacity(account.positions.len());
    let mut by_coin = BTreeMap::new();
    for (coin, p) in &account.positions {
        // Flat rows are dropped from the served state (the consumer's gate): a
        // zero-size position is a closed one, not a row.
        if p.szi.is_zero() || dex_of_coin(coin) != dex {
            continue;
        }
        let facts = PositionFacts::of(coin, p, feed, meta)?;
        totals.add(p, &facts)?;
        rows.push(position_row(coin, p, &facts, meta)?);
        by_coin.insert(coin.clone(), facts);
    }
    // The spot hold the perp summary must carry back: the position margin the
    // venue holds on the dex's collateral token — the part the wallet's own
    // cash does not cover, bounded by the token's balance.
    let held_on_spot = spot_funded_margin(account, feed, feed.collateral_token_of(dex), dex)?;
    let mut v = assemble(account, dex, &totals, rows, by_coin, held_on_spot)?;
    fill_cross_liquidation_px(account, feed, dex, &mut v, meta)?;
    Ok(v)
}

/// Fill the cross rows' `liquidationPx`: the price at which the dex's cross
/// leg falls below its maintenance requirement, every *other* cross position
/// held at the current mark (the venue's own displayed estimate). The equity is
/// the one the waterfall tests ([`unified_equity`]), so the served price and
/// the liquidation trigger are the same figure by construction.
fn fill_cross_liquidation_px(
    account: &Account,
    feed: &MarketFeed,
    dex: &str,
    v: &mut AccountView,
    meta: Option<&crate::wire::Meta>,
) -> Result<()> {
    if !v
        .asset_positions
        .iter()
        .any(|row| row.position.leverage.kind == LeverageType::Cross)
    {
        return Ok(());
    }
    let equity = unified_equity(account, feed, dex, v)?;
    let cross_maintenance = v.cross_maintenance_margin_used;
    for row in &mut v.asset_positions {
        if row.position.leverage.kind != LeverageType::Cross {
            continue;
        }
        let coin = row.position.coin.as_str();
        let (Some(p), Some(facts)) = (account.positions.get(coin), v.facts.get(coin)) else {
            continue;
        };
        let tiers = maintenance_tiers(coin, meta)?;
        let other = sub(
            cross_maintenance,
            facts.maintenance,
            "other cross maintenance",
        )?;
        row.position.liquidation_px = solve_liquidation_px(&LiquidationLeg {
            tiers: &tiers,
            equity,
            other_maintenance: other,
            direction: p.direction(),
            size: p.szi.abs(),
            mark: facts.mark,
        })?;
    }
    Ok(())
}

/// The served `clearinghouseState` of one dex (fresh `time` from the caller's
/// wall clock).
pub(crate) fn clearinghouse(
    account: &Account,
    feed: &MarketFeed,
    dex: &str,
    time_ms: u64,
) -> Result<ClearinghouseState> {
    let v = view(account, feed, dex)?;
    // The account's figures are a simulation when either a mark behind them is
    // scenario-owned **or** the account's balances were written by the control
    // plane. The old derivation read only the marks, so a balance patch on a
    // flat account (5195) and a cash debit on a live one (4a) were served as
    // ordinary market observations. A mode-only setup patch is not a balance
    // write and keeps market provenance.
    let control_owned = account
        .control
        .as_ref()
        .is_some_and(super::seed::AccountSeed::changes_account_state)
        || account
            .positions
            .keys()
            .any(|coin| dex_of_coin(coin) == dex && feed.market_is_owned(coin));
    Ok(ClearinghouseState {
        margin_summary: v.margin_summary,
        cross_margin_summary: v.cross_margin_summary,
        cross_maintenance_margin_used: v.cross_maintenance_margin_used,
        withdrawable: v.withdrawable,
        asset_positions: v.asset_positions,
        time: time_ms,
        control_owned,
    })
}

/// The client's own gate, re-checked at the boundary: the served identity
/// `|accountValue − (totalRawUsd + Σ sign(szi)·positionValue)| ≤ 1e-6`. The
/// construction makes it hold by definition — the counter exists so a
/// regression in the construction is *visible* instead of silently failing
/// The identity gate (the invariant counter).
pub(crate) fn identity_holds(state: &ClearinghouseState) -> bool {
    let mut signed = Decimal::ZERO;
    for asset in &state.asset_positions {
        let value = if asset.position.szi.is_sign_negative() {
            -asset.position.position_value
        } else {
            asset.position.position_value
        };
        match signed.checked_add(value) {
            Some(sum) => signed = sum,
            None => return false,
        }
    }
    let Some(expected) = state.margin_summary.total_raw_usd.checked_add(signed) else {
        return false;
    };
    state
        .margin_summary
        .account_value
        .checked_sub(expected)
        .map(|diff| diff.abs() <= Decimal::new(1, 6))
        .unwrap_or(false)
}

/// The spot `hold` the venue serves for `token`: what a resting spot order
/// holds, plus (unified) the margin the account's positions hold on every dex
/// margining against the token. Measured on the live venue's testnet
/// (2026-11-18): an open position's margin shows as `hold` on the spot balance,
/// so `total - hold` is the free spot figure the margin agents read. Serving
/// only: the stored `hold` stays the resting orders' (the margin is derived
/// from the positions each read, so a seed round trip never stores it).
pub(crate) fn served_hold(
    account: &Account,
    feed: &MarketFeed,
    entry: &SpotEntry,
    token: u32,
) -> Result<Decimal> {
    add(
        entry.hold,
        unified_hold(account, feed, token)?,
        "served spot hold",
    )
}

/// The spot balances as `/info` and the websocket serve them: each row's `hold`
/// is [`served_hold`]. The control plane and the seed read [`spot_balances`],
/// the stored state.
pub(crate) fn served_spot_balances(
    account: &Account,
    feed: &MarketFeed,
) -> Result<Vec<SpotBalance>> {
    let mut rows = spot_balances(account);
    for row in &mut rows {
        if let Some(entry) = account.spot.get(&row.token) {
            row.hold = served_hold(account, feed, entry, row.token)?;
        }
    }
    Ok(rows)
}

/// The stored spot balances (USDC token 0 sorts first, like the venue's).
pub(crate) fn spot_balances(account: &Account) -> Vec<SpotBalance> {
    let mut rows: Vec<SpotBalance> = account
        .spot
        .iter()
        .map(|(token, e)| SpotBalance {
            coin: e.coin.clone(),
            token: *token,
            hold: e.hold,
            total: e.total,
            entry_ntl: e.entry_ntl,
        })
        .collect();
    rows.sort_by_key(|b| b.token);
    rows
}

/// Refuse the abstraction modes the sim cannot serve. Portfolio margin's
/// cross-asset portfolio (docs: "single portfolio unifying all eligible
/// assets, which are currently HYPE, BTC, USDC, USDT"; the portfolio-wide
/// available figure, measured live on two accounts) is the venue's own
/// accounting — the single-collateral model cannot reproduce it, and a mode
/// whose correctness would depend on the account's future spot holdings must
/// not be accepted silently. Everything else is served: `unifiedAccount` is
/// the modeled single balance (the live identity `available + maintenance ==
/// the collateral token's balance` holds to the digit), `default` is the
/// standard split, and the discontinued `dexAbstraction` is the standard
/// fold by its own definition ("USDC balances default to perps balance, all
/// other collateral defaults to spot balance").
pub(crate) fn refuse_unmodeled_mode(mode: UserAbstraction) -> Result<()> {
    if mode == UserAbstraction::PortfolioMargin {
        return Err(Error::bad_request(
            "portfolio margin is not modeled (its cross-asset portfolio is the venue's own accounting); use unifiedAccount",
        ));
    }
    Ok(())
}

/// USDC: the venue's collateral token for the default dex (the consumer
/// default, `collateral_token = 0`).
pub(crate) const COLLATERAL_TOKEN: u32 = 0;

/// The unified account's `tokenToAvailableAfterMaintenance`: the collateral
/// token's balance minus the perp maintenance — the identity the consumer
/// reconciles (`available + maintenance == the token's balance`, its hard
/// gate, measured live against the venue). Standard accounts serve none: their
/// spot side is not read for equity.
///
/// Every collateral token the account holds in spot is reported (the default
/// dex's USDC and any builder dex's own token), net of the maintenance of
/// every dex that margins against that token.
///
/// **Each term enters as the wire carries it** ([`decimal_nano::served`]). The
/// venue's figure closes over its own served numbers to the digit, and a
/// consumer checks it against exactly those: a figure summed from the exact
/// terms differs from the sum of the served ones by the digits the wire drops,
/// which on an account whose balance is dust — or zero, under a perp deficit —
/// is the whole tolerance.
pub(crate) fn available_after_maintenance(
    account: &Account,
    feed: &MarketFeed,
) -> Result<Vec<(u32, Decimal)>> {
    pool_after_maintenance(account, feed, decimal_nano::served)
}

/// The pool behind [`available_after_maintenance`], each term passed through
/// `term`: the wire's rounding for the served figure, the identity for the
/// bound the venue itself moves money against ([`spot_bridge_bound`]), which
/// must not gain what a rounding adds.
fn pool_after_maintenance(
    account: &Account,
    feed: &MarketFeed,
    term: fn(Decimal) -> Decimal,
) -> Result<Vec<(u32, Decimal)>> {
    if account.mode != UserAbstraction::UnifiedAccount {
        return Ok(Vec::new());
    }
    // The unified pool is **one**: what a dex's ledger still carries — an
    // isolated leg's parked margin, or a deficit the spot balance could not
    // pay ([`Account::fold_ledgers_into_spot`]) — is the same USDC the spot
    // entry holds. The withdrawal bound is the pool, not the spot entry alone,
    // or a negative ledger leaves money the account does not have withdrawable
    // (measured 2026-11-23: a −28.41 perp class under a 35.82 spot entry let
    // the enforcement recall 35.82 and strand the loss on the venue's ledger;
    // the pool bound delivers 7.41 and the venue ends at zero). The caller's
    // own `held` term still caps the bridge at what the spot class physically
    // holds.
    //
    // **The figure is the venue's identity, built from the served terms:**
    //
    // ```text
    // available = (spot total − served hold) + spot order reserve
    //             + Σ_dex marginSummary.accountValue
    //             − Σ_dex (crossMaintenanceMarginUsed + Σ isolated marginUsed)
    // ```
    //
    // (`served hold − spot order reserve` is the perp part of the hold.)
    //
    // which the consumer gates on and the committed captures close. It is
    // `spot free + Σ ledger + cross unrealized − cross maintenance`: the
    // isolated legs' equity is excluded once (it lives on the positions). The
    // old sum `spot total + Σ ledger − (cross maintenance + Σ isolated
    // marginUsed)` excluded an isolated margin **twice** (the open had already
    // debited it from the ledger) and ignored every unrealized pnl, so the
    // identity missed by `Σ isolated marginUsed + Σ cross uPnL` (measured
    // 2026-11-24: `0xc86c`'s isolated HYPE short, residual −3.647123333).
    let mapped = feed.dex_collateral_tokens();
    let position_dexs = account.position_dexs();
    let mut perp_free: BTreeMap<u32, Decimal> = BTreeMap::new();
    for dex in account.dexs_with_activity() {
        // A dex the feed maps margins against its token; a ledger on a dex the
        // feed does not list has no known token and is skipped (a position
        // there still counts, under the token the feed resolves for it).
        let token = match mapped.iter().find(|(d, _)| *d == dex) {
            Some((_, token)) => *token,
            None if position_dexs.contains(&dex) => feed.collateral_token_of(&dex),
            None => continue,
        };
        let v = view(account, feed, &dex)?;
        let isolated = v
            .asset_positions
            .iter()
            .filter(|row| row.position.leverage.kind == LeverageType::Isolated)
            .try_fold(Decimal::ZERO, |acc, row| {
                add(acc, term(row.position.margin_used), ISOLATED_MARGIN)
            })?;
        let requirement = add(
            term(v.cross_maintenance_margin_used),
            isolated,
            "maintenance",
        )?;
        let free = sub(
            term(v.margin_summary.account_value),
            requirement,
            "perp value after maintenance",
        )?;
        let total = perp_free.entry(token).or_insert(Decimal::ZERO);
        *total = add(*total, free, "unified perp pool")?;
    }
    let mut collateral: Vec<u32> = mapped.into_iter().map(|(_, token)| token).collect();
    collateral.push(COLLATERAL_TOKEN);
    let mut out = Vec::new();
    for (token, entry) in &account.spot {
        if !collateral.contains(token) {
            continue;
        }
        // Only the **perp part** of the hold is the overlap with the perp
        // ledgers. The other part — what the account's resting spot orders
        // reserve (`entry.hold`) — is in no perp `accountValue`, and the venue
        // does not deduct it from this figure: measured on the venue
        // 2026-11-24, four unified accounts with resting spot buys served
        // `available + maintenance == (total − hold) + Σ limitPx·sz + Σ accountValue`
        // to 0.0, i.e. `available == total` on an account with only a resting
        // bid. Subtracting the served hold here made the figure `venue − R`.
        //
        // The served row's hold is `reserve + perp part` as one number, so the
        // perp part enters as that number less the reserve.
        let perp_hold = sub(
            term(served_hold(account, feed, entry, *token)?),
            entry.hold,
            "the perp part of the served hold",
        )?;
        let spot_side = sub(term(entry.total), perp_hold, "spot after the perp hold")?;
        let perp = perp_free.get(token).copied().unwrap_or(Decimal::ZERO);
        out.push((*token, add(spot_side, perp, "unified pool")?));
    }
    Ok(out)
}

/// The spot balance of `token` free for margin: total minus hold (zero when
/// the account holds none).
fn spot_collateral(account: &Account, token: u32) -> Result<Decimal> {
    match account.spot.get(&token) {
        Some(entry) => sub(entry.total, entry.hold, "spot hold"),
        None => Ok(Decimal::ZERO),
    }
}

/// The initial margin the account's positions hold on every dex that margins
/// against `token`, except `except` (the dex under check).
fn pooled_margin(
    account: &Account,
    feed: &MarketFeed,
    token: u32,
    except: Option<&str>,
) -> Result<Decimal> {
    let mut tokens: BTreeMap<String, u32> = BTreeMap::new();
    let mut total = Decimal::ZERO;
    for (coin, p) in &account.positions {
        let dex = dex_of_coin(coin);
        if Some(dex) == except || p.szi.is_zero() {
            continue;
        }
        let of_dex = *tokens
            .entry(dex.to_string())
            .or_insert_with(|| feed.collateral_token_of(dex));
        if of_dex == token {
            total = add(total, p.margin_used, "pooled margin")?;
        }
    }
    Ok(total)
}

/// The spot collateral a unified account's dex can margin against. THE ONE
/// PLACE that encodes the non-USDC collateral rule, which is modeled, not
/// measured (no sampled account held a position on a USDH dex): a dex
/// margins against the spot balance of its own `collateralToken`, and the
/// balance is pooled across every dex sharing that token, so the margin the
/// account's other dexes hold on the same token is not available to this one.
fn unified_spot_available(account: &Account, feed: &MarketFeed, dex: &str) -> Result<Decimal> {
    let token = feed.collateral_token_of(dex);
    sub(
        spot_collateral(account, token)?,
        pooled_margin(account, feed, token, Some(dex))?,
        "pooled spot collateral",
    )
}

/// The spot `hold` a unified account's collateral `token` carries: the margin
/// its positions hold on every dex margining against the token (the venue's
/// `hold` rises with margin used). The served spot rows may read it per token;
/// the order lane does not (it nets margin itself, see
/// [`available_margin`]).
pub(crate) fn unified_hold(account: &Account, feed: &MarketFeed, token: u32) -> Result<Decimal> {
    if account.mode != UserAbstraction::UnifiedAccount {
        return Ok(Decimal::ZERO);
    }
    let mut total = Decimal::ZERO;
    for dex in spot_margined_dexs(account, feed, token) {
        total = add(
            total,
            spot_funded_margin(account, feed, token, &dex)?,
            "unified hold",
        )?;
    }
    Ok(total)
}

/// The **position margin a dex reserves from the spot token**, as opposed to
/// the margin its own perp wallet already carries. This is the figure the
/// unified perp summary must carry back as cash (the real venue's
/// `accountValue` is `hold + unrealized`) and the spot row's hold adds.
///
/// The two funding shapes are measured, not assumed: a cross open reserves
/// against the perp ledger's own cash (the committed `4a` capture: perp raw
/// `1.25`, spot `1.25`, hold `0`), while a `unifiedAccount` switch folds the
/// cash into spot and the margin then reads as spot hold (live 2026-11-22:
/// spot `294.76203024`, hold `290.99832`, perp ledger `0`). The margin a dex
/// funds from spot is therefore `margin − its positive perp cash`, and it is
/// bounded by the token's free balance (a reserve cannot exceed the holding;
/// the indexer refuses `hold > total`). The bound is allocated in dex order
/// (`""` first) so the per-dex adds sum exactly to the served hold even in
/// the undercollateralized shape, and the consumer's
/// `(spot_total − spot_hold) + Σ perp_account_value` stays `spot + cash + pnl`
/// in every shape.
pub(crate) fn spot_funded_margin(
    account: &Account,
    feed: &MarketFeed,
    token: u32,
    dex: &str,
) -> Result<Decimal> {
    if account.mode != UserAbstraction::UnifiedAccount {
        return Ok(Decimal::ZERO);
    }
    let bounds = account.spot.get(&token);
    let total = bounds.map_or(Decimal::ZERO, |e| e.total);
    let orders = bounds.map_or(Decimal::ZERO, |e| e.hold);
    let mut remaining = sub(total, orders, "spot free for margin")?.max(Decimal::ZERO);
    for d in spot_margined_dexs(account, feed, token) {
        let share = spot_shortfall(account, feed, token, &d)?.min(remaining);
        remaining = sub(remaining, share, "spot margin allocation")?;
        if d == dex {
            return Ok(share);
        }
    }
    Ok(Decimal::ZERO)
}

/// The dexes holding a non-flat position on the token, sorted (`""` first) —
/// the allocation order that makes the spot hold exactly the sum of its
/// per-dex shares.
fn spot_margined_dexs(
    account: &Account,
    feed: &MarketFeed,
    token: u32,
) -> std::collections::BTreeSet<String> {
    account
        .positions
        .iter()
        .filter(|(_, p)| !p.szi.is_zero())
        .map(|(coin, _)| dex_of_coin(coin).to_string())
        .filter(|dex| feed.collateral_token_of(dex) == token)
        .collect()
}

/// The margin a dex's positions hold and the part of it parked on isolated
/// legs: `(Σ marginUsed, Σ isolatedMargin)` over the dex's non-flat
/// positions. The hold rule ([`spot_shortfall`]) and the unified seed's
/// inversion of it read the same pair.
pub(crate) fn dex_margin(account: &Account, dex: &str) -> Result<(Decimal, Decimal)> {
    let (mut margin, mut isolated) = (Decimal::ZERO, Decimal::ZERO);
    for (coin, p) in &account.positions {
        if p.szi.is_zero() || dex_of_coin(coin) != dex {
            continue;
        }
        margin = add(margin, p.margin_used, "dex margin on the token")?;
        isolated = add(isolated, p.isolated_margin, "dex isolated margin")?;
    }
    Ok((margin, isolated))
}

/// The margin a dex's own perp cash does not cover: `margin − max(0, wallet)`
/// with `wallet = ledger + isolated margin` (an isolated open moves its margin
/// off the ledger onto the position; it is still the dex's cash).
///
/// **Position notional is never cash.** The rule once netted the cost basis
/// (`wallet − Σ szi·entry`, the dex's `totalRawUsd`): for a short that adds
/// the sale proceeds, which the venue books against the short's own liability,
/// so a short's proceeds "covered" its margin and the served hold collapsed to
/// 0 (measured 2026-11-24: `0xc86c`'s isolated 3x HYPE short served hold `0.0`
/// beside `marginUsed 3.647123333`); for a long it subtracted the notional and
/// over-held a margin the ledger's cash already covered.
fn spot_shortfall(account: &Account, feed: &MarketFeed, token: u32, dex: &str) -> Result<Decimal> {
    if feed.collateral_token_of(dex) != token {
        return Ok(Decimal::ZERO);
    }
    let (margin, isolated) = dex_margin(account, dex)?;
    let wallet = add(account.perp_balance(dex), isolated, "dex wallet")?;
    Ok(sub(margin, wallet.max(Decimal::ZERO), "spot-funded margin")?.max(Decimal::ZERO))
}

/// The account's free margin for an order: the perp sub-ledger's value, plus a
/// **unified** account's spot collateral (the venue's single balance), less
/// the positions' initial margin. A standard account's spot holdings are not
/// margin and contribute nothing.
///
/// This is deliberately separate from [`view`]'s `marginSummary`: the venue
/// serves the perp sub-ledger's summary alone (a unified account with only
/// spot collateral serves `accountValue = 0` beside its spot balance), but the
/// same account can still trade perps against that spot collateral. The order
/// lane's placement and post-fill checks read this figure; the served summary
/// does not change.
///
/// Per dex: `dex`'s own ledger, plus (unified) the spot collateral of the
/// dex's token net of the margin the account's other dexes hold on that token.
pub(crate) fn available_margin(
    account: &Account,
    feed: &MarketFeed,
    dex: &str,
    view: &AccountView,
) -> Result<Decimal> {
    let mut value = view.perp_account_value;
    if account.mode == UserAbstraction::UnifiedAccount {
        value = add(
            value,
            unified_spot_available(account, feed, dex)?,
            "unified spot collateral",
        )?;
    }
    sub(
        value,
        view.margin_summary.total_margin_used,
        "available margin",
    )
}

/// The account's cross equity for the liquidation waterfall: the perp
/// sub-ledger's cross value plus a **unified** account's spot collateral. The
/// waterfall must see the same unified balance the order lane trades against;
/// a spot-only unified account with a small perp position is not insolvent.
pub(crate) fn unified_equity(
    account: &Account,
    feed: &MarketFeed,
    dex: &str,
    view: &AccountView,
) -> Result<Decimal> {
    let mut equity = view.perp_cross_value;
    if account.mode == UserAbstraction::UnifiedAccount {
        equity = add(
            equity,
            unified_spot_available(account, feed, dex)?,
            "unified spot collateral",
        )?;
    }
    Ok(equity)
}

/// The Core→EVM spot bridge bound: the collateral token's
/// `tokenToAvailableAfterMaintenance` for a unified account — the venue's own
/// figure for what spot may leave after the perp book's maintenance is kept.
/// `None` for a standard account: its spot holdings are not margin, so the
/// balance alone bounds the move.
///
/// **Not `withdrawable`.** The served `withdrawable` is the *perp class's*
/// transferable figure; a unified account can hold free spot while its perp
/// wallet is empty (the live `cf16` recovery shape: 240.510247 spot against
/// 0.000000455 perp). Gating a spot→EVM bridge on the perp figure refused the
/// whole spot balance, which is exactly the recovery leg `recallAllFromCore`
/// exists to move.
pub(crate) fn spot_bridge_bound(
    account: &Account,
    feed: &MarketFeed,
    token: u32,
) -> Result<Option<Decimal>> {
    if account.mode != UserAbstraction::UnifiedAccount {
        return Ok(None);
    }
    // The served figure counts what resting spot orders reserve (the venue's
    // own identity); a reservation cannot leave the venue, so the bridge bound
    // takes it off again.
    let reserved = account
        .spot
        .get(&token)
        .map_or(Decimal::ZERO, |entry| entry.hold);
    pool_after_maintenance(account, feed, |exact| exact)?
        .into_iter()
        .find(|(t, _)| *t == token)
        .map(|(_, available)| sub(available, reserved, "bridge bound after the order reserve"))
        .transpose()
}

/// What one dex's perp wallet may send out now: the docs' transfer rule at the
/// live marks, the served `withdrawable` (the margin floor; "transferring
/// includes ... transfer to spot wallet"), so the margin in use never leaves.
/// A unified account's perp view is one slice of a pool and may go negative,
/// so the floor alone bounds it; a standard account's wallet also never sends
/// more than its cash. `None` when a mark behind the dex's positions is not
/// served: the caller refuses rather than guesses. The sibling unified figure
/// is [`available_after_maintenance`].
pub(crate) fn perp_transfer_bound(
    account: &Account,
    feed: &MarketFeed,
    dex: &str,
) -> Option<Decimal> {
    let withdrawable = view(account, feed, dex).ok()?.withdrawable;
    Some(if account.mode == UserAbstraction::UnifiedAccount {
        withdrawable
    } else {
        withdrawable.min(account.perp_balance(dex).max(Decimal::ZERO))
    })
}

/// One maintenance tier of an asset (docs, margin tiers): the rate is half the
/// initial margin rate at the tier's max leverage, and the deduction keeps the
/// requirement continuous across tier boundaries:
/// `maintenance = notional·rate − deduction`, with
/// `deduction(0) = 0` and `deduction(n) = deduction(n−1) + lower_bound(n)·(rate(n) − rate(n−1))`.
/// Measured live: an account holding a notional above the first boundary served
/// exactly the deducted figure, not the flat higher rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MaintenanceTier {
    pub lower_bound: Decimal,
    /// The tier's max leverage (the served position's `maxLeverage` at a
    /// notional in this tier: measured live, a 24M position of a 10x asset
    /// whose second tier is 5x serves 5).
    pub max_leverage: u32,
    pub rate: Decimal,
    pub deduction: Decimal,
}

/// The asset's maintenance tiers, ascending by lower bound. There is no honest
/// requirement without the live meta: a missing meta is warming, a missing
/// asset (or a zero max leverage) is a named refusal. Returning zero would
/// understate maintenance and let the liquidation check skip a real shortfall.
pub(crate) fn maintenance_tiers(
    coin: &str,
    meta: Option<&crate::wire::Meta>,
) -> Result<Vec<MaintenanceTier>> {
    let meta = meta.ok_or(crate::error::Error::Warming)?;
    let asset = meta
        .asset(coin)
        .ok_or_else(|| crate::error::Error::NotFound {
            what: format!("asset `{coin}` in the live meta (maintenance rate)"),
        })?;
    let mut leverages: Vec<(Decimal, u32)> = meta
        .margin_table(coin)
        .map(|t| {
            t.margin_tiers
                .iter()
                .map(|tier| (tier.lower_bound, tier.max_leverage))
                .collect()
        })
        .unwrap_or_default();
    leverages.sort_by_key(|(lower_bound, _)| *lower_bound);
    // A table that does not start at zero (or no table) leaves the bottom of
    // the range to the asset's own max leverage.
    if leverages
        .first()
        .is_none_or(|(lower_bound, _)| *lower_bound > Decimal::ZERO)
    {
        leverages.insert(0, (Decimal::ZERO, asset.max_leverage));
    }
    let mut tiers: Vec<MaintenanceTier> = Vec::with_capacity(leverages.len());
    for (lower_bound, max_leverage) in leverages {
        if max_leverage == 0 {
            return Err(crate::error::Error::NotFound {
                what: format!("a positive max leverage for `{coin}` in the live meta"),
            });
        }
        let rate = Decimal::ONE / Decimal::from(2 * max_leverage);
        let deduction = match tiers.last() {
            None => Decimal::ZERO,
            Some(prev) => add(
                prev.deduction,
                mul(
                    lower_bound,
                    sub(rate, prev.rate, "tier rate step")?,
                    "tier deduction",
                )?,
                "tier deduction",
            )?,
        };
        tiers.push(MaintenanceTier {
            lower_bound,
            max_leverage,
            rate,
            deduction,
        });
    }
    Ok(tiers)
}

/// The tier a notional sits in (the last whose lower bound it reaches).
fn tier_at(tiers: &[MaintenanceTier], notional: Decimal) -> MaintenanceTier {
    tiers
        .iter()
        .rev()
        .find(|tier| tier.lower_bound <= notional)
        .or_else(|| tiers.first())
        .copied()
        .unwrap_or(MaintenanceTier {
            lower_bound: Decimal::ZERO,
            max_leverage: 1,
            rate: Decimal::ZERO,
            deduction: Decimal::ZERO,
        })
}

/// The maintenance margin of a notional: `notional·rate − deduction` of its
/// tier (continuous across tiers).
pub(crate) fn maintenance_margin(
    coin: &str,
    notional: Decimal,
    meta: Option<&crate::wire::Meta>,
) -> Result<Decimal> {
    maintenance_of(&maintenance_tiers(coin, meta)?, notional)
}

fn maintenance_of(tiers: &[MaintenanceTier], notional: Decimal) -> Result<Decimal> {
    let tier = tier_at(tiers, notional);
    Ok(sub(
        mul(notional, tier.rate, "maintenance margin")?,
        tier.deduction,
        "maintenance margin",
    )?
    .max(Decimal::ZERO))
}

/// Whether the asset is *strict isolated* (docs): its margin cannot be
/// removed by hand, and it is released proportionally as the position is
/// closed. The flag is the live meta's (`onlyIsolated`); a warming meta or an
/// unknown coin reads false.
pub(crate) fn strict_isolated(coin: &str, meta: Option<&crate::wire::Meta>) -> bool {
    let Some(a) = meta.and_then(|m| m.asset(coin)) else {
        return false;
    };
    match a.margin_mode {
        Some(crate::wire::MarginMode::StrictIsolated) => true,
        // The deprecated alias, only when the live field is absent (docs:
        // `onlyIsolated` "means either strictIsolated or noCross").
        None => a.only_isolated.unwrap_or(false),
        Some(_) => false,
    }
}

/// Only isolated margin is allowed for the asset: the deprecated
/// `onlyIsolated` flag or a live `strictIsolated`/`noCross` mode (docs:
/// "noCross" "does not allow cross margin").
pub(crate) fn isolated_only(coin: &str, meta: Option<&crate::wire::Meta>) -> bool {
    let Some(a) = meta.and_then(|m| m.asset(coin)) else {
        return false;
    };
    a.only_isolated.unwrap_or(false)
        || matches!(
            a.margin_mode,
            Some(crate::wire::MarginMode::StrictIsolated | crate::wire::MarginMode::NoCross)
        )
}

/// The coin's live max leverage — `None` when the live meta does not carry
/// the coin (a seeded position in a coin no dex lists: the feed is
/// warming). Callers pick their own bounded fallback; a fabricated default
/// here would be a silent lie about a margin bound.
pub(crate) fn max_leverage(coin: &str, meta: Option<&crate::wire::Meta>) -> Option<u32> {
    meta.and_then(|m| m.asset(coin)).map(|a| a.max_leverage)
}

/// One margin leg's liquidation inputs for a single position: the leg's
/// equity and the maintenance of everything *else* on the leg, both at the
/// current marks. An isolated leg has no "else" (its own margin plus its own
/// pnl against its own maintenance); a cross leg's others are the dex's other
/// cross positions.
pub(crate) struct LiquidationLeg<'a> {
    pub tiers: &'a [MaintenanceTier],
    pub equity: Decimal,
    pub other_maintenance: Decimal,
    pub direction: Direction,
    pub size: Decimal,
    pub mark: Decimal,
}

/// The liquidation price (docs): the price `p` of the position at which the
/// leg's equity equals its maintenance requirement,
/// `equity + side·size·(p − mark) = other + maintenance(size·p)`. With one
/// flat rate `l` this is the docs' closed form
/// `p = mark − side·(equity − maintenance)/size/(1 − l·side)`
/// (the docs' live isolated example, `2866.26936529`, is the regression pin:
/// the maintenance already owed cannot also absorb a loss). A margin-tiered
/// asset uses the tier the position value has *at the liquidation price*: the
/// requirement is piecewise linear and continuous, so the equation is solved
/// per tier and the root whose own tier contains it is the answer (the
/// function is strictly monotone, so there is exactly one).
///
/// `None` when the root is not a positive price: a long the equity covers all
/// the way to zero never liquidates (the venue serves `null`).
pub(crate) fn solve_liquidation_px(leg: &LiquidationLeg<'_>) -> Result<Option<Decimal>> {
    let mut nearest: Option<(Decimal, Decimal)> = None;
    for index in 0..leg.tiers.len() {
        let root = tier_root(leg, index)?;
        // The tier's range is `[lower, upper)`: a root at the upper bound
        // belongs to the next tier (they agree there: continuity).
        if root.miss.is_zero() && root.upper.is_none_or(|u| root.price < u) {
            return Ok((root.price > Decimal::ZERO).then_some(root.price));
        }
        // Rounding at a tier boundary can leave the root a hair outside every
        // tier: the nearest tier's root, clamped into it, is that boundary.
        if nearest.is_none_or(|(best, _)| root.miss < best) {
            nearest = Some((root.miss, root.clamped()));
        }
    }
    Ok(nearest.and_then(|(_, price)| (price > Decimal::ZERO).then_some(price)))
}

/// One tier's root of the liquidation equation and how far it lies outside the
/// tier's own price range `[lower, upper)` (zero when it is inside).
struct TierRoot {
    price: Decimal,
    lower: Decimal,
    upper: Option<Decimal>,
    miss: Decimal,
}

impl TierRoot {
    /// The root pulled into the tier's range.
    fn clamped(&self) -> Decimal {
        let price = self.price.max(self.lower);
        self.upper.map_or(price, |u| price.min(u))
    }
}

/// Solve `equity + side·size·(p − mark) = other + size·p·rate − deduction`
/// for the tier at `index`.
fn tier_root(leg: &LiquidationLeg<'_>, index: usize) -> Result<TierRoot> {
    let tier = &leg.tiers[index];
    let side = match leg.direction {
        Direction::Long => Decimal::ONE,
        Direction::Short => -Decimal::ONE,
    };
    let denominator = mul(
        leg.size,
        sub(side, tier.rate, "liquidation denominator")?,
        "liquidation denominator",
    )?;
    if denominator.is_zero() {
        return Err(Error::DivideByZero {
            what: "liquidation denominator",
        });
    }
    let signed_notional = mul(
        mul(side, leg.size, "liquidation signed size")?,
        leg.mark,
        "liquidation signed notional",
    )?;
    let numerator = sub(
        add(
            sub(
                leg.other_maintenance,
                tier.deduction,
                "liquidation numerator",
            )?,
            signed_notional,
            "liquidation numerator",
        )?,
        leg.equity,
        "liquidation numerator",
    )?;
    let price = div(numerator, denominator, "liquidation price")?;
    let lower = div(tier.lower_bound, leg.size, "liquidation tier bound")?;
    let upper = match leg.tiers.get(index + 1) {
        Some(next) => Some(div(next.lower_bound, leg.size, "liquidation tier bound")?),
        None => None,
    };
    let below = (lower - price).max(Decimal::ZERO);
    let above = upper.map_or(Decimal::ZERO, |u| (price - u).max(Decimal::ZERO));
    Ok(TierRoot {
        price,
        lower,
        upper,
        miss: below + above,
    })
}

/// An isolated position's liquidation price: its own margin plus its own pnl
/// against its own maintenance (docs: "the only inputs ... are the isolated
/// margin and the notional value of the isolated position").
fn isolated_liquidation_px(
    coin: &str,
    p: &Position,
    facts: &PositionFacts,
    meta: Option<&crate::wire::Meta>,
) -> Result<Option<Decimal>> {
    // The leg's equity is the waterfall's (`Sim::check_isolated_legs`): the
    // position's own margin plus its unrealized pnl at the mark.
    let equity = add(
        p.isolated_margin,
        p.unrealized_pnl(facts.mark)?,
        "isolated equity",
    )?;
    solve_liquidation_px(&LiquidationLeg {
        tiers: &maintenance_tiers(coin, meta)?,
        equity,
        other_maintenance: Decimal::ZERO,
        direction: p.direction(),
        size: p.szi.abs(),
        mark: facts.mark,
    })
}

/// Apply one fill to the account (the matching lane's single mutation): the
/// position's size and size-weighted entry update; a reducing fill realizes
/// its closed part's PnL into the perp balance, so the measured identity
/// (`accountValue == totalRawUsd + Σ signed positionValue`) stays exact; the
/// initial margin follows `|szi|·entry/leverage`. A flip (through zero) opens
/// the remainder at the fill price.
/// Whether the new signed size keeps the position's direction (a flat
/// position has none): the reduce-only, fill and cap checks' shared
/// predicate.
pub(crate) fn same_direction(old: Decimal, new: Decimal) -> bool {
    old.is_zero() || sign(old) == sign(new)
}

/// The sign of a decimal (−1/0/1); `rust_decimal` has no `signum`.
pub(crate) fn sign(d: Decimal) -> i8 {
    if d > Decimal::ZERO {
        1
    } else if d < Decimal::ZERO {
        -1
    } else {
        0
    }
}

/// One fill's facts (what the matching lane hands the account math): the
/// market, the direction, the filled size, the size-weighted price, the
/// leverage a new position takes, and the reduce-only flag.
#[derive(Debug, Clone)]
pub(crate) struct FillFacts {
    pub coin: String,
    pub side: crate::sim::order::Side,
    pub size: Decimal,
    pub px: Decimal,
    pub leverage: u32,
    /// The margin mode a new position opens in (the account's setting for the
    /// coin, else the market's default); an existing position keeps its own.
    pub mode: LeverageType,
    pub reduce: crate::sim::order::Reduce,
    /// The trading fee (venue base tier; charged on top of the fill — the
    /// plan's `closedPnl = fee + side·(mark−entry)·size`).
    pub fee: Decimal,
    /// The builder fee the fill's order carries, computed (`None` for an
    /// order without a builder, and for every liquidation, ADL and
    /// settlement fill). Debited with the trading fee, on top of it.
    pub builder: Option<crate::sim::order::BuilderCharge>,
}

impl FillFacts {
    /// A reduce-only close at `px` with no fee: the waterfall's shape (the ADL
    /// pairs and the book's reduce closes).
    pub(crate) fn close(
        coin: &str,
        side: crate::sim::order::Side,
        sz: Decimal,
        px: Decimal,
        leverage: u32,
    ) -> Self {
        Self {
            coin: coin.to_string(),
            side,
            size: sz,
            px,
            leverage,
            mode: LeverageType::Cross,
            reduce: crate::sim::order::Reduce::Only,
            fee: Decimal::ZERO,
            builder: None,
        }
    }
}

/// Apply one fill to the account; the effect (the size before, the realized
/// PnL of the closed part, the direction) is what the ledger records.
#[allow(clippy::too_many_lines)] // one ledger update: position, margin and realized pnl
pub(crate) fn apply_fill(
    account: &mut Account,
    fill: &FillFacts,
    meta: Option<&crate::wire::Meta>,
) -> Result<FillEffect> {
    let signed = fill.size * fill.side.sign();
    let old = account
        .positions
        .get(&fill.coin)
        .map(|p| p.szi)
        .unwrap_or(Decimal::ZERO);
    refuse_non_reducing(old, signed, fill)?;
    // The fill settles in its own dex's clearinghouse.
    let dex = dex_of_coin(&fill.coin).to_string();
    let position = account
        .positions
        .entry(fill.coin.clone())
        .or_insert_with(|| fresh_position(fill));
    let mut allocated = Decimal::ZERO;
    let (closed, realized) = if same_direction(old, signed) {
        allocated = apply_increase(position, old, fill)?;
        position.isolated_margin = add(
            position.isolated_margin,
            allocated,
            "isolated margin allocation",
        )?;
        (Decimal::ZERO, Decimal::ZERO)
    } else {
        let closed = old.abs().min(fill.size);
        let realized = apply_reduction(position, old, fill)?;
        credit_ledger(&mut account.perps, &dex, realized, "realized PnL")?;
        (closed, realized)
    };
    // An isolated position funds its own margin: the increase's initial margin
    // leaves the cross balance for the position (the venue's isolated open).
    if !allocated.is_zero() {
        credit_ledger(
            &mut account.perps,
            &dex,
            -allocated,
            "isolated margin allocation",
        )?;
    }
    // The trading fee (the venue's base tier): charged on the fill's notional,
    // on both sides of a trade, in the dex's collateral token — so a closing
    // fill pays it too.
    if !fill.fee.is_zero() {
        credit_ledger(&mut account.perps, &dex, -fill.fee, "trading fee")?;
    }
    // The builder fee rides on top of the trading fee (the order's `builder`),
    // debited from the same balance; the builder's credit is the caller's.
    if let Some(charge) = &fill.builder {
        credit_ledger(&mut account.perps, &dex, -charge.amount, "builder fee")?;
    }
    // The position's last use: the borrow ends here, so the release (which
    // re-looks the position up) can borrow the account whole.
    let flat = position.szi.is_zero();
    release_isolated_margin(account, &fill.coin, old, closed, meta)?;
    let effect = FillEffect::of(old, signed, realized);
    if flat {
        account.positions.remove(&fill.coin);
        return Ok(effect);
    }
    if let Some(position) = account.positions.get_mut(&fill.coin) {
        settle_margin(position)?;
    }
    Ok(effect)
}

/// The margin a close releases (docs): a fully closed isolated position
/// returns its whole isolated margin to the cross balance — the margin is the
/// trader's collateral, only the position is gone. A *strict isolated* asset
/// releases it proportionally as the position closes (there the margin cannot
/// be moved out by hand); a normal isolated position's margin is the trader's
/// to move (`updateIsolatedMargin`), so a partial close keeps it. A fill that
/// closes nothing (an increase) releases nothing.
fn release_isolated_margin(
    account: &mut Account,
    coin: &str,
    old: Decimal,
    closed: Decimal,
    meta: Option<&crate::wire::Meta>,
) -> Result<()> {
    let Some(position) = account.positions.get_mut(coin) else {
        return Ok(());
    };
    if position.leverage != LeverageType::Isolated || position.isolated_margin.is_zero() {
        return Ok(());
    }
    let released = if position.szi.is_zero() {
        position.isolated_margin
    } else if !closed.is_zero() && strict_isolated(coin, meta) {
        mul(
            position.isolated_margin,
            div(closed, old.abs(), "isolated release fraction")?,
            "isolated margin release",
        )?
    } else {
        Decimal::ZERO
    };
    if released.is_zero() {
        return Ok(());
    }
    position.isolated_margin = sub(
        position.isolated_margin,
        released,
        "isolated margin release",
    )?;
    account.credit_perp(dex_of_coin(coin), released, "isolated margin release")?;
    Ok(())
}

/// The reduce-only guard: the venue's own string when the fill
/// would not reduce the position it names.
fn refuse_non_reducing(old: Decimal, signed: Decimal, fill: &FillFacts) -> Result<()> {
    if fill.reduce == crate::sim::order::Reduce::Only
        && (same_direction(old, signed) || fill.size > old.abs())
    {
        return Err(Error::bad_request(
            "Reduce only order would increase position.",
        ));
    }
    Ok(())
}

/// A position's first appearance: the fill's margin mode, at the fill's price
/// and the fill's leverage (the account's setting decides later fills'
/// leverage, not this).
fn fresh_position(fill: &FillFacts) -> Position {
    Position {
        szi: Decimal::ZERO,
        entry_px: fill.px,
        leverage: fill.mode,
        leverage_value: fill.leverage.max(1),
        margin_used: Decimal::ZERO,
        isolated_margin: Decimal::ZERO,
        funding_all_time: Decimal::ZERO,
        funding_since_open: Decimal::ZERO,
        funding_since_change: Decimal::ZERO,
    }
}

/// The post-fill margin settlement: `cumFunding.sinceChange` restarts at every
/// size change (the fill *is* the change; the funding up to it is settled
/// first — the lane accrues before applying, see `land_fill`), and the margin
/// follows — the isolated margin when the account moved one on
/// (`updateIsolatedMargin`, the docs' `leverage.rawUsd`), else notional over
/// leverage (checked: a zero leverage is a named fault, never a panic).
fn settle_margin(position: &mut Position) -> Result<()> {
    position.funding_since_change = Decimal::ZERO;
    position.margin_used =
        if position.leverage == LeverageType::Isolated && !position.isolated_margin.is_zero() {
            position.isolated_margin
        } else {
            div(
                mul(position.szi.abs(), position.entry_px, "margin notional")?,
                Decimal::from(position.leverage_value),
                "margin notional",
            )?
        };
    Ok(())
}

/// An increase (or a fresh position): the entry becomes the size-weighted
/// average of the old notional and the fill; an isolated position returns the
/// fill's own initial margin (moved out of the cross balance by the caller).
fn apply_increase(position: &mut Position, old: Decimal, fill: &FillFacts) -> Result<Decimal> {
    let signed = fill.size * fill.side.sign();
    let old_notional = mul(old.abs(), position.entry_px, "entry notional")?;
    let fill_notional = mul(fill.size, fill.px, FILL_NOTIONAL)?;
    let new_szi = add(old, signed, "position size")?;
    position.entry_px = div(
        add(old_notional, fill_notional, "entry notional total")?,
        new_szi.abs(),
        "entry price",
    )?;
    position.szi = new_szi;
    // An isolated position funds its own margin: the increase's initial margin
    // leaves the cross balance for the position (the venue's isolated open).
    if position.leverage == LeverageType::Isolated {
        return div(
            fill_notional,
            Decimal::from(position.leverage_value),
            "isolated margin allocation",
        );
    }
    Ok(Decimal::ZERO)
}

/// A reduction (or a flip): the closed part's realized PnL (returned for the
/// caller to credit — the measured identity stays exact); a flip opens the
/// remainder at the fill price.
fn apply_reduction(position: &mut Position, old: Decimal, fill: &FillFacts) -> Result<Decimal> {
    let signed = fill.size * fill.side.sign();
    let closed = old.abs().min(fill.size);
    let realized = mul(
        mul(
            closed,
            sub(fill.px, position.entry_px, "px − entry")?,
            "closed PnL",
        )?,
        Decimal::from(sign(old)),
        "signed PnL",
    )?;
    let new_szi = add(old, signed, "position size")?;
    if sign(new_szi) != sign(old) && !new_szi.is_zero() {
        position.entry_px = fill.px;
    }
    position.szi = new_szi;
    Ok(realized)
}

/// The maintenance check + the test-only full-close: when the account value
/// falls below its maintenance requirement, every position closes at the
/// mark. An account with no positions is never "below maintenance": negative
/// equity alone is a state the venue reports, not a liquidation to re-run
/// every tick. The full-close is the account-plane tests' path — the sim's
/// tick runs the venue's waterfall instead (`Sim::check_all`: partial closes,
/// the backstop, ADL).
#[cfg(test)]
pub(crate) fn liquidate_if_needed(
    account: &mut Account,
    feed: &MarketFeed,
    dex: &str,
) -> Result<Option<Liquidation>> {
    if account.positions.is_empty() {
        return Ok(None);
    }
    let v = view(account, feed, dex)?;
    let maintenance = add(
        v.cross_maintenance_margin_used,
        isolated_maintenance(account, &v)?,
        "maintenance total",
    )?;
    if v.margin_summary.account_value >= maintenance {
        return Ok(None);
    }
    let closed: Vec<String> = account
        .positions
        .keys()
        .filter(|coin| dex_of_coin(coin) == dex)
        .cloned()
        .collect();
    let mut realized = Decimal::ZERO;
    for (coin, p) in &account.positions {
        // The facts cover every non-flat position; a flat row contributes no
        // PnL (and has no facts — the view skips flat rows).
        if let Some(facts) = v.facts.get(coin) {
            realized = add(realized, p.unrealized_pnl(facts.mark)?, "realized PnL")?;
        }
    }
    account.positions.retain(|coin, _| dex_of_coin(coin) != dex);
    account.credit_perp(dex, realized, "liquidated balance")?;
    account.settle_unified(feed)?;
    Ok(Some(Liquidation {
        positions_closed: closed,
        account_value: v.margin_summary.account_value,
        maintenance,
    }))
}

/// The isolated positions' maintenance total, from the view's own facts (the
/// cross side is already in `cross_maintenance_margin_used`). A flat isolated
/// row has no facts and contributes zero. Production's waterfall reads the
/// per-leg `facts.maintenance` directly; the account-plane test helper
/// (`liquidate_if_needed`) sums here.
#[cfg(test)]
pub(crate) fn isolated_maintenance(account: &Account, v: &AccountView) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for (coin, p) in &account.positions {
        if p.leverage != LeverageType::Isolated {
            continue;
        }
        if let Some(facts) = v.facts.get(coin) {
            total = add(total, facts.maintenance, "isolated maintenance")?;
        }
    }
    Ok(total)
}

/// What a liquidation moved (for the control response and the metrics).
#[derive(Debug, Clone, Serialize)]
pub struct Liquidation {
    pub positions_closed: Vec<String>,
    pub account_value: Decimal,
    pub maintenance: Decimal,
}

/// The account's mode for `userAbstraction` (unknown users are the caller's
/// business — the sim only answers for accounts it owns).
pub(crate) fn mode_of(account: &Account) -> UserAbstraction {
    account.mode
}

/// The coin's live context for `activeAssetData`'s mark (the full live ctx
/// when the feed has one, else a minimal shape from the composed prices).
pub(crate) fn ctx_of(feed: &MarketFeed, coin: &str) -> Option<AssetCtx> {
    // The feed keeps its contexts by coin name (builder coins included): a
    // direct lookup, never a match on the mark and the oracle (two coins can
    // share both and still carry their own open interest).
    if let Some(ctx) = feed.ctx(coin) {
        return Some(ctx);
    }
    let Prices { mark, oracle } = feed.required_prices(coin)?;
    Some(AssetCtx {
        // No funding source (neither an override nor the ctx cache) means this
        // minimal ctx is not servable: a zero would be a silent lie (the
        // caller — the WS lane — skips the push and retries on the next tick).
        funding: feed.funding(coin)?,
        open_interest: Decimal::ZERO,
        prev_day_px: mark,
        day_ntl_vlm: Decimal::ZERO,
        premium: None,
        oracle_px: oracle,
        mark_px: mark,
        mid_px: None,
        impact_pxs: None,
        day_base_vlm: Decimal::ZERO,
        control_owned: feed.market_is_owned(coin),
        funding_owned: feed.funding_is_owned(coin),
    })
}

/// The address-keyed registry type (shared by the sim state and the API).
pub(crate) type Accounts = BTreeMap<Address, Account>;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sim::{feed_with, feed_with_meta, meta_with, meta_with_table};

    /// The unified account's `tokenToAvailableAfterMaintenance` closes the consumer's
    /// reconciliation identity: `available + maintenance == the collateral
    /// balance` (their hard gate). A standard account serves none.
    /// The unified account's spot collateral is part of the raw balance (the
    /// single USDC figure the docs describe), so it backs perp margin and the
    /// identity stays exact.
    /// The direction predicate: flat is no direction, signs decide (the
    /// reduce-only, fill and cap checks' shared rule).
    /// **The spot bridge's bound is the spot available, not the perp
    /// `withdrawable`.** The live `cf16` recovery shape: 240.510247 free spot
    /// with a 0.000000455 perp wallet. The perp figure bounds a USD-class
    /// transfer, not a spot→EVM bridge; using it refused the whole recovery.
    #[test]
    fn the_spot_bridge_bound_is_the_spot_available_not_the_perp_withdrawable() {
        let feed = feed_with_meta(&[], meta_with_table("BTC", 10));
        let mut account = Account {
            // The `cf16` seed's shape: the perp wallet carries the 0.000000455
            // residue, the spot class the 240.510247 principal. The perp
            // *withdrawable* (the residue) must not bound the spot→EVM
            // bridge; the unified pool (spot + the perp class) does.
            perps: default_perps("0.000000455".parse::<Decimal>().unwrap(), 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        spot_entry(
            &mut account,
            crate::sim::TokenRef {
                index: COLLATERAL_TOKEN,
                coin: "USDC",
            },
        )
        .total = "240.510247".parse().unwrap();
        let bound = spot_bridge_bound(&account, &feed, COLLATERAL_TOKEN)
            .expect("the bound resolves")
            .expect("a unified account carries the spot bound");
        assert_eq!(
            bound,
            "240.510247455".parse::<Decimal>().unwrap(),
            "the pool: the spot principal + the perp residue"
        );
        assert!(
            bound > view(&account, &feed, "").unwrap().withdrawable,
            "the perp withdrawable must not bound the spot bridge"
        );
        // A standard account has no unified spot bound: the balance alone applies.
        account.mode = UserAbstraction::Default;
        assert_eq!(
            spot_bridge_bound(&account, &feed, COLLATERAL_TOKEN).unwrap(),
            None
        );
    }

    /// **A negative perp class reduces the unified pool's withdrawal bound.**
    /// The measured 2026-11-23 drill shape: a 35.818706 spot entry under a
    /// −28.408862 perp class (a realized loss the perp ledger holds until a
    /// class transfer sweeps it) let the enforcement recall the whole spot
    /// entry and strand the loss on the venue's ledger. The pool bound
    /// delivers 7.409844 and the venue ends at zero.
    #[test]
    fn a_negative_perp_class_reduces_the_unified_pool_bound() {
        let feed = feed_with_meta(&[], meta_with_table("BTC", 10));
        let mut account = Account {
            perps: default_perps("-28.408862".parse::<Decimal>().unwrap(), 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        spot_entry(
            &mut account,
            crate::sim::TokenRef {
                index: COLLATERAL_TOKEN,
                coin: "USDC",
            },
        )
        .total = "35.818706".parse().unwrap();
        let bound = spot_bridge_bound(&account, &feed, COLLATERAL_TOKEN)
            .expect("the bound resolves")
            .expect("a unified account carries the pool bound");
        assert_eq!(
            bound,
            "7.409844".parse::<Decimal>().unwrap(),
            "the pool: spot 35.818706 + the perp class −28.408862"
        );
    }

    #[test]
    fn same_direction_treats_flat_as_no_direction() {
        assert!(same_direction(Decimal::ZERO, Decimal::from(3)));
        assert!(same_direction(Decimal::from(2), Decimal::from(3)));
        assert!(same_direction(Decimal::from(-2), Decimal::from(-3)));
        assert!(!same_direction(Decimal::from(2), Decimal::from(-3)));
    }

    /// A resting spot bid reserves collateral without touching the served
    /// available figure. Measured on the venue 2026-11-24 (four unified
    /// accounts with resting spot buys): `available == total` on an account
    /// with only a resting bid, while the served `hold` rises by the
    /// reservation. The reservation still cannot leave: the bridge bound is
    /// `available − reserve`. 250 held, 86.5944 reserved → available 250,
    /// bridge bound 163.4056.
    #[test]
    fn a_resting_spot_bid_is_held_but_not_taken_off_the_available_figure() {
        let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
        let mut account = Account {
            perps: default_perps(Decimal::ZERO, 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        let entry = spot_entry(
            &mut account,
            crate::sim::TokenRef {
                index: COLLATERAL_TOKEN,
                coin: "USDC",
            },
        );
        entry.total = "250".parse().unwrap();
        entry.hold = "86.5944".parse().unwrap();
        assert_eq!(
            available_after_maintenance(&account, &feed).unwrap(),
            vec![(COLLATERAL_TOKEN, "250".parse().unwrap())],
            "the venue does not deduct a spot order's reserve from available"
        );
        assert_eq!(
            spot_bridge_bound(&account, &feed, COLLATERAL_TOKEN).unwrap(),
            Some("163.4056".parse().unwrap()),
            "a reservation cannot be bridged out"
        );
    }

    /// **The unified spot collateral is a separate ledger from the perp
    /// summary.** The committed `clearinghouseState_unified_spot_only.json`
    /// serves `accountValue = 0` beside 2995.67224054 USDC in spot; the
    /// reconciliation is `availableAfterMaintenance + maintenance == the spot
    /// balance`, not a term of the perp identity. Adding spot to the perp
    /// summary double-counted it and made a later spot bridge drive the served
    /// perp equity negative (the live `cf16` recovery).
    #[test]
    fn the_unified_spot_is_a_separate_ledger_from_the_perp_summary() {
        let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
        let mut account = Account {
            perps: default_perps(Decimal::ZERO, 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        spot_entry(
            &mut account,
            crate::sim::TokenRef {
                index: COLLATERAL_TOKEN,
                coin: "USDC",
            },
        )
        .total = "250".parse().unwrap();
        let v = view(&account, &feed, "").unwrap();
        assert_eq!(
            v.margin_summary.total_raw_usd,
            Decimal::ZERO,
            "the perp summary carries only the perp wallet"
        );
        assert_eq!(v.margin_summary.account_value, Decimal::ZERO);
        assert_eq!(
            available_after_maintenance(&account, &feed).unwrap(),
            vec![(COLLATERAL_TOKEN, "250".parse().unwrap())],
            "the spot collateral is served as the spot available"
        );
        // The same account in standard mode: the spot side is not read.
        account.mode = UserAbstraction::Default;
        let v = view(&account, &feed, "").unwrap();
        assert_eq!(v.margin_summary.account_value, Decimal::ZERO);
    }

    /// Portfolio margin is refused by name at the seed patch too: its
    /// cross-asset portfolio (the eligible set, the portfolio-wide available —
    /// measured live on two accounts) is the venue's own accounting, and a
    /// mode whose correctness would depend on the account's future spot
    /// holdings must not enter the state silently. The same patch with
    /// `unifiedAccount` applies.
    #[test]
    fn unified_available_closes_the_reconciliation() {
        let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
        let mut account = Account {
            perps: default_perps(Decimal::ZERO, 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        account.positions.insert(
            "BTC".into(),
            Position {
                szi: Decimal::ONE,
                entry_px: Decimal::from(100),
                leverage: LeverageType::Cross,
                leverage_value: 10,
                margin_used: Decimal::ZERO,
                isolated_margin: Decimal::ZERO,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        account.spot.insert(
            0,
            SpotEntry {
                coin: "USDC".into(),
                total: Decimal::from(50),
                hold: Decimal::ZERO,
                entry_ntl: Decimal::ZERO,
            },
        );
        let rows = available_after_maintenance(&account, &feed).unwrap();
        let available = rows.iter().find(|(t, _)| *t == 0).unwrap().1;
        let v = view(&account, &feed, "").unwrap();
        assert!(v.cross_maintenance_margin_used > Decimal::ZERO);
        assert_eq!(
            available + v.cross_maintenance_margin_used,
            Decimal::from(50)
        );

        account.mode = UserAbstraction::Default;
        assert!(available_after_maintenance(&account, &feed)
            .unwrap()
            .is_empty());
    }

    /// The **served** unified perp summary carries the spot `hold` as cash, so
    /// the consumer's whole (`(spot_total − spot_hold) + perp_account_value`)
    /// is `spot + realized + unrealized` — the real venue's unified equity.
    /// Committed captures pin the shape: spot `161.455092` with hold/perp
    /// `12.955364`, and the `0x75b9` book hold `140.678682` with perp
    /// `−108.417391`. The live `para:SMH` book measured `41.209924` where the
    /// venue equity was `42.4400`: the perp summary omitted its `1.23126`
    /// hold. The triggers keep reading `perp_account_value`.
    #[test]
    fn the_unified_perp_summary_carries_the_spot_hold_as_cash() {
        let feed = feed_with_meta(&[("BTC", "110.0", "110.0")], meta_with_table("BTC", 10));
        let mut account = Account {
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        // The live lane debits an isolated open's margin: 50 spot, and the
        // ledger is 10 short before the position's own value.
        account
            .credit_perp("", Decimal::from(-10), "test isolated debit")
            .unwrap();
        account.positions.insert(
            "BTC".into(),
            Position {
                szi: Decimal::ONE,
                entry_px: Decimal::from(100),
                leverage: LeverageType::Isolated,
                leverage_value: 10,
                margin_used: Decimal::from(10),
                isolated_margin: Decimal::from(10),
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        account.spot.insert(
            COLLATERAL_TOKEN,
            SpotEntry {
                coin: "USDC".into(),
                total: Decimal::from(50),
                hold: Decimal::ZERO,
                entry_ntl: Decimal::ZERO,
            },
        );
        let v = view(&account, &feed, "").unwrap();
        // The perp summary carries the 10 margin plus the 10 unrealized: the
        // real venue's shape.
        assert_eq!(v.margin_summary.account_value, Decimal::from(20));
        // The triggers keep the perp-cash figure (unrealized only).
        assert_eq!(v.perp_account_value, Decimal::from(10));
        // The consumer's whole: post-hold spot 40 + perp 20 = spot + pnl.
        let hold = unified_hold(&account, &feed, COLLATERAL_TOKEN).unwrap();
        assert_eq!(hold, Decimal::from(10));
        assert_eq!(
            Decimal::from(50) - hold + v.margin_summary.account_value,
            Decimal::from(60)
        );
    }

    /// A unified account with `spot` USDC and `ledger` on the default dex.
    fn unified_account(spot: &str, ledger: &str) -> Account {
        let mut account = Account {
            perps: default_perps(ledger.parse().unwrap(), 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        account.spot.insert(
            COLLATERAL_TOKEN,
            SpotEntry {
                coin: "USDC".into(),
                total: spot.parse().unwrap(),
                hold: Decimal::ZERO,
                entry_ntl: Decimal::ZERO,
            },
        );
        account
    }

    /// An isolated position parking `margin` on itself.
    fn isolated_leg(margin: i64) -> Position {
        Position {
            szi: Decimal::ONE,
            entry_px: Decimal::from(100),
            leverage: LeverageType::Isolated,
            leverage_value: 10,
            margin_used: Decimal::from(margin),
            isolated_margin: Decimal::from(margin),
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        }
    }

    /// **A unified account's realized loss and fees are in its spot balance.**
    ///
    /// The two measured shapes (2026-11-25, two flat unified accounts after
    /// their perp was closed at a loss): the ledger kept the loss and the fees
    /// as a negative perp class beside an undiminished spot total, so the
    /// served spot row and the spot-balance precompile read 0.161370578 free
    /// while the venue would release 0.051125898, and a transfer sized from the
    /// row was refused whole. The real venue has one balance: the perp summary
    /// of a flat unified account reads zero and what may leave is the spot
    /// total.
    #[test]
    fn a_unified_accounts_realized_loss_settles_into_its_spot_balance() {
        let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
        // The first book's stored total carried a ninth digit, which USDC does
        // not have: the settled balance is the pool's whole wei.
        for (spot, ledger, pool, settled) in [
            ("0.161370578", "-0.11024468", "0.051125898", "0.05112589"),
            ("0.20446198", "-0.1957002", "0.00876178", "0.00876178"),
        ] {
            let (pool, settled): (Decimal, Decimal) = (pool.parse().unwrap(), settled.parse().unwrap());
            let mut account = unified_account(spot, ledger);
            // The shape before: the pool already bounds what may leave, but the
            // spot row a reader sees does not say so.
            assert_eq!(
                available_after_maintenance(&account, &feed).unwrap(),
                vec![(COLLATERAL_TOKEN, pool)]
            );
            assert_ne!(account.spot[&COLLATERAL_TOKEN].total, settled);

            account.settle_unified(&feed).unwrap();

            assert_eq!(account.spot[&COLLATERAL_TOKEN].total, settled);
            assert_eq!(account.perp_balance(""), Decimal::ZERO);
            let v = view(&account, &feed, "").unwrap();
            assert_eq!(v.margin_summary.account_value, Decimal::ZERO);
            assert_eq!(v.margin_summary.total_raw_usd, Decimal::ZERO);
            assert_eq!(
                available_after_maintenance(&account, &feed).unwrap(),
                vec![(COLLATERAL_TOKEN, settled)],
                "what may leave is the spot total, unchanged by the settlement"
            );
            // Settling again moves nothing.
            account.settle_unified(&feed).unwrap();
            assert_eq!(account.spot[&COLLATERAL_TOKEN].total, settled);
        }
    }

    /// What `spotClearinghouseState` carries for the account's USDC: the row's
    /// `total` and the `tokenToAvailableAfterMaintenance` entry, as wire text.
    fn served_usdc(account: &Account, feed: &MarketFeed) -> (String, String) {
        let body = serde_json::to_value(crate::wire::SpotClearinghouseState {
            balances: served_spot_balances(account, feed).unwrap(),
            token_to_available_after_maintenance: available_after_maintenance(account, feed).unwrap(),
        })
        .unwrap();
        let text = |v: &serde_json::Value| v.as_str().expect("a decimal string").to_string();
        (
            text(&body["balances"][0]["total"]),
            text(&body["tokenToAvailableAfterMaintenance"][0][1]),
        )
    }

    /// **A unified account's USDC is a whole number of wei, and the available
    /// figure is the same number.**
    ///
    /// The measured account (2026-11-26, flat after an enforcement recall): the
    /// stored total was `0.0000004174697557321225879681`. The row served
    /// `total 0.000000417`, the available entry served all 28 digits, the
    /// spot-balance precompile read 41 wei, and the consumer's identity missed
    /// by `0.0000000004697557321226`. The live venue serves both figures at
    /// the token's eight digits (`total 1004.29863968`, available
    /// `987.01150168`).
    ///
    /// **What would break it**: settling the ledger's exact arithmetic into
    /// spot without the wei floor, or serving the available figure from terms
    /// the wire does not carry.
    #[test]
    fn a_unified_balance_is_whole_wei_and_the_available_figure_agrees() {
        let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
        let measured = "0.0000004174697557321225879681";

        // The state as it was stored: even before the pass reaches it, the two
        // figures a reader is given are one number.
        let mut stored = unified_account(measured, "0");
        let (total, available) = served_usdc(&stored, &feed);
        assert_eq!((total.as_str(), available.as_str()), ("0.000000417", "0.000000417"));

        // The pass brings the balance to its wei: 41, what the precompile read.
        assert!(stored.settle_unified(&feed).unwrap());
        assert_eq!(stored.spot[&COLLATERAL_TOKEN].total, "0.00000041".parse().unwrap());
        assert_eq!(served_usdc(&stored, &feed), ("0.00000041".to_string(), "0.00000041".to_string()));
        assert_eq!(unified_closure(&stored, &feed).residual, Decimal::ZERO);
        assert!(!stored.settle_unified(&feed).unwrap(), "a whole balance is left alone");

        // How the fraction arrives: the ledger's exact arithmetic settling in.
        // A profit is credited rounded down; a loss is debited, and the balance
        // after it rounded down — the account never gains a fraction of a wei.
        let mut profit = unified_account("22.6", measured);
        profit.settle_unified(&feed).unwrap();
        assert_eq!(profit.spot[&COLLATERAL_TOKEN].total, "22.60000041".parse().unwrap());
        assert_eq!(profit.perp_balance(""), Decimal::ZERO);
        let mut loss = unified_account("22.6", &format!("-{measured}"));
        loss.settle_unified(&feed).unwrap();
        assert_eq!(loss.spot[&COLLATERAL_TOKEN].total, "22.59999958".parse().unwrap());
        assert_eq!(loss.perp_balance(""), Decimal::ZERO);
        for account in [&profit, &loss] {
            let (total, available) = served_usdc(account, &feed);
            assert_eq!(total, available, "a flat account's available figure is its balance");
            assert_eq!(unified_closure(account, &feed).residual, Decimal::ZERO);
        }

        // A resting order's reserve is not cut into.
        let mut reserved = unified_account("4.000000019", "0");
        reserved.spot.get_mut(&COLLATERAL_TOKEN).unwrap().hold = "4.000000015".parse().unwrap();
        assert!(!reserved.settle_unified(&feed).unwrap());
        assert_eq!(reserved.spot[&COLLATERAL_TOKEN].total, "4.000000019".parse().unwrap());
    }

    /// **The identity closes on an account whose balance gives it no
    /// tolerance**: spot at zero under a perp deficit the balance could not
    /// pay. The consumer's tolerance is a fraction of the balance, so here it
    /// is nothing, and the available figure must be the served deficit itself —
    /// summed from the exact ledger it differed from the served `accountValue`
    /// by the digits the wire drops.
    #[test]
    fn the_available_figure_of_an_under_water_account_is_the_served_deficit() {
        let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
        let mut account = unified_account("0.05", "-0.2000000004697557321226");
        account.settle_unified(&feed).unwrap();
        assert_eq!(account.spot[&COLLATERAL_TOKEN].total, Decimal::ZERO);
        let deficit: Decimal = "-0.1500000004697557321226".parse().unwrap();
        assert_eq!(account.perp_balance(""), deficit, "the unpaid part stays, whole");

        let served_value = decimal_nano::served(view(&account, &feed, "").unwrap().margin_summary.account_value);
        assert_eq!(served_value, "-0.15".parse().unwrap());
        assert_eq!(
            available_after_maintenance(&account, &feed).unwrap(),
            vec![(COLLATERAL_TOKEN, served_value)]
        );
        assert_eq!(unified_closure(&account, &feed).residual, Decimal::ZERO);
    }

    /// The settlement runs in both directions and never invents a balance: a
    /// realized profit is credited, a loss larger than the spot balance leaves
    /// the unpaid part as the perp deficit the waterfall reads, and a resting
    /// spot order's reserve is not spent.
    #[test]
    fn the_unified_settlement_credits_a_profit_and_keeps_an_unpayable_deficit() {
        let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));

        let mut profit = unified_account("5", "2.5");
        profit.settle_unified(&feed).unwrap();
        assert_eq!(profit.spot[&COLLATERAL_TOKEN].total, "7.5".parse().unwrap());
        assert_eq!(profit.perp_balance(""), Decimal::ZERO);

        let mut under_water = unified_account("0.05", "-0.2");
        under_water.settle_unified(&feed).unwrap();
        assert_eq!(under_water.spot[&COLLATERAL_TOKEN].total, Decimal::ZERO);
        assert_eq!(under_water.perp_balance(""), "-0.15".parse().unwrap());

        let mut reserved = unified_account("10", "-8");
        reserved.spot.get_mut(&COLLATERAL_TOKEN).unwrap().hold = Decimal::from(4);
        reserved.settle_unified(&feed).unwrap();
        assert_eq!(reserved.spot[&COLLATERAL_TOKEN].total, Decimal::from(4));
        assert_eq!(reserved.perp_balance(""), Decimal::from(-2));

        // No spot row at all: nothing to pay from, and none is created.
        let mut no_spot = Account {
            perps: default_perps(Decimal::from(-1), 0),
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        no_spot.settle_unified(&feed).unwrap();
        assert!(no_spot.spot.is_empty());
        assert_eq!(no_spot.perp_balance(""), Decimal::from(-1));
    }

    /// An isolated leg's margin is parked on its position and is still inside
    /// the spot total (the docs' ratio: `available = spotTotal −
    /// isolatedMargin`), so the ledger rests at minus that margin and only
    /// what the dex realized beyond it settles.
    #[test]
    fn the_unified_settlement_leaves_an_isolated_legs_margin_where_it_is() {
        let feed = feed_with_meta(&[("BTC", "100.0", "100.0")], meta_with_table("BTC", 10));
        let mut account = unified_account("50", "-10");
        account.positions.insert("BTC".into(), isolated_leg(10));
        account.settle_unified(&feed).unwrap();
        assert_eq!(account.spot[&COLLATERAL_TOKEN].total, Decimal::from(50));
        assert_eq!(account.perp_balance(""), Decimal::from(-10));

        // A fee of 3 on top of the parked margin: the fee settles, the margin stays.
        *account.perp_balance_mut("") = Decimal::from(-13);
        account.settle_unified(&feed).unwrap();
        assert_eq!(account.spot[&COLLATERAL_TOKEN].total, Decimal::from(47));
        assert_eq!(account.perp_balance(""), Decimal::from(-10));
    }

    /// A standard account's ledgers are its balances: nothing moves.
    #[test]
    fn a_standard_accounts_ledgers_are_not_settled_into_spot() {
        let feed = feed_with_meta(&[("HYPE", "61.66", "61.66")], meta_with_table("HYPE", 10));
        for mode in [UserAbstraction::Default, UserAbstraction::Disabled] {
            for ledger in ["-0.11024468", "3"] {
                let mut account = unified_account("0.161370578", ledger);
                account.mode = mode;
                account.settle_unified(&feed).unwrap();
                assert_eq!(
                    account.spot[&COLLATERAL_TOKEN].total,
                    "0.161370578".parse().unwrap()
                );
                assert_eq!(account.perp_balance(""), ledger.parse().unwrap());
            }
        }
    }

    /// The served unified summary carries a **cross** position's margin too,
    /// not only an isolated one. After a mode switch the cash is on spot and
    /// the perp summary is `hold + unrealized`; an isolated-only add served
    /// unrealized alone and the consumer's whole lost the whole margin.
    /// Pinned on the live measurement (2026-11-22): spot `294.76203024`, hold
    /// `290.99832`, perp `−9.0528` made the consumer read `−5.29` for an
    /// account whose equity was `285.71`.
    #[test]
    fn the_unified_perp_summary_carries_a_cross_margin_too() {
        let feed = feed_with_meta(&[("BTC", "105.0", "105.0")], meta_with_table("BTC", 10));
        let mut account = Account {
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        // The switch folded the perp cash into spot: the ledger is empty and
        // the position's margin is held on the spot token.
        account.positions.insert(
            "BTC".into(),
            Position {
                szi: Decimal::ONE,
                entry_px: Decimal::from(100),
                leverage: LeverageType::Cross,
                leverage_value: 10,
                margin_used: Decimal::from(10),
                isolated_margin: Decimal::ZERO,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        account.spot.insert(
            COLLATERAL_TOKEN,
            SpotEntry {
                coin: "USDC".into(),
                total: Decimal::from(50),
                hold: Decimal::from(10),
                entry_ntl: Decimal::ZERO,
            },
        );
        let v = view(&account, &feed, "").unwrap();
        assert_eq!(
            v.margin_summary.account_value,
            Decimal::from(15),
            "the held margin (10) plus the unrealized pnl (5)"
        );
        assert_eq!(
            v.perp_account_value,
            Decimal::from(5),
            "the order lane keeps the perp-cash figure (unrealized only)"
        );
        let hold = unified_hold(&account, &feed, COLLATERAL_TOKEN).unwrap();
        assert_eq!(hold, Decimal::from(10));
        assert_eq!(
            Decimal::from(50) - hold + v.margin_summary.account_value,
            Decimal::from(55),
            "the consumer's whole is spot + pnl, not spot − margin + pnl"
        );
    }

    /// Maintenance is never fabricated: no meta is warming, an unknown asset
    /// or a zero max leverage is a named refusal — not a zero rate that would
    /// let the liquidation check skip a shortfall.
    #[test]
    fn maintenance_requires_the_live_meta() {
        let err = maintenance_tiers("BTC", None).unwrap_err();
        assert!(matches!(err, crate::error::Error::Warming), "{err}");
        let meta = meta_with("ETH", 10);
        let err = maintenance_tiers("BTC", Some(&meta)).unwrap_err();
        assert!(matches!(err, crate::error::Error::NotFound { .. }), "{err}");
        let zero = meta_with("BTC", 0);
        let err = maintenance_tiers("BTC", Some(&zero)).unwrap_err();
        assert!(matches!(err, crate::error::Error::NotFound { .. }), "{err}");
        let meta = meta_with("BTC", 10);
        assert_eq!(
            maintenance_tiers("BTC", Some(&meta)).unwrap()[0].rate,
            Decimal::new(5, 2),
            "1 / (2 * 10x)"
        );
    }

    /// A liquidation denominator of zero has no price: refused by name, never
    /// answered with the mark (which would look like a valid liquidation).
    #[test]
    fn a_zero_liquidation_denominator_is_refused() {
        let tiers = [MaintenanceTier {
            lower_bound: Decimal::ZERO,
            max_leverage: 1,
            rate: Decimal::ONE,
            deduction: Decimal::ZERO,
        }];
        let err = solve_liquidation_px(&LiquidationLeg {
            tiers: &tiers,
            equity: Decimal::ONE,
            other_maintenance: Decimal::ZERO,
            direction: Direction::Long,
            size: Decimal::ONE,
            mark: Decimal::from(100),
        })
        .unwrap_err();
        assert!(matches!(err, Error::DivideByZero { .. }), "{err}");
    }

    /// A zero-size position is a closed one: the served state drops the row
    /// (the consumer's flat-rows-dropped gate), while the internal map may keep it
    /// until a mutation clears it.
    #[test]
    fn flat_rows_are_dropped_from_the_served_state() {
        let feed = feed_with(&[("BTC", "100", "100")]);
        let mut account = Account {
            perps: default_perps(Decimal::from(10), 0),
            ..Account::default()
        };
        account.positions.insert(
            "BTC".into(),
            Position {
                szi: Decimal::ZERO,
                entry_px: Decimal::from(100),
                leverage: LeverageType::Cross,
                leverage_value: 10,
                margin_used: Decimal::ZERO,
                isolated_margin: Decimal::ZERO,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        let s = clearinghouse(&account, &feed, "", 1).unwrap();
        assert!(s.asset_positions.is_empty(), "flat row served");
        assert_eq!(s.margin_summary.account_value, Decimal::from(10));
    }

    /// An empty account is never "below maintenance" (negative equity is a
    /// state the venue reports, not a repeated liquidation).
    #[test]
    fn empty_account_never_liquidates() {
        let feed = feed_with(&[("BTC", "50", "50")]);
        let mut account = Account {
            perps: default_perps(Decimal::from(-100), 0),
            ..Account::default()
        };
        assert!(liquidate_if_needed(&mut account, &feed, "")
            .unwrap()
            .is_none());
    }

    /// Below maintenance, the position closes at the mark and the balance
    /// becomes the account value.
    #[test]
    fn liquidation_closes_at_the_mark() {
        let feed = feed_with_meta(&[("BTC", "50", "50")], meta_with_table("BTC", 10));
        let mut account = Account {
            perps: default_perps(Decimal::from(1), 0), // tiny balance
            ..Account::default()
        };
        account.positions.insert(
            "BTC".into(),
            Position {
                szi: Decimal::ONE,
                entry_px: Decimal::from(100), // deep loss: uPnL = −50
                leverage: LeverageType::Cross,
                leverage_value: 10,
                margin_used: Decimal::from(10),
                isolated_margin: Decimal::ZERO,
                funding_all_time: Decimal::ZERO,
                funding_since_open: Decimal::ZERO,
                funding_since_change: Decimal::ZERO,
            },
        );
        // accountValue = 1 − 50 = −49; maintenance = 50·1/(2·10) = 2.5 → liquidate.
        let liq = liquidate_if_needed(&mut account, &feed, "")
            .unwrap()
            .expect("liquidated");
        assert_eq!(liq.positions_closed, vec!["BTC"]);
        assert!(account.positions.is_empty());
        assert_eq!(
            account.perp_balance(""),
            Decimal::from(1) - Decimal::from(50)
        );
    }

    /// The isolated liquidation price follows the exact formula.
    #[test]
    fn isolated_liquidation_price_formula() {
        let szi = Decimal::new(335, 4); // 0.0335
        let margin = Decimal::new(4_967_826, 6);
        let mark = Decimal::new(29859, 1);
        let rate = Decimal::ONE / Decimal::from(2 * 50); // tier: 50x → l = 1/100
        let tiers = [MaintenanceTier {
            lower_bound: Decimal::ZERO,
            max_leverage: 50,
            rate,
            deduction: Decimal::ZERO,
        }];
        let liq = solve_liquidation_px(&LiquidationLeg {
            tiers: &tiers,
            equity: margin,
            other_maintenance: Decimal::ZERO,
            direction: Direction::Long,
            size: szi,
            mark,
        })
        .unwrap()
        .expect("a long with this margin liquidates");
        // Long: mark − (margin − |size|·mark·l)/size/(1 − l). The docs' live
        // example is 2866.26936529; the old formula (no maintenance
        // subtraction) gave 2836.1087743102668475802804161.
        let maintenance = szi * mark * rate;
        let expected = mark - (margin - maintenance) / szi / (Decimal::ONE - rate);
        assert!(
            (liq - expected).abs() < Decimal::new(1, 18),
            "{liq} vs {expected}"
        );
        // The docs' figure, to the precision of their rounded inputs.
        assert_eq!(liq.round_dp(3), Decimal::new(2_866_269, 3));
    }

    /// The served terms of a unified account's USDC pool, as the consumer
    /// reads them (`daloc-client::margin_venue::reconcile_unified`).
    pub(crate) struct Closure {
        /// `available + Σ (crossMaintenanceMarginUsed + Σ isolated marginUsed)
        /// − ((spot total − spot hold) + spot order reserve + Σ
        /// marginSummary.accountValue)`, **each term the number the wire
        /// carries** ([`decimal_nano::served`]): what the consumer computes,
        /// and exactly zero.
        pub(crate) residual: Decimal,
        /// The consumer's whole: `(spot total − spot hold) + Σ accountValue`.
        pub(crate) whole: Decimal,
        /// The money: spot total + perp cash (ledgers + isolated margins) + uPnL.
        pub(crate) money: Decimal,
        pub(crate) hold: Decimal,
        pub(crate) total: Decimal,
        pub(crate) available: Decimal,
        /// The largest `|accountValue − crossAccountValue − Σ isolated
        /// marginUsed|` over the dexes (the venue's own summary split).
        pub(crate) split_gap: Decimal,
    }

    pub(crate) fn unified_closure(account: &Account, feed: &MarketFeed) -> Closure {
        let entry = account.spot.get(&COLLATERAL_TOKEN).expect("a USDC entry");
        let hold = served_hold(account, feed, entry, COLLATERAL_TOKEN).unwrap();
        let available = available_after_maintenance(account, feed)
            .unwrap()
            .into_iter()
            .find(|(t, _)| *t == COLLATERAL_TOKEN)
            .expect("a unified account serves the USDC available")
            .1;
        let (mut values, mut split_gap) = (Decimal::ZERO, Decimal::ZERO);
        let (mut served_values, mut served_requirement) = (Decimal::ZERO, Decimal::ZERO);
        let wire = decimal_nano::served;
        let mut money = entry.total;
        for dex in account.dexs_with_activity() {
            let s = clearinghouse(account, feed, &dex, 1).unwrap();
            assert!(identity_holds(&s), "the perp identity on dex `{dex}`");
            let isolated: Decimal = s
                .asset_positions
                .iter()
                .filter(|r| r.position.leverage.kind == LeverageType::Isolated)
                .map(|r| r.position.margin_used)
                .sum();
            values += s.margin_summary.account_value;
            served_values += wire(s.margin_summary.account_value);
            served_requirement += wire(s.cross_maintenance_margin_used)
                + s.asset_positions
                    .iter()
                    .filter(|r| r.position.leverage.kind == LeverageType::Isolated)
                    .map(|r| wire(r.position.margin_used))
                    .sum::<Decimal>();
            split_gap = split_gap.max(
                (s.margin_summary.account_value - s.cross_margin_summary.account_value - isolated).abs(),
            );
            money += account.perp_balance(&dex)
                + s.asset_positions.iter().map(|r| r.position.unrealized_pnl).sum::<Decimal>();
        }
        money += account.positions.values().map(|p| p.isolated_margin).sum::<Decimal>();
        let whole = entry.total - hold + values;
        // The money check is in exact terms; the identity is the wire's.
        let served_pool = wire(entry.total) - wire(hold) + entry.hold + served_values;
        Closure {
            residual: available + served_requirement - served_pool,
            whole,
            money,
            hold,
            total: entry.total,
            available,
            split_gap,
        }
    }

    /// The default dex (`BTC`, `HYPE`) and a USDC builder dex (`xyz`), each
    /// coin at its given mark.
    fn pool_feed(marks: &[(&str, &str)]) -> MarketFeed {
        let feed = MarketFeed::memory(Vec::new());
        let now = crate::now_ms();
        feed.put_meta(crate::sim::meta_of(&[("BTC", 10), ("HYPE", 10)]), now);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), now);
        for (coin, px) in marks {
            feed.put_ctx((*coin).to_string(), crate::wire::test_ctx(px, px), now);
        }
        feed
    }

    /// A position as the order lane leaves it: margin `|szi|·entry/leverage`,
    /// parked on the leg (`isolated_margin`) when isolated.
    fn leg(szi: &str, entry: &str, leverage: LeverageType, value: u32) -> Position {
        let (szi, entry_px): (Decimal, Decimal) = (szi.parse().unwrap(), entry.parse().unwrap());
        let margin = szi.abs() * entry_px / Decimal::from(value);
        Position {
            szi,
            entry_px,
            leverage,
            leverage_value: value,
            margin_used: margin,
            isolated_margin: if leverage == LeverageType::Isolated { margin } else { Decimal::ZERO },
            funding_all_time: Decimal::ZERO,
            funding_since_open: Decimal::ZERO,
            funding_since_change: Decimal::ZERO,
        }
    }

    fn unified(spot: &str, ledgers: &[(&str, &str)], legs: Vec<(&str, Position)>) -> Account {
        let mut account = Account {
            mode: UserAbstraction::UnifiedAccount,
            ..Account::default()
        };
        for (dex, balance) in ledgers {
            *account.perp_balance_mut(dex) = balance.parse().unwrap();
        }
        for (coin, p) in legs {
            account.positions.insert(coin.to_string(), p);
        }
        spot_entry(
            &mut account,
            crate::sim::TokenRef {
                index: COLLATERAL_TOKEN,
                coin: "USDC",
            },
        )
        .total = spot.parse().unwrap();
        account
    }

    fn assert_closes(name: &str, c: &Closure) {
        let tolerance = Decimal::new(1, 12);
        assert_eq!(c.residual, Decimal::ZERO, "{name}: the identity over the served terms is exact");
        assert!((c.whole - c.money).abs() <= tolerance, "{name}: whole {} vs money {}", c.whole, c.money);
        assert!(c.hold >= Decimal::ZERO && c.hold <= c.total, "{name}: hold {} outside [0, {}]", c.hold, c.total);
        assert!(c.split_gap <= tolerance, "{name}: summary split gap {}", c.split_gap);
    }

    /// **The measured `0xc86c` book (2026-11-24).** A unified account holding
    /// an isolated 3x HYPE short (`szi −0.17`, entry `62.711`), its ledger
    /// `−3.608214152` after the isolated open debited a ledger the unified
    /// switch had emptied, spot USDC `32.28201204`. The sim served hold `0.0`
    /// (the short's sale proceeds read as perp cash), cross `−3.608214152`,
    /// and `tokenToAvailableAfterMaintenance` `25.026674554833` — the isolated
    /// margin excluded twice and so the consumer's identity missing by
    /// `−3.647123333` on every poll.
    #[test]
    fn the_measured_unified_isolated_short_closes_the_pool_identity() {
        let feed = pool_feed(&[("HYPE", "62.161")]);
        let account = unified(
            "32.28201204",
            &[("", "-3.608214152")],
            vec![("HYPE", leg("-0.17", "62.711", LeverageType::Isolated, 3))],
        );
        let s = clearinghouse(&account, &feed, "", 1).unwrap();
        let row = &s.asset_positions[0].position;
        assert_eq!(row.margin_used.round_dp(9), "3.647123333".parse().unwrap(), "the measured row");
        let c = unified_closure(&account, &feed);
        assert_closes("0xc86c", &c);
        let margin = "10.66087".parse::<Decimal>().unwrap() / Decimal::from(3);
        assert_eq!(c.hold, margin, "the short's whole margin is held on spot, not 0");
        // Before: 0.038909182 (ledger + isolated equity). Now the held margin too.
        let unrealized: Decimal = "0.0935".parse().unwrap();
        assert_eq!(
            s.margin_summary.account_value.round_dp(18),
            ("-3.608214152".parse::<Decimal>().unwrap() + margin + unrealized + c.hold).round_dp(18),
            "the perp summary carries the held margin"
        );
        assert_eq!(
            s.cross_margin_summary.account_value.round_dp(9),
            "-0.054590819".parse().unwrap(),
            "the cross leg is the ledger's own debt (funding/fees), not minus the isolated margin"
        );
        // Spot + the ledger, the isolated equity leaving once: 28.673797888 in
        // exact terms. The served figure is summed from the served terms, so it
        // is that to the wire's last digit; the bound the venue moves money
        // against is the exact one.
        let pool: Decimal = "28.673797888".parse().unwrap();
        assert_eq!(c.available, "28.673797889".parse().unwrap());
        assert_eq!(
            spot_bridge_bound(&account, &feed, COLLATERAL_TOKEN).unwrap().map(|b| b.round_dp(12)),
            Some(pool),
            "a rounding never adds to what may leave"
        );
    }

    /// **A unified cross short** (the cash folded to spot, ledger 0): the
    /// margin is held on spot — the short's proceeds are its liability, not
    /// cash — and the cross unrealized pnl is part of the available figure.
    #[test]
    fn a_unified_cross_short_holds_its_margin_and_closes_the_pool_identity() {
        let feed = pool_feed(&[("BTC", "95")]);
        let account = unified("100", &[], vec![("BTC", leg("-1", "100", LeverageType::Cross, 10))]);
        let c = unified_closure(&account, &feed);
        assert_closes("cross short", &c);
        assert_eq!(c.hold, Decimal::from(10));
        assert_eq!(c.whole, Decimal::from(105), "spot 100 + uPnL 5");
        let maintenance = clearinghouse(&account, &feed, "", 1).unwrap().cross_maintenance_margin_used;
        assert_eq!(c.available, Decimal::from(105) - maintenance);
    }

    /// Every other measured shape closes too: cross long on positive cash,
    /// isolated long, a mixed book across the default dex and a USDC builder
    /// dex, both flat books of the 2026-11-23 measurements, a negative ledger
    /// under a long, and a hold the spot balance bounds.
    #[test]
    fn every_unified_book_shape_closes_the_pool_identity() {
        for (name, account, feed, hold) in unified_book_shapes() {
            let c = unified_closure(&account, &feed);
            assert_closes(name, &c);
            assert_eq!(c.hold, hold, "{name}: the spot-held margin");
        }
        // The flat books' wholes are the measured ones.
        let flat = unified("25.636991", &[("", "-0.02834862")], vec![]);
        assert_eq!(unified_closure(&flat, &pool_feed(&[])).whole, "25.60864238".parse().unwrap());
        let flat = unified("1.27764947", &[("", "0.01456802")], vec![]);
        assert_eq!(unified_closure(&flat, &pool_feed(&[])).whole, "1.29221749".parse().unwrap());
    }

    /// The shapes: `(name, account, feed at the marks, expected served hold)`.
    #[allow(clippy::too_many_lines, reason = "a data table: one row per measured book shape")]
    fn unified_book_shapes() -> Vec<(&'static str, Account, MarketFeed, Decimal)> {
        vec![
            (
                "cross long, positive cash",
                unified("100", &[("", "4")], vec![("BTC", leg("1", "100", LeverageType::Cross, 10))]),
                pool_feed(&[("BTC", "90")]),
                Decimal::from(6),
            ),
            (
                "isolated long",
                unified("50", &[("", "-10")], vec![("BTC", leg("1", "100", LeverageType::Isolated, 10))]),
                pool_feed(&[("BTC", "110")]),
                Decimal::from(10),
            ),
            (
                "isolated short, cash covers",
                unified("50", &[("", "30")], vec![("HYPE", leg("-2", "50", LeverageType::Isolated, 5))]),
                pool_feed(&[("HYPE", "55")]),
                Decimal::ZERO,
            ),
            (
                "mixed, two dexes",
                unified(
                    "500",
                    &[("", "-15"), ("xyz", "3")],
                    vec![
                        ("BTC", leg("1", "100", LeverageType::Cross, 10)),
                        ("HYPE", leg("-2", "50", LeverageType::Isolated, 5)),
                        ("xyz:TSLA", leg("-1", "200", LeverageType::Cross, 10)),
                    ],
                ),
                pool_feed(&[("BTC", "105"), ("HYPE", "48"), ("xyz:TSLA", "210")]),
                // default: 30 margin, wallet 5 → 25; xyz: 20 margin, wallet 3 → 17.
                Decimal::from(42),
            ),
            (
                "flat after a round trip",
                unified("25.636991", &[("", "-0.02834862")], vec![]),
                pool_feed(&[]),
                Decimal::ZERO,
            ),
            (
                "flat, positive perp cash",
                unified("1.27764947", &[("", "0.01456802")], vec![]),
                pool_feed(&[]),
                Decimal::ZERO,
            ),
            (
                "negative ledger under a long",
                unified("80", &[("", "-30")], vec![("BTC", leg("2", "100", LeverageType::Cross, 10))]),
                pool_feed(&[("BTC", "97")]),
                Decimal::from(20),
            ),
            (
                "hold bounded by the spot balance",
                unified("2", &[], vec![("BTC", leg("-1", "100", LeverageType::Cross, 10))]),
                pool_feed(&[("BTC", "100")]),
                Decimal::from(2),
            ),
        ]
    }

    #[test]
    fn ctx_of_needs_a_funding_source() {
        // A price override owns mark+oracle over an empty cache: the prices
        // compose, but no funding exists anywhere — the minimal ctx is not
        // servable (a zero would be a silent lie), so the WS lane skips the
        // push and retries on the next tick.
        use crate::feed::PriceOverride;
        let feed = MarketFeed::memory(Vec::new());
        feed.own_price(
            "BTC",
            PriceOverride {
                mark: Decimal::from(100),
                oracle: Decimal::from(101),
            },
        )
        .unwrap();
        assert!(ctx_of(&feed, "BTC").is_none());
        // With a funding source the ctx serves (the crash-lane shape: the
        // override wins over the absent cache).
        feed.own_funding("BTC", Decimal::new(125, 7), None).unwrap();
        let ctx = ctx_of(&feed, "BTC").unwrap();
        assert_eq!(ctx.funding, Decimal::new(125, 7));
        assert_eq!(ctx.mark_px, Decimal::from(100));
        assert_eq!(ctx.oracle_px, Decimal::from(101));
    }
}
