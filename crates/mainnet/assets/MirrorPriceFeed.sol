// SPDX-License-Identifier: MIT
pragma solidity 0.8.24;

/// @title MirrorPriceFeed
/// @notice Mirror-only Chainlink-compatible price feed used to refresh the
///     chain-1 fork's mainnet aggregators. The fork cannot reach Chainlink's
///     OCR transmitters, so the stale rounds would otherwise make every
///     cross-chain quote refuse at the real `OraclePriceGuard`.
///
/// @dev This contract is **never deployed to production**. The mirror installer
///     copies its runtime code onto the canonical feed address with
///     `anvil_setCode`, then initializes the answer/timestamp through the
///     installed code. The guard and indexer keep reading the same address and
///     the same `latestRoundData()` shape, so no production code path changes.
///
///     The feed answers are the last live values read before the fork's round
///     aged out; only the observation timestamp is refreshed. This is a
///     liveness stand-in, not a price discovery mechanism.
///
///     **Storage layout is an environment contract.** A mirror deployment's
///     devnet feed writer (`crates/devnet/src/feeds.rs`) writes slots 0/1/2/4/5
///     of this contract directly with `anvil_setStorageAt` and pins those
///     numbers as its own constants; this repository's
///     `tools/mirror/refresh-chain1-price-feeds.sh` and `tools/control` write
///     the same words. Reordering or inserting a storage variable here is a
///     silent mirror corruption in both consumers: update their slot constants
///     in the same change.
contract MirrorPriceFeed {
    int256 private _answer;
    uint256 private _updatedAt;
    uint8 private _decimals;
    string private _description;
    bool private _initialized;
    /// @dev Observation identity. Slot 5, deliberately its own word so the mirror
    ///     installer can write it with `anvil_setStorageAt` without disturbing the
    ///     answer/timestamp/decimals words. Zero reads back as the Chainlink
    ///     single-round sentinel `1`; every refresh writes a strictly larger value
    ///     (the observation timestamp), so the indexer's round-identity dedup sees
    ///     a new round instead of treating the changed answer as a re-read.
    uint256 private _roundId;

    error AlreadyInitialized();

    function initialize(uint8 decimals_, string calldata description_, int256 answer_, uint256 updatedAt_) external {
        if (_initialized) revert AlreadyInitialized();
        _initialized = true;
        _decimals = decimals_;
        _description = description_;
        _answer = answer_;
        _updatedAt = updatedAt_;
        _roundId = updatedAt_ == 0 ? 1 : updatedAt_;
    }

    /// @notice Refresh the answer and observation time. Mirror-only; no auth.
    /// @dev The round id advances with the observation time so a changed answer is
    ///     a new round, never a same-round re-read.
    function setAnswer(int256 answer_, uint256 updatedAt_) external {
        _answer = answer_;
        _updatedAt = updatedAt_;
        if (updatedAt_ > _roundId) _roundId = updatedAt_;
    }

    /// @notice The EACAggregator write shape a mirror's feed bridge
    ///     publishes through (`crates/mainnet/src/feed/chainlink.rs::publish`).
    ///     Without it every bridge write reverted (the real Chainlink
    ///     aggregator's `updateAnswer` is transmitter-gated), so the bridge
    ///     retried forever and burned the writer's nonce — measured 2026-11-14:
    ///     25 `feed bridge pass failed … mined as a revert` lines / 24 h and a
    ///     ~50/minute nonce drain that made every deploy a nonce race.
    /// @dev Same semantics as `setAnswer`, with `block.timestamp` as the
    ///     observation time and the round advancing with it. Mirror-only; no
    ///     auth (the whole contract is a mirror fixture).
    function updateAnswer(int256 answer_) external {
        _answer = answer_;
        _updatedAt = block.timestamp;
        if (block.timestamp > _roundId) _roundId = block.timestamp;
    }

    /// @notice Advance the observation identity without changing the answer.
    ///     Mirror-only; used by a liquidation probe that must make a changed
    ///     answer visible to a round-identity consumer.
    function setRoundId(uint256 roundId_) external {
        _roundId = roundId_;
    }

    function latestRoundData()
        external
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        uint80 id = _roundId == 0 ? 1 : uint80(_roundId);
        return (id, _answer, _updatedAt, _updatedAt, id);
    }

    function getRoundData(uint80)
        external
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        uint80 id = _roundId == 0 ? 1 : uint80(_roundId);
        return (id, _answer, _updatedAt, _updatedAt, id);
    }

    function latestAnswer() external view returns (int256) {
        return _answer;
    }

    function latestTimestamp() external view returns (uint256) {
        return _updatedAt;
    }

    function getAnswer(uint256) external view returns (int256) {
        return _answer;
    }

    function getTimestamp(uint256) external view returns (uint256) {
        return _updatedAt;
    }

    function decimals() external view returns (uint8) {
        return _decimals;
    }

    function description() external view returns (string memory) {
        return _description;
    }

    function version() external pure returns (uint256) {
        return 1;
    }
}
