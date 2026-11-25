//! What the arbitrageur reports: a move's outcome (the control route's answer
//! and the swap's log line) and the status document `GET /control/arbitrage`
//! serves — the pools, where each stands against its reference, the holds on
//! them and the account's inventory. `make substrate-attest` and
//! `make price-status` read it.
use super::{math, reference, Arbitrageur, Hold, Pool, Resolved, Token};
use alloy_primitives::{Address, U256};
use diorama_config::ScenarioPool;
use rust_decimal::Decimal;
use serde::Serialize;
use std::sync::PoisonError;

/// One pool move: where the pool was, where it was sent, where it is.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Move {
    pub asset: String,
    pub pool: Address,
    /// `false`: the pool was already at the target and nothing was sent.
    pub swapped: bool,
    pub price_before: Decimal,
    /// The price the pool was sent to (the reference, or a scenario's price).
    pub target: Decimal,
    pub price_after: Decimal,
    /// The input the swap consumed, in whole tokens.
    pub amount_in: String,
    pub token_in: Address,
    pub at_ms: u64,
}

impl Move {
    pub(super) fn already_there(pool: &Pool, target: Decimal, sqrt: U256) -> Self {
        let price = math::price_at(sqrt, pool.orientation).map_or(target, shown);
        Self {
            asset: pool.row.asset.clone(),
            pool: pool.row.pool,
            swapped: false,
            price_before: price,
            target,
            price_after: price,
            amount_in: "0".to_string(),
            token_in: Address::ZERO,
            at_ms: crate::now_ms(),
        }
    }

    /// A sent swap: the `(before, after)` pool words and the `(token, amount)`
    /// it spent.
    pub(super) fn swapped(
        pool: &Pool,
        target: Decimal,
        sqrt: (U256, U256),
        spent: (Token, U256),
    ) -> Self {
        let price = |sqrt| math::price_at(sqrt, pool.orientation).map(shown).unwrap_or_default();
        Self {
            asset: pool.row.asset.clone(),
            pool: pool.row.pool,
            swapped: true,
            price_before: price(sqrt.0),
            target,
            price_after: price(sqrt.1),
            amount_in: whole(spent.1, spent.0.decimals),
            token_in: spent.0.address,
            at_ms: crate::now_ms(),
        }
    }
}

/// The digits a pool price is shown at (a line an operator reads; the
/// arithmetic keeps all eighteen).
const SHOWN_DP: u32 = 8;

/// A price or a gap as it is shown: eight digits, no trailing zeros.
pub(super) fn shown(value: Decimal) -> Decimal {
    value.round_dp(SHOWN_DP).normalize()
}

/// A raw token amount in whole tokens, exactly (`1500000` at 6 decimals is
/// `1.5`).
pub(super) fn whole(raw: U256, decimals: u8) -> String {
    let digits = raw.to_string();
    let places = usize::from(decimals);
    let padded = format!("{digits:0>width$}", width = places + 1);
    let (int, frac) = padded.split_at(padded.len() - places);
    let frac = frac.trim_end_matches('0');
    if frac.is_empty() {
        int.to_string()
    } else {
        format!("{int}.{frac}")
    }
}

/// A live hold, as served.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct HoldStatus {
    pub until_ms: u64,
    pub seconds_left: u64,
    pub reason: String,
}

impl HoldStatus {
    pub(super) fn of(hold: &Hold, now_ms: u64) -> Self {
        Self {
            until_ms: hold.until_ms,
            seconds_left: hold.until_ms.saturating_sub(now_ms) / 1_000,
            reason: hold.reason.clone(),
        }
    }
}

/// `GET /control/arbitrage`.
#[derive(Debug, Serialize)]
pub(crate) struct Status {
    pub account: Address,
    pub interval_ms: u64,
    /// Why the table could not be read against the chain, when it could not
    /// (then `pools` carries the rows without the chain's side).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
    pub pools: Vec<PoolStatus>,
    pub inventory: Vec<InventoryStatus>,
}

/// One declared pool.
#[derive(Debug, Serialize)]
pub(crate) struct PoolStatus {
    pub asset: String,
    pub pool: Address,
    /// The venue market the pool is held to.
    pub reference_market: String,
    /// Whether the passes keep it (`arbitrage` in the table).
    pub arbitrage: bool,
    /// `held` (a scenario's hold), `off` (not kept), `silent` (no live
    /// reference), `inside` / `outside` (its own fee band), `unread`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_pips: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<Decimal>,
    /// `price / reference − 1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldStatus>,
    /// The standing fault or silence the passes last reported for the pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_move: Option<Move>,
}

