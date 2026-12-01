//! `config/scenario.toml` — the scenario table: where one asset's price lives
//! on each plane of the harness, and who writes the chain-999 pools.
//!
//! Two readers, one file: `scripts/price.sh` (the scenario verb) reads the
//! asset rows, and the venue simulator reads the chain-999 rows — the swap
//! router and quoter, the arbitrageur's account and stock, and the pool each
//! asset row names — so the pool's standing writer is declared where the
//! scenario verb that moves the same pool is declared.
//!
//! The typed loader is the gate: an unknown key is an error at every level,
//! and a pool row must say whether the arbitrageur keeps it (`arbitrage`),
//! which venue market it is held to (`venue`), and which of the pool's tokens
//! is the asset (`token_999`). A pool nobody declared a writer for cannot be
//! expressed.
use crate::ConfigError;
use alloy_primitives::{Address, U256};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The chain the table declares pools on (HyperEVM): the only chain whose
/// pools the harness writes. Chain 1's pools are the source's, mirrored.
pub const SCENARIO_POOL_CHAIN: &str = "999";

/// The whole table.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioTable {
    /// `[chain.<id>]`: the swap plumbing and the arbitrageur of one chain.
    #[serde(default)]
    pub chain: BTreeMap<String, ScenarioChain>,
    /// `[asset.<name>]`: one asset's planes.
    #[serde(default)]
    pub asset: BTreeMap<String, ScenarioAsset>,
}

/// `[chain.<id>]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioChain {
    /// The swap router every pool move goes through (`exactInputSingle` with
    /// a `sqrtPriceLimitX96`: the swap stops at the target price).
    pub swap_router: Address,
    /// The same deployment's QuoterV2: it sizes a pool move before anything
    /// is sent (`quoteExactOutputSingle` with the target as the price limit
    /// answers the exact input the move consumes).
    pub swap_quoter: Address,
    /// The account pool moves are sent from, and what the harness gives it.
    pub arbitrageur: ScenarioArbitrageur,
}

/// `[chain.<id>.arbitrageur]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioArbitrageur {
    /// The sender of every pool move (anvil signs for any address).
    pub account: Address,
    /// One pass over the kept pools per interval.
    pub interval_ms: u64,
    /// The native balance the account is kept at for gas (set when it holds
    /// less), in wei.
    pub gas_stipend_wei: U256,
    /// The inventory the harness mints for the account, per token.
    #[serde(default)]
    pub stock: Vec<ScenarioStock>,
}

/// `[[chain.<id>.arbitrageur.stock]]`: one token's declared inventory.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioStock {
    pub token: Address,
    /// Whole tokens. The engine's faucet sets the account's balance to this
    /// when a pool move needs more of the token than the account holds.
    pub amount: u64,
}

/// `[asset.<name>]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScenarioAsset {
    /// The simulator's markets for the asset, space-separated; the first is
    /// the reference a pool is held to.
    #[serde(default)]
    pub venue: Option<String>,
    #[serde(default)]
    pub feed_1: Option<String>,
    #[serde(default)]
    pub feed_999: Option<String>,
    /// A v3 pool on chain 999 that prices the asset.
    #[serde(default)]
    pub pool_999: Option<Address>,
    /// The asset's own token in that pool.
    #[serde(default)]
    pub token_999: Option<Address>,
    /// Whether the arbitrageur keeps the pool at the reference between
    /// scenarios. Required beside `pool_999`: a pool's writer is stated.
    #[serde(default)]
    pub arbitrage: Option<bool>,
}

/// One declared chain-999 pool, resolved from its asset row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioPool {
    /// The asset row's name (`WHYPE`).
    pub asset: String,
    pub pool: Address,
    /// The asset's token in the pool (the price is quoted per one of these).
    pub base: Address,
    /// The venue market the pool is held to (the row's first `venue` market).
    pub reference: String,
    /// Whether the arbitrageur keeps it.
    pub arbitrage: bool,
}

