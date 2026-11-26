//! Service sections: one per service; each service reads its own.
//!
//! Values live here only as *shapes*; the numbers live in
//! `config/defaults.toml` (shared) or the instance file (deployment-specific).
//! Fields carry no serde defaults: a key missing from both layers is a load
//! error naming it.
use crate::endpoints::Endpoints;
use alloy_primitives::{Address, Bytes, U256};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// `[services]`: one section per service; each service reads its own.
/// The engine's key is the same for both profiles — what differs is the
/// profile's shape (`[services.engine.anvil]` carries the devnet chain's
/// URL, T's or V's, and the coherence check requires exactly the profile's
/// fields). The venue's
/// simulator is `[services.venue_sim]`; `[services.cctp_bridge]` is element 3,
/// optional under either profile (the bridge spans both mirrors, §15).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Services {
    pub engine: Option<EngineSection>,
    pub venue_sim: Option<VenueSimSection>,
    pub cctp_bridge: Option<CctpSection>,
}

/// Who drives relays: the relayer's own tick (`auto`) or only the control
/// trigger (`manual`) — the deterministic mode for expiry/reattest tests.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RelayerMode {
    Auto,
    Manual,
}

/// `[services.cctp_bridge]`: the CCTP bridge: Iris-compatible API (8095)
/// + control API (8096), one watcher per chain and one relayer.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CctpSection {
    /// Bridge state root (`cctp.json`: watched messages + lifecycle).
    pub state_dir: PathBuf,
    /// The legacy two-chain spelling: T's RPC (Ethereum, CCTP domain 0) and
    /// V's RPC (HyperEVM, CCTP domain 19). Absent when
    /// `[[services.cctp_bridge.chains]]` carries the topology.
    #[serde(flatten)]
    pub legacy: CctpLegacy,
    /// The composable topology: one entry per chain the bridge speaks to.
    /// Empty falls back to the legacy `t_url`/`v_url` pair.
    #[serde(default)]
    pub chains: Vec<CctpChain>,
    /// The directed lanes. One watcher per lane; the relayer serves all of
    /// them. Empty with a two-chain topology means the legacy pair in both
    /// directions (the old per-chain watcher behaviour).
    #[serde(default)]
    pub lanes: Vec<CctpLane>,
    /// The client-facing Iris API (8095) and the fast-burn allowance it serves.
    #[serde(flatten)]
    pub iris: CctpIris,
    /// The bridge's control API (8096).
    pub control: HttpSection,
    /// The relay wallet's key and the devnet attester's seed.
    #[serde(flatten)]
    pub signer: CctpSigner,
    /// One watcher pass per interval.
    pub poll_interval_ms: u64,
    /// The JSON-RPC request budget for the bridge's chain clients.
    pub rpc_timeout_secs: u64,
    /// How long boot waits for each chain to answer (a coordinated restart is
    /// the normal cause of a slow boot).
    pub boot_timeout_secs: u64,
    /// The emulated PENDING window (0 = attest immediately).
    pub finality_delay_secs: u64,
    /// The served `expirationBlock` window in destination blocks (0 = no
    /// expiry). Anchored at the destination's head at signing/reattest time;
    /// the contract rejects at `block.number == expirationBlock` and the
    /// relay's estimate runs at the pending block (head + 1), so a relayable
    /// window needs `>= 2` (measured, ADR 0007).
    pub expiration_blocks: u64,
    /// `eth_getLogs` range per scan call.
    pub scan_chunk_blocks: u64,
    /// How long a submitted tx may wait for a receipt inside one tick.
    pub receipt_timeout_secs: u64,
    /// Receipt poll cadence while a submitted tx is pending.
    pub receipt_poll_ms: u64,
    /// Node-side send refusals before a message is parked.
    pub max_send_attempts: u32,
    /// Bridge status log cadence (the store's counts).
    pub status_log_interval_ms: u64,
    /// Who drives relays: the relayer's own tick (`auto`) or only
    /// `POST /control/relay` (`manual`) — the deterministic mode for
    /// expiry/reattest tests.
    pub relayer: RelayerMode,
    /// Gas alerts (the deployment defaults: 0.1 ETH low / 0.01 ETH critical, wei).
    #[serde(flatten)]
    pub gas: CctpGas,
    /// First block the watcher scans on T / V. Absent = 0 (genesis: correct
    /// but thousands of chunked calls on a deep fork — pin the deployment
    /// block). The composable form puts the start block on each chain.
    #[serde(flatten)]
    pub start: CctpStart,
}

