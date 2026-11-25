//! The aggregator wire: the Chainlink read surface on both chains, and the
//! mirror runtime the bridge installs and writes on the devnet side. One
//! home, so the layout cannot drift between the install, the read and the
//! write.
use crate::error::{Error, Result};
use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::{sol, SolCall};
use diorama_anvil::Write;

sol! {
    /// The Chainlink read surface (the source's real aggregators and the
    /// mirror runtime answer the same calls).
    interface AggregatorV3Interface {
        function latestRoundData() external view returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound);
        function decimals() external view returns (uint8);
    }
}

/// The mirror aggregator's runtime code, compiled from
/// `assets/MirrorPriceFeed.sol` (solc 0.8.24, the consumer's own fixture —
/// the copy is here so the bridge installs its target itself instead of
/// waiting for a deploy step in another repository to do it).
const MIRROR_FEED_CODE: &str = include_str!("../../assets/mirror_price_feed.hex");

/// The runtime's storage layout (`assets/MirrorPriceFeed.sol`): the same
/// words `diorama_devnet::feeds` writes for a scenario.
const SLOT_ANSWER: u64 = 0;
const SLOT_UPDATED_AT: u64 = 1;
const SLOT_DECIMALS: u64 = 2;
const SLOT_INITIALIZED: u64 = 4;
const SLOT_ROUND: u64 = 5;

/// One served round: the answer and the stamp it was observed at. The pair is
/// one fact — Chainlink republishes an unchanged answer on its heartbeat, and
/// every consumer's max-age is measured from the stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Round {
    pub answer: i128,
    pub updated_at: u64,
}

/// The mirror runtime as bytes.
pub(crate) fn mirror_feed_code() -> Bytes {
    let hex = MIRROR_FEED_CODE.trim().trim_start_matches("0x");
    Bytes::from(alloy_primitives::hex::decode(hex).expect("the embedded feed runtime is hex"))
}

pub(crate) async fn read_decimals(rpc: &diorama_anvil::Rpc, aggregator: Address) -> Result<u8> {
    Ok(rpc
        .call_decode(aggregator, &AggregatorV3Interface::decimalsCall {})
        .await?)
}

/// The aggregator's latest round and its round id, at `block` (a source
/// height) or at the node's current state (`None`: the devnet side, whose
/// cheatcode writes are visible before the next block).
pub(crate) async fn read_round(
    rpc: &diorama_anvil::Rpc,
    aggregator: Address,
    block: Option<u64>,
) -> Result<(Round, u128)> {
    let data = Bytes::from(AggregatorV3Interface::latestRoundDataCall {}.abi_encode());
    let out = match block {
        Some(n) => rpc.call_at(aggregator, &data, n).await?,
        None => rpc.call_latest(aggregator, &data).await?,
    };
    let decoded =
        AggregatorV3Interface::latestRoundDataCall::abi_decode_returns(&out).map_err(|e| {
            Error::FeedBridgeAbi {
                what: "latestRoundData()",
                detail: e.to_string(),
            }
        })?;
    let answer = decoded
        .answer
        .try_into()
        .map_err(|_| Error::FeedBridgeAbi {
            what: "latestRoundData() answer",
            detail: "does not fit i128".into(),
        })?;
    let updated_at = decoded
        .updatedAt
        .try_into()
        .map_err(|_| Error::FeedBridgeAbi {
            what: "latestRoundData() updatedAt",
            detail: "does not fit u64".into(),
        })?;
    let round_id = decoded.roundId.to::<u128>();
    Ok((Round { answer, updated_at }, round_id))
}

/// Whether `target` holds the mirror runtime with the source's decimals — the
/// two facts an install establishes.
pub(crate) async fn is_installed(
    rpc: &diorama_anvil::Rpc,
    target: Address,
    decimals: u8,
) -> Result<bool> {
    let head = rpc.block_number().await?;
    if rpc.code_at(target, head).await? != mirror_feed_code() {
        return Ok(false);
    }
    let word = rpc
        .storage_at_latest(target, U256::from(SLOT_DECIMALS))
        .await?;
    Ok(U256::from_be_bytes(word.0) == U256::from(decimals))
}

/// Install the mirror runtime at `target`: the code, the decimals and the
/// initialized flag. The answer words are the first publish's.
pub(crate) async fn install(
    rpc: &diorama_anvil::Rpc,
    target: Address,
    decimals: u8,
    chunk_size: usize,
) -> Result<()> {
    let writes = [
        Write::Code {
            address: target,
            value: mirror_feed_code(),
        },
        storage(target, SLOT_DECIMALS, U256::from(decimals)),
        storage(target, SLOT_INITIALIZED, U256::from(1)),
    ];
    apply(rpc, &writes, chunk_size).await
}

/// Write one round: the answer, the stamp the round was observed at, and a
/// round id that strictly increases past whatever the target last served
/// (the consumer orders a mirror feed by round and reads a lower one as a
/// regression). A source round's id is its own `updatedAt` — the mirror
/// runtime's convention — unless a scenario left a higher id behind.
pub(crate) async fn write_round(
    rpc: &diorama_anvil::Rpc,
    target: Address,
    round: Round,
    served_round_id: u128,
    chunk_size: usize,
) -> Result<()> {
    let answer = u128::try_from(round.answer).map_err(|_| Error::FeedBridgeAbi {
        what: "answer",
        detail: format!("{} is negative; the mirror feeds are prices", round.answer),
    })?;
    let round_id = u128::from(round.updated_at).max(served_round_id.saturating_add(1));
    let writes = [
        storage(target, SLOT_ANSWER, U256::from(answer)),
        storage(target, SLOT_UPDATED_AT, U256::from(round.updated_at)),
        storage(target, SLOT_ROUND, U256::from(round_id)),
    ];
    apply(rpc, &writes, chunk_size).await
}

fn storage(address: Address, slot: u64, value: U256) -> Write {
    Write::Storage {
        address,
        slot: U256::from(slot),
        value,
    }
}

/// Every write must land: a partial round (the answer without its stamp) is
/// a price the source never served.
async fn apply(rpc: &diorama_anvil::Rpc, writes: &[Write], chunk_size: usize) -> Result<()> {
    let applied = diorama_anvil::apply_writes(rpc, writes, chunk_size).await?;
    if applied != writes.len() {
        return Err(Error::FeedBridgeAbi {
            what: "mirror feed write",
            detail: format!("{applied} of {} writes applied", writes.len()),
        });
    }
    Ok(())
}