impl ScenarioTable {
    /// Read and validate the table.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let src = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&src, &path.display().to_string())
    }

    /// Parse and validate the table's text (`what` names it in an error).
    pub fn parse(src: &str, what: &str) -> Result<Self, ConfigError> {
        let table: Self = toml::from_str(src).map_err(|source| ConfigError::Parse {
            what: what.to_string(),
            source,
        })?;
        let issues = table.issues();
        if issues.is_empty() {
            Ok(table)
        } else {
            Err(ConfigError::Invalid { issues })
        }
    }

    /// The chain-999 rows (router, quoter, arbitrageur), when declared.
    #[must_use]
    pub fn pool_chain(&self) -> Option<&ScenarioChain> {
        self.chain.get(SCENARIO_POOL_CHAIN)
    }

    /// Every declared chain-999 pool, in the table's (name) order. Rows the
    /// validation refused never reach a caller, so each field is present.
    #[must_use]
    pub fn pools(&self) -> Vec<ScenarioPool> {
        self.asset
            .iter()
            .filter_map(|(name, row)| {
                Some(ScenarioPool {
                    asset: name.clone(),
                    pool: row.pool_999?,
                    base: row.token_999?,
                    reference: row.reference()?.to_string(),
                    arbitrage: row.arbitrage?,
                })
            })
            .collect()
    }

    /// Everything wrong with the table, one line each.
    fn issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let mut seen = BTreeSet::new();
        for (name, row) in &self.asset {
            row.issues(name, &mut issues);
            if let Some(pool) = row.pool_999 {
                if !seen.insert(pool) {
                    issues.push(format!(
                        "[asset.{name}] pool_999 {pool} is named by another row too (one pool, one row)"
                    ));
                }
            }
        }
        if !seen.is_empty() && self.pool_chain().is_none() {
            issues.push(format!(
                "a row names a pool_999 but there is no [chain.{SCENARIO_POOL_CHAIN}] (the router, the quoter and the arbitrageur a pool move needs)"
            ));
        }
        for (id, chain) in &self.chain {
            chain.arbitrageur.issues(id, &mut issues);
        }
        issues
    }
}

impl ScenarioAsset {
    /// The venue market a pool of this asset is held to.
    fn reference(&self) -> Option<&str> {
        self.venue.as_deref()?.split_whitespace().next()
    }

    fn issues(&self, name: &str, issues: &mut Vec<String>) {
        if self.pool_999.is_none() {
            if self.token_999.is_some() || self.arbitrage.is_some() {
                issues.push(format!(
                    "[asset.{name}] carries token_999/arbitrage without a pool_999"
                ));
            }
            return;
        }
        if self.token_999.is_none() {
            issues.push(format!(
                "[asset.{name}] names a pool_999 without token_999 (which of the pool's tokens is the asset)"
            ));
        }
        if self.reference().is_none() {
            issues.push(format!(
                "[asset.{name}] names a pool_999 without a venue market (the price the pool is held to)"
            ));
        }
        if self.arbitrage.is_none() {
            issues.push(format!(
                "[asset.{name}] names a pool_999 without `arbitrage = true|false` (a pool's writer is stated, never implied)"
            ));
        }
    }
}