/// The legacy two-chain spelling of the bridge's endpoints.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct CctpLegacy {
    #[serde(default)]
    pub t_url: Option<String>,
    #[serde(default)]
    pub v_url: Option<String>,
}

/// The Iris plane: its HTTP section and the fast-burn allowance.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct CctpIris {
    /// The client-facing Iris API (8095).
    pub iris: HttpSection,
    /// The Iris fast-burn allowance served for a configured source domain
    /// (USDC). Circle's live service publishes a rolling figure; a deployment
    /// pins its own (the default is the measured 2026-10-31 value).
    pub fast_burn_allowance: f64,
}

/// The bridge's signing facts: the relay wallet's key and the devnet
/// attester's seed.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CctpSigner {
    /// The relay wallet's 32-byte hex key: signs `receiveMessage` and the
    /// control transfers, and pays gas on both chains. A `${VAR}` reference
    /// keeps the secret out of the file; never a path.
    pub relay_key: String,
    /// The devnet attester's deterministic seed (a 32-byte hex key is used
    /// verbatim; any other string is hashed, §15.3).
    pub attester_seed: String,
}

/// The relay key's gas-alert thresholds (wei).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CctpGas {
    pub balance_low_wei: U256,
    pub balance_critical_wei: U256,
}

/// The legacy first-block pins for T and V.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct CctpStart {
    #[serde(default)]
    pub t_start_block: Option<u64>,
    #[serde(default)]
    pub v_start_block: Option<u64>,
}

/// One chain the CCTP bridge serves. The chain id, domain and contract
/// addresses are **deployment facts** here (not code constants): a second
/// venue, a fourth mainnet or a non-Circle provider is a config entry, not a
/// fork of the bridge. The protocol constants that are genuinely invariant
/// (message version, finality thresholds) stay in the crate.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CctpChain {
    /// Stable name used by the lanes (`ethereum`, `hyperevm`, `arbitrum`, …).
    pub id: String,
    /// The chain family (`ethereum`, `hyperliquid`, or any project string).
    /// The bridge treats it as a label; the wiring asserts the numeric facts.
    pub family: String,
    pub chain_id: u64,
    /// The Circle CCTP domain this chain serves.
    pub domain: u32,
    /// The chain's RPC endpoints, in preference order. A single string and a
    /// list are both accepted; `@name` expands from `[endpoints]`.
    #[serde(alias = "rpc")]
    pub rpc_urls: Endpoints,
    /// The burn/mint token on this domain (USDC for the Circle provider).
    pub usdc: Address,
    pub token_messenger: Address,
    pub message_transmitter: Address,
    #[serde(default)]
    pub token_minter: Option<Address>,
    /// First block the watcher scans on this chain (absent = 0).
    #[serde(default)]
    pub start_block: Option<u64>,
}

/// One directed CCTP lane: a burn on `source` is attested and minted on
/// `destination`. The pair is data; the relayer and watcher iterate lanes, so
/// N chains compose without a second code path.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CctpLane {
    pub source: String,
    pub destination: String,
    /// The Iris fee table this lane serves. Empty = no fee data is served
    /// for the lane (the route 404s) unless the lane's domains match a
    /// measured pair. A fabricated zero table is never served.
    #[serde(default)]
    pub fees: Vec<LaneFee>,
}

/// One `(finalityThreshold, minimumFee)` row of a lane's Iris fee table.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LaneFee {
    #[serde(rename = "finalityThreshold")]
    pub finality_threshold: u32,
    #[serde(rename = "minimumFee")]
    pub minimum_fee: u64,
}