/// One stock row beside what the account holds.
#[derive(Debug, Serialize)]
pub(crate) struct InventoryStatus {
    pub token: Address,
    /// Whole tokens; absent when the balance could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
    /// The declared stock, whole tokens.
    pub stock: String,
}

/// Where a pool stands against the venue right now.
struct Standing {
    price: Option<Decimal>,
    reference: Option<Decimal>,
    gap: Option<Decimal>,
    outside: bool,
}

impl Arbitrageur {
    /// The status document. It never fails as a whole: what could not be read
    /// is absent and named, because the reader is the pass that asks whether
    /// the pools have a writer.
    pub(crate) async fn status(&self, now_ms: u64) -> Status {
        let (resolved, fault) = match self.resolved().await {
            Ok(resolved) => (Some(resolved), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let mut pools = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let pool = resolved.and_then(|r| r.pools.iter().find(|p| p.row.pool == row.pool));
            pools.push(self.pool_status(row, pool, now_ms).await);
        }
        Status {
            account: self.account,
            interval_ms: u64::try_from(self.interval.as_millis()).unwrap_or(u64::MAX),
            fault,
            pools,
            inventory: self.inventory(resolved).await,
        }
    }

    async fn pool_status(
        &self,
        row: &ScenarioPool,
        pool: Option<&Pool>,
        now_ms: u64,
    ) -> PoolStatus {
        let hold = self.held(row, now_ms).map(|hold| HoldStatus::of(&hold, now_ms));
        let standing = match pool {
            Some(pool) => Some(self.standing(pool, now_ms).await),
            None => None,
        };
        let state = match (&hold, &standing) {
            (Some(_), _) => "held",
            (None, _) if !row.arbitrage => "off",
            (None, Some(s)) if s.reference.is_none() => "silent",
            (None, Some(s)) if s.price.is_none() => "unread",
            (None, Some(s)) if s.outside => "outside",
            (None, Some(_)) => "inside",
            (None, None) => "unread",
        };
        let said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        let moves = self.moves.lock().unwrap_or_else(PoisonError::into_inner);
        PoolStatus {
            asset: row.asset.clone(),
            pool: row.pool,
            reference_market: row.reference.clone(),
            arbitrage: row.arbitrage,
            state,
            fee_pips: pool.map(|pool| pool.fee_pips),
            price: standing.as_ref().and_then(|s| s.price),
            reference: standing.as_ref().and_then(|s| s.reference),
            gap: standing.as_ref().and_then(|s| s.gap),
            hold,
            said: said.get(&row.pool).cloned(),
            last_move: moves.get(&row.pool).cloned(),
        }
    }

    async fn standing(&self, pool: &Pool, now_ms: u64) -> Standing {
        let reference = reference(&self.feed, &pool.row.reference, now_ms);
        let price = match self.chain.sqrt_price(pool.row.pool).await {
            Ok(sqrt) => math::price_at(sqrt, pool.orientation),
            Err(_) => None,
        };
        let gap = match (price, reference) {
            (Some(price), Some(reference)) => math::gap(price, reference),
            _ => None,
        };
        Standing {
            price: price.map(shown),
            reference,
            gap: gap.map(shown),
            outside: gap.is_some_and(|gap| math::outside_band(gap, pool.fee_pips)),
        }
    }

    async fn inventory(&self, resolved: Option<&Resolved>) -> Vec<InventoryStatus> {
        let mut rows = Vec::with_capacity(self.stock_rows.len());
        for row in &self.stock_rows {
            let decimals = resolved.and_then(|r| r.decimals.get(&row.token).copied());
            let balance = match decimals {
                Some(decimals) => self
                    .chain
                    .balance(row.token)
                    .await
                    .ok()
                    .map(|raw| whole(raw, decimals)),
                None => None,
            };
            rows.push(InventoryStatus {
                token: row.token,
                balance,
                stock: row.amount.to_string(),
            });
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::whole;
    use alloy_primitives::U256;

    #[test]
    fn a_raw_amount_reads_in_whole_tokens() {
        assert_eq!(whole(U256::from(14_146_271_607u64), 6), "14146.271607");
        assert_eq!(whole(U256::from(1_500_000u64), 6), "1.5");
        assert_eq!(whole(U256::from(5u64), 6), "0.000005");
        assert_eq!(whole(U256::ZERO, 18), "0");
        assert_eq!(whole(U256::from(7u64), 0), "7");
        assert_eq!(
            whole(U256::from(229_065_335_613_129_022_219u128), 18),
            "229.065335613129022219"
        );
    }
}
