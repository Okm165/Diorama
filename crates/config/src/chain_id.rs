//! The mirror chain-id rule: a mirror answers `eth_chainId` with
//! `900_000_000 + <the chain it mirrors>`.
//!
//! A mirror forks a real chain, so its state, addresses and CCTP domain are the
//! real chain's. Its *wire* identity must not be: a transaction or a signature
//! made on the mirror must never be valid on the chain it mirrors (EIP-155 and
//! the EIP-712 domain both bind the chain id). The rule keeps the real id
//! readable inside the mirror's id: Ethereum (1) mirrors as 900000001, HyperEVM
//! (999) as 900000999.
//!
//! The range was empty on chainid.network (2909 chains, read 2026-11-26), the
//! rule fits every real id below 10^6, and the largest result stays inside
//! every limit a wallet applies: legacy EIP-155 `v = 2·id + 36` is below 2^31,
//! and the id is a JavaScript safe integer.

/// The offset every mirror adds to the id of the chain it mirrors.
pub const MIRROR_CHAIN_ID_OFFSET: u64 = 900_000_000;

/// The real chain ids the rule covers: below 10^6, so a mirror id never reaches
/// the next block of 10^6.
const MIRRORABLE_BELOW: u64 = 1_000_000;

/// Ethereum mainnet's chain id: the chain T forks.
pub const CHAIN_ID_ETHEREUM: u64 = 1;
/// HyperEVM mainnet's chain id: the chain V forks.
pub const CHAIN_ID_HYPER_EVM: u64 = 999;

/// The id a mirror of `real` answers to `eth_chainId`.
#[must_use]
pub const fn mirror_chain_id(real: u64) -> u64 {
    MIRROR_CHAIN_ID_OFFSET + real
}

/// The real chain a mirror id stands for, or `None` when `id` is not a mirror
/// id under the rule.
#[must_use]
pub const fn mirrored_chain_id(id: u64) -> Option<u64> {
    if id > MIRROR_CHAIN_ID_OFFSET && id < MIRROR_CHAIN_ID_OFFSET + MIRRORABLE_BELOW {
        Some(id - MIRROR_CHAIN_ID_OFFSET)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_mirrors_answer_the_rule() {
        assert_eq!(mirror_chain_id(CHAIN_ID_ETHEREUM), 900_000_001);
        assert_eq!(mirror_chain_id(CHAIN_ID_HYPER_EVM), 900_000_999);
        assert_eq!(mirror_chain_id(CHAIN_ID_ETHEREUM), 0x35A4_E901);
        assert_eq!(mirror_chain_id(CHAIN_ID_HYPER_EVM), 0x35A4_ECE7);
    }

    #[test]
    fn a_mirror_id_round_trips_and_a_real_id_is_not_one() {
        assert_eq!(mirrored_chain_id(900_000_001), Some(1));
        assert_eq!(mirrored_chain_id(900_000_999), Some(999));
        assert_eq!(mirrored_chain_id(900_042_161), Some(42_161));
        for not_mirror in [0, 1, 999, 900_000_000, 901_000_000] {
            assert_eq!(mirrored_chain_id(not_mirror), None, "{not_mirror}");
        }
    }

    #[test]
    fn the_largest_mirror_id_stays_inside_wallet_limits() {
        let largest = mirror_chain_id(MIRRORABLE_BELOW - 1);
        // Legacy EIP-155: v = 2·id + 36 must fit a signed 32-bit integer
        // (hardware wallets).
        assert!(2 * largest + 36 < 1 << 31);
        // A JavaScript safe integer (2^53 - 1).
        assert!(largest < (1 << 53) - 1);
    }
}