/// `[services.venue_sim]`: the venue simulator (info + control API).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VenueSimSection {
    /// Simulator state root: accounts + market overrides (`sim.json`).
    pub state_dir: PathBuf,
    /// The `orderStatus` history's bound: how many terminal (filled/canceled)
    /// orders the sim keeps. A declared deployment policy, not a protocol
    /// constant: the venue does not publish its own history window, so a
    /// deployment pins the memory it is willing to spend.
    pub terminal_orders: usize,
    /// The Core↔EVM bridge's scan cadence (one pass per interval).
    pub bridge_poll_interval_ms: u64,
    /// The devnet gas stipend written to the Core↔EVM system address when it
    /// has no native balance (the real chain's system txs pay no gas; the
    /// fork's do). A deployment fact, in wei.
    pub system_gas_stipend_wei: U256,
    /// The markets whose books are cached and whose contexts are tracked; the
    /// account plane prices every position from these (a position in an
    /// untracked coin is a config error at the read that needs it). Empty is
    /// the generic mirror; a project specialization supplies its set.
    #[serde(default)]
    pub markets: Vec<String>,
    /// The mirrored **spot** pairs (`PURR/USDC`, `@1`, ...): the pairs whose
    /// books are kept warm and whose marks gate readiness, as `markets` is for
    /// perps. It is not the list of what can be traded or what `spotMeta`
    /// serves: every pair the venue lists is both (its book is read on demand,
    /// its orders use asset id `10000 + pair.index`). Empty = no spot book is
    /// kept warm.
    #[serde(default)]
    pub spot_markets: Vec<String>,
    /// REST cache cadence (WS pushes are the primary freshness source; the
    /// budget meter gates this poller).
    pub poll_interval_ms: u64,
    /// The account plane's self-advance tick (funding, liquidations, persist).
    pub tick_interval_ms: u64,
    /// The market-plane heartbeat log cadence.
    pub heartbeat_interval_secs: u64,
    /// HTTP timeout for the venue's `/info` lane (REST snapshots and the
    /// untouched-account passthrough).
    pub rest_timeout_secs: u64,
    /// HTTP timeout for the simulator's own RPC reads (the Core<->EVM bridge).
    pub rpc_timeout_secs: u64,
    /// HTTP timeout for the engine's admin call (`/admin/epoch`).
    pub admin_timeout_secs: u64,
    /// The client-facing info API (8090).
    pub info: HttpSection,
    /// The control API (8091).
    pub control: HttpSection,
    /// The venue engine's admin base (`/admin/epoch`), called by
    /// `/control/epoch_new`; absent means epoch_new refuses.
    pub engine_admin_url: Option<String>,
    /// Anvil V (the devnet chain): the bridge watches its blocks for the
    /// Core↔EVM boundary (system-address transfers, CoreWriter actions).
    /// Absent disables the bridge (the sim still serves reads).
    pub anvil_url: Option<String>,
    /// The on-chain print sync: keep each mirrored spot feed's answer in step
    /// with this sim's own oracle, inside the consuming indexer's two
    /// ingestion bounds (a single round may not diverge >1500 bps from the
    /// venue oracle nor move >2000 bps from the previous served answer).
    /// Absent disables the sync (the prints then hold their seeded value while
    /// the sim walks — the measured 2026-11-21 drift).
    #[serde(default)]
    pub print_sync: Option<PrintSyncSection>,
    /// The scenario table (`config/scenario.toml`, mounted): the chain-999
    /// pools, the venue market each is held to, and the arbitrageur that
    /// keeps them there. Absent = no arbitrageur and no pool route on the
    /// control API (a simulator run without a devnet chain's pools).
    #[serde(default)]
    pub scenario_file: Option<PathBuf>,
}

/// `[services.venue_sim.print_sync]`: the mirror's on-chain print follow.
///
/// A venue-sim mirror seeds each `MirrorPriceFeed` once at deploy; only a
/// scenario moves it. A long-running sim walks its own oracle, so the seeded
/// print drifts out of the consumer's ingestion bound and the asset becomes
/// unpricable (measured: xSOXL at 29 % divergence, refused every round).
/// This loop reads the sim's `oracle_px`, reads the feed's current answer, and
/// steps the print toward the oracle — clamped, with a deadband, through the
/// same journaled control the admin route uses.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrintSyncSection {
    /// One pass per interval.
    pub interval_ms: u64,
    /// Do not write while the drift is at or below this (keeps a quiet feed quiet).
    pub deadband_bps: u16,
    /// The largest single write, as bps of the current answer. Must stay under
    /// the consumer's 2000 bps single-round bound with margin.
    pub max_step_bps: u16,
    /// Restate an unmoved print once its round is this old, while the sim's
    /// oracle for the coin is live: the deadband is the feed's deviation
    /// threshold, this is its heartbeat, and with both the loop is the feed's
    /// only writer. Absent = no heartbeat (a quiet print ages).
    #[serde(default)]
    pub heartbeat_secs: Option<u64>,
    /// The feeds to follow: the sim coin and the mirror aggregator address.
    pub feeds: Vec<PrintSyncFeed>,
}

/// One followed feed: `coin` is the sim's market (`xyz:SOXL`), `feed` the
/// mirror aggregator whose answer is kept in step with it.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PrintSyncFeed {
    pub coin: String,
    /// `0x`-prefixed 20-byte address; parsed by the consumer (the config crate
    /// stays address-crate-free so every profile reads this section).
    pub feed: String,
}

