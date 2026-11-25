// SPDX-License-Identifier: MIT
pragma solidity 0.8.24;

/// @title MirrorPriceFeed
/// @notice Mirror-only Chainlink-compatible price feed the chain-1 feed bridge
///     installs at each mainnet aggregator address on the fork. The fork cannot
///     reach Chainlink's OCR transmitters, so the frozen rounds would otherwise
///     make every cross-chain quote refuse at the real `OraclePriceGuard`.
///
/// @dev This contract is **never deployed to production**. The bridge
///     (`crates/mainnet/src/feed/chainlink.rs`) copies its runtime code onto the
///     canonical feed address with `anvil_setCode` and writes every round with
///     `anvil_setStorageAt`; the contract has no write function.
///
///     **It keeps its rounds.** A guard that prices a proof at a named round
///     (`OraclePriceGuard`'s `Rounds` source) reads that round with
///     `getRoundData(id)` and its successor with `getRoundData(id + 1)`, and
///     accepts a superseded round while its successor is at most
///     `SUPERSEDED_WINDOW` old. A feed that answered every id with its latest
///     round turned a proof whose round the bridge had superseded into a
///     `PriceMismatch` (measured 2026-11-25 on WETH: `getRoundData(1)`,
///     `(1795609835)` and `(2^64)` all returned the latest round). So the latest
///     round lives in slots 0/1/5, and the bridge copies the round it supersedes
///     into `_history` before it writes the next one; `getRoundData` answers the
///     latest id from the slots, any earlier id the bridge served from
///     `_history`, and reverts for an id this feed never served — as a Chainlink
///     proxy does for a round it has no data for.
///
///     **Storage layout is an environment contract.** The bridge writes slots
///     0/1/2/3/4/5 and the `_history` words; Diorama's devnet feed control
///     (`crates/devnet/src/feeds.rs`) writes slots 0/1/5. Reordering or inserting
///     a storage variable here is a silent mirror corruption: update their slot
///     constants in the same change.
contract MirrorPriceFeed {
    int256 private _answer;
    uint256 private _updatedAt;
    uint8 private _decimals;
    string private _description;
    /// @dev Written 1 by the install and read by nothing; kept so the slots after
    ///     it stay where the writers put them.
    bool private _initialized;
    /// @dev The latest round's id. Zero (a fresh install) reads back as the
    ///     Chainlink single-round sentinel `1`.
    uint256 private _roundId;
    /// @dev Slot 6: every round the feed served before its latest, by id. An
    ///     entry is two words at `keccak256(abi.encode(id, 6))`: the answer, then
    ///     the stamp.
    mapping(uint256 => Round) private _history;

    struct Round {
        int256 answer;
        uint256 updatedAt;
    }

    /// @notice This feed never served round `roundId`.
    error NoDataPresent(uint80 roundId);

    function latestRoundData()
        external
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        uint80 id = _latestId();
        return (id, _answer, _updatedAt, _updatedAt, id);
    }

    function getRoundData(uint80 roundId_)
        external
        view
        returns (uint80 roundId, int256 answer, uint256 startedAt, uint256 updatedAt, uint80 answeredInRound)
    {
        (answer, updatedAt) = _round(roundId_);
        if (updatedAt == 0) revert NoDataPresent(roundId_);
        return (roundId_, answer, updatedAt, updatedAt, roundId_);
    }

    function latestAnswer() external view returns (int256) {
        return _answer;
    }

    function latestTimestamp() external view returns (uint256) {
        return _updatedAt;
    }

    /// @notice Round `roundId`'s answer, zero for a round this feed never served
    ///     (the AggregatorV2 shape).
    function getAnswer(uint256 roundId_) external view returns (int256 answer) {
        (answer,) = _round(roundId_);
    }

    /// @notice Round `roundId`'s stamp, zero for a round this feed never served.
    function getTimestamp(uint256 roundId_) external view returns (uint256 updatedAt) {
        (, updatedAt) = _round(roundId_);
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

    function _latestId() private view returns (uint80) {
        return _roundId == 0 ? 1 : uint80(_roundId);
    }

    function _round(uint256 roundId_) private view returns (int256 answer, uint256 updatedAt) {
        if (roundId_ == _latestId()) return (_answer, _updatedAt);
        Round storage round = _history[roundId_];
        return (round.answer, round.updatedAt);
    }
}