impl ScenarioArbitrageur {
    fn issues(&self, chain: &str, issues: &mut Vec<String>) {
        if self.interval_ms == 0 {
            issues.push(format!(
                "[chain.{chain}.arbitrageur] interval_ms is 0 (a pass needs a cadence)"
            ));
        }
        if self.gas_stipend_wei.is_zero() {
            issues.push(format!(
                "[chain.{chain}.arbitrageur] gas_stipend_wei is 0 (the account pays gas for every pool move)"
            ));
        }
        let mut seen = BTreeSet::new();
        for row in &self.stock {
            if !seen.insert(row.token) {
                issues.push(format!(
                    "[chain.{chain}.arbitrageur] stock names {} twice",
                    row.token
                ));
            }
            if row.amount == 0 {
                issues.push(format!(
                    "[chain.{chain}.arbitrageur] stock of {} is 0 (omit the row instead)",
                    row.token
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAIN: &str = r#"
[chain.999]
swap_router = "0x6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77"
swap_quoter = "0x03A918028f22D9E1473B7959C927AD7425A45C7C"

[chain.999.arbitrageur]
account = "0x00000000000000000000000000000000005ce0a1"
interval_ms = 2000
gas_stipend_wei = "1000000000000000000"

[[chain.999.arbitrageur.stock]]
token = "0xb88339CB7199b77E23DB6E890353E22632Ba630f"
amount = 1000000
"#;

    fn issues_of(src: &str) -> String {
        match ScenarioTable::parse(src, "test") {
            Err(ConfigError::Invalid { issues }) => issues.join("\n"),
            other => panic!("expected an invalid table, got {other:?}"),
        }
    }

    /// The tracked table is the one the simulator mounts: it must load, and
    /// both pools the consumer sells through on chain 999 must be kept.
    #[test]
    fn the_tracked_table_loads_and_keeps_both_chain_999_pools() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/scenario.toml");
        let table = ScenarioTable::load(&path).expect("config/scenario.toml loads");
        let pools = table.pools();
        let kept: Vec<(&str, &str, bool)> = pools
            .iter()
            .map(|p| (p.asset.as_str(), p.reference.as_str(), p.arbitrage))
            .collect();
        assert_eq!(kept, vec![("USDT", "@166", true), ("WHYPE", "HYPE", true)]);
        let chain = table.pool_chain().expect("[chain.999]");
        // Every token a kept pool can spend has a declared stock: the two
        // assets and the USDC both pools are quoted in.
        let stocked: BTreeSet<Address> = chain.arbitrageur.stock.iter().map(|s| s.token).collect();
        for pool in &pools {
            assert!(stocked.contains(&pool.base), "{} has no stock row", pool.asset);
        }
        assert_eq!(stocked.len(), 3, "WHYPE, USDT0 and USDC");
    }

    /// A pool's writer is stated: a row that names a pool and says nothing
    /// about `arbitrage` is refused, so "ambient" cannot be written down.
    #[test]
    fn a_pool_row_must_state_its_writer_its_reference_and_its_token() {
        let src = format!(
            "{CHAIN}\n[asset.WHYPE]\npool_999 = \"0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9\"\n"
        );
        let issues = issues_of(&src);
        assert!(issues.contains("without token_999"), "{issues}");
        assert!(issues.contains("without a venue market"), "{issues}");
        assert!(issues.contains("without `arbitrage = true|false`"), "{issues}");
    }

    #[test]
    fn a_pool_without_its_chain_rows_is_refused() {
        let src = r#"
[asset.WHYPE]
venue = "HYPE @107"
pool_999 = "0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9"
token_999 = "0x5555555555555555555555555555555555555555"
arbitrage = true
"#;
        assert!(issues_of(src).contains("there is no [chain.999]"));
    }

    #[test]
    fn one_pool_has_one_row_and_one_token_one_stock() {
        let row = |name: &str| {
            format!(
                "[asset.{name}]\nvenue = \"HYPE\"\npool_999 = \"0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9\"\ntoken_999 = \"0x5555555555555555555555555555555555555555\"\narbitrage = false\n"
            )
        };
        let twice = format!(
            "{CHAIN}\n[[chain.999.arbitrageur.stock]]\ntoken = \"0xb88339CB7199b77E23DB6E890353E22632Ba630f\"\namount = 5\n\n{}\n{}",
            row("A"),
            row("B")
        );
        let issues = issues_of(&twice);
        assert!(issues.contains("named by another row too"), "{issues}");
        assert!(issues.contains("twice"), "{issues}");
    }

    /// An asset with no pool (a feed-only row) carries no pool keys, and an
    /// unknown key is an error rather than a silently ignored typo.
    #[test]
    fn feed_only_rows_load_and_unknown_keys_do_not() {
        let ok = format!("{CHAIN}\n[asset.USDC]\nfeed_1 = \"USDC/USD (guard)\"\nfeed_999 = \"USDC/USD\"\n");
        let table = ScenarioTable::parse(&ok, "test").expect("a feed-only row loads");
        assert!(table.pools().is_empty());
        let typo = format!("{CHAIN}\n[asset.USDC]\nfeed_999 = \"USDC/USD\"\narbitrate = true\n");
        assert!(matches!(
            ScenarioTable::parse(&typo, "test"),
            Err(ConfigError::Parse { .. })
        ));
        let stray = format!("{CHAIN}\n[asset.USDC]\nfeed_999 = \"USDC/USD\"\narbitrage = true\n");
        assert!(issues_of(&stray).contains("without a pool_999"));
    }

    /// The reference is the row's first venue market (the same rule the
    /// scenario verb and the attestation use).
    #[test]
    fn the_reference_is_the_first_venue_market() {
        let src = format!(
            "{CHAIN}\n[asset.WHYPE]\nvenue = \"HYPE @107\"\npool_999 = \"0xe712D505572b3f84C1B4deB99E1BeAb9dd0E23c9\"\ntoken_999 = \"0x5555555555555555555555555555555555555555\"\narbitrage = false\n"
        );
        let table = ScenarioTable::parse(&src, "test").expect("loads");
        let pools = table.pools();
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].reference, "HYPE");
        assert!(!pools[0].arbitrage);
    }
}