/// `[services.engine]`: the mirror engine — one section for both profiles.
/// What differs by profile is which sub-sections the
/// profile's code reads; `loops`/`journal`/`verifier` are the shared homes —
/// the venue's cadence, write chunk and journal ring are the same knobs under
/// the same keys.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineSection {
    /// Devnet state root: cursors, shadow registry, journal.
    pub state_dir: PathBuf,
    /// How long boot waits for the devnet chain to answer before failing
    /// (a coordinated restart is the normal cause of a slow boot).
    pub boot_timeout_secs: u64,
    /// The forensic drift log's rotation threshold: one retained generation
    /// beside the live file. A declared deployment policy, not a protocol
    /// constant.
    pub drift_rotate_bytes: u64,
    pub anvil: EngineAnvil,
    pub source: EngineSource,
    pub loops: LoopsSection,
    pub verifier: VerifierSection,
    pub source_sync: SourceSyncSection,
    pub journal: JournalSection,
    pub beacon: BeaconSection,
    pub http: HttpSection,
    /// Optional: the feed bridge (absent = the devnet's own price writers own
    /// the mocks, the pre-mirror arrangement).
    pub feed_bridge: Option<FeedBridgeSection>,
    /// How often an engine restates a feed's scripted answer while a scenario
    /// holds it (`/admin/feed/override`): the scripted round's own heartbeat,
    /// one number for both engines, inside every consumer's staleness bound.
    pub scripted_feed_heartbeat_secs: u64,
    /// The venue profile's mirrored oracle words, named: the feeds
    /// `/admin/feed` lists beside the simulator's prints. Empty = none.
    #[serde(default)]
    pub oracle_words: Vec<OracleWord>,
    /// The `fork-source` forwarder the instance's anvil forks through.
    pub fork_source: ForkSourceSection,
    /// Canonical addresses the devnet's fixture deploy replaces via
    /// `anvil_setCode` (the consumer's mock tokens and seeded aTokens): whole-account
    /// owned, so the parent diffs never clobber them. The list is
    /// exactly what the deploy mutates — only watched addresses can be
    /// clobbered, and these are the watched ones it replaces.
    #[serde(default)]
    pub fixture_addresses: Vec<Address>,
    /// The venue profile's declared watch closures (the composer's key
    /// derivation). Empty = watchlist account fields only.
    #[serde(default)]
    pub closures: ClosuresSection,
}

/// `[services.engine.fork_source]`: the forwarder between an anvil and its
/// fork source (the engine binary's `fork-source` subcommand, its own
/// Deployment). anvil waits `--timeout` for a fork request and never retries
/// a timeout, so one request the source does not answer becomes an internal
/// error in whoever touched a cold address — and the node serves nothing
/// while it waits. The forwarder gives each request several bounded attempts
/// and fails over between the instance's fork sources.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ForkSourceSection {
    pub addr: String,
    pub port: u16,
    /// The attempts one point read gets (a balance, a nonce, code, a storage
    /// word, a proof, a block or receipt by id), as per-attempt budgets in
    /// milliseconds. Each attempt after the first goes to the next source.
    pub point_read_timeouts_ms: Vec<u64>,
    /// The same for every other request (a log range, a trace, a batch):
    /// they can be slow and right, so their attempts are fewer and longer.
    pub other_timeouts_ms: Vec<u64>,
}

/// One named oracle word of a RedStone multi-feed adapter: the packed
/// `(value, blockTimestamp, dataTimestamp)` word the follow mirrors from the
/// source through a fixed closure, and the `/admin/feed` routes script by
/// name. `feed` is the aggregator address a consumer reads the word through.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OracleWord {
    pub name: String,
    pub adapter: Address,
    pub slot: U256,
    pub feed: Address,
}

/// `[services.engine.feed_bridge]`: the parent chain's feed rounds → the
/// devnet's mirror aggregators. The bridge installs its targets and writes
/// them silently, so the section names no writer account and no confirmation
/// window: there is no transaction to sign or to wait for.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FeedBridgeSection {
    /// The reconciliation cadence (the primary cadence is the applied block).
    pub poll_interval_ms: u64,
    /// The feeds to bridge (one row per mirror aggregator).
    pub feeds: Vec<FeedSection>,
}

/// One bridged feed: the parent chain's aggregator is the source; the target
/// is the devnet address the bridge installs the mirror aggregator at (the
/// canonical aggregator address, listed in `fixture_addresses` so the parent's
/// diffs never write into it).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FeedSection {
    pub name: String,
    pub target: Address,
    pub source: Address,
}

/// `[services.engine.anvil]`: the profile's target Anvil — T (the devnet
/// chain) for the mainnet profile, V (the fork) for the venue's. One field for
/// both profiles: with a single Anvil per mirror, the endpoint is a fact of
/// the deployment, not of the profile. The deployment wiring names it
/// `ANVIL_{T,V}_URL`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineAnvil {
    pub target_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
/// `[services.engine.source]`: the follow source's request budget. The name
/// is the plane, not a client brand: the section is read by both profiles and
/// the mainnet's local node and the venue's public pool are interchangeable
/// implementations of the same source plane.
pub struct EngineSource {
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopsSection {
    pub poll_interval_ms: u64,
    pub max_gap_blocks: u64,
    /// Max JSON-RPC batch size for raw-tx submissions and cheatcode writes.
    pub chunk_size: usize,
    /// Prepend rounds: devnet txs mined in their own block before the
    /// parent's diffs land. `0` disables prepending (the venue's mode).
    pub prepend_rounds: u8,
    /// Follow-status log cadence (the mirror's heartbeat).
    pub status_log_interval_ms: u64,
}

impl LoopsSection {
    /// The configured poll cadence. A zero interval is a config error
    /// (`check_engine` refuses it), so the driver uses the deployment's
    /// number rather than a second, code-side floor.
    pub fn poll(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.poll_interval_ms)
    }
}

/// The parity sweep's reach: a sample of the applied keys, or every one.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Sweep {
    /// The steady-state sample (`drift_sample_keys`).
    #[default]
    Sampled,
    /// Every applied key, re-read from the source (expensive; audits and
    /// re-pin validation).
    Full,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VerifierSection {
    pub drift_sample_keys: usize,
    /// The parity sweep's reach: the conformance-grade check. The BAL's
    /// correctness is upstream (reth rejects a mismatched BAL); this checks
    /// our application of it.
    #[serde(default)]
    pub sweep: Sweep,
    /// State probes: re-run against T after every apply (the mainnet profile), and at
    /// the pin against the fork source (venue) — devnet-owned targets are
    /// skipped and counted (COW means that state is the devnet's, not the
    /// fork base's). Empty is the generic mirror; a project specialization
    /// supplies its own.
    #[serde(default)]
    pub probes: Vec<Probe>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub name: String,
    pub to: Address,
    pub data: Bytes,
}

/// Top-up sync: feed reth the execution payloads it is missing, straight from
/// the local consensus client over the Engine API (EIP-8379 choreography).
/// This is what keeps the mirror self-contained: no EL P2P peers are required
/// to close a gap after a checkpoint sync or an EL restart.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceSyncSection {
    pub interval_ms: u64,
    /// Payloads delivered per pass (each is a full block execution).
    pub max_per_pass: u64,
    /// Backoff after a top-up fault.
    pub error_backoff_ms: u64,
    /// The periodic report (gap gauge + log line) cadence.
    pub report_interval_ms: u64,
    /// The Engine API request budget (one `newPayload` executes a block).
    pub request_timeout_secs: u64,
    /// reth's authenticated engine API endpoint.
    pub engine_url: Option<String>,
    /// JWT secret shared with the consensus client (a path, never the value).
    pub jwt_path: Option<PathBuf>,
}

/// `[services.engine.closures]`: the venue profile's declared watch closures —
/// what turns a poll window's touched set into concrete keys. Absent/empty
/// means the watchlist's account fields only: the poll still follows, and the
/// composer's audit counts the emitters no closure covers (never silent).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClosuresSection {
    /// Whole-contract slot sets: `[[services.engine.closures.fixed]]` with
    /// `contract` and `slots`.
    #[serde(default)]
    pub fixed: Vec<FixedSlotsSpec>,
    /// Mapping slots derived from one indexed log topic
    /// (`[[services.engine.closures.mappings]]`).
    #[serde(default)]
    pub mappings: Vec<MappingSpec>,
}

/// A fixed slot set: whenever `contract` is touched, these slots are read.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FixedSlotsSpec {
    pub contract: Address,
    pub slots: Vec<U256>,
}

/// A mapping closure: for every log emitted by `contract`, the topic at
/// `topic_index` is the mapping key and `base_slot` its slot (ERC20 balances:
/// `topic_index = 2` on `Transfer`, `base_slot` the token's balance mapping).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MappingSpec {
    pub contract: Address,
    pub base_slot: U256,
    pub topic_index: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JournalSection {
    pub dir: PathBuf,
    pub blocks: u64,
}

/// `[services.engine.beacon]`: the consensus client's REST base URLs, tried
/// in order (local Lighthouse first). The top-up loop is the only reader
/// (EIP-8379 choreography); empty = no beacon sources.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BeaconSection {
    #[serde(default)]
    pub urls: Vec<String>,
    /// The beacon REST request budget.
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HttpSection {
    pub addr: String,
    pub port: u16,
}
