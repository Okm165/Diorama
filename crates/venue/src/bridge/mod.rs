//! The venue bridge: V's Core↔EVM boundary, mirrored.
//!
//! V is a fork of the real HyperEVM, so the *contracts* at the boundary are
//! real (CoreWriter `0x3333…`, the system addresses) but HyperCore is not
//! there to act on them. This bridge is the missing half:
//!
//! - **EVM→Core**: an ERC20 transfer to a token's system address credits the
//!   sender's Core spot balance (from the `Transfer` log — the docs' exact
//!   rule); a CoreDepositWallet `deposit` / `depositFor` (read from the call
//!   trace) credits the wallet its `destinationDex` names instead (`u32::MAX`
//!   spot, `0` the default perp dex);
//! - **CoreWriter actions**: every call to `0x3333…3333` (top-level *and*
//!   contract-internal, via the callTracer — a contract's action is
//!   attributed to the contract) decodes to a typed action; the sim applies
//!   the ones it models (limit orders, cancels by oid and cloid, USD class
//!   transfer, spot send, sendAsset, add API wallet, set abstraction), counts
//!   the rest;
//! - **Core→EVM**: a `sendAsset` naming a token's system address is completed
//!   the way the chain does it — a `transfer(recipient, amount)` call on the
//!   linked ERC20 **from** the system address (V runs auto-impersonate).
//!
//! The scan is anchored like the driver's: blocks at or below the fork pin
//! are the *source's* real blocks and are never scanned (their transfers are
//! not the devnet's); a re-pin re-anchors the cursor to the new pin.
pub(crate) mod corewriter;
pub(crate) mod metrics;
pub(crate) mod precompiles;
pub(crate) mod system;

use crate::error::{Error, Result};
use crate::feed::MarketFeed;
use crate::sim::fees::RowKind;
use crate::sim::order::CancelSpeed;
use crate::sim::transfer::{CoreToEvm, Wallet};
use crate::sim::{Applied, ClassTransfer, Direction};
use crate::sim::{Sim, TokenRef};
use crate::wire::UserAbstraction;
use alloy_consensus::Transaction as _;
use alloy_primitives::{Address, U256};
use alloy_rpc_types_eth::TransactionRequest;
use alloy_rpc_types_trace::geth::{CallFrame, GethTrace, TraceResult};
use corewriter::{CoreAction, CORE_WRITER};
use diorama_anvil::Rpc;
use metrics::BridgeMetrics;
use rust_decimal::Decimal;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use system::{TokenInfo, Transfer};

/// The bridge's declared deployment policy: the scan cadence and the devnet
/// gas stipend for the Core↔EVM system address.
#[derive(Debug, Clone, Copy)]
pub struct BridgePolicy {
    pub poll: Duration,
    pub system_gas_stipend: U256,
}

/// The two dex indices of a CoreWriter `sendAsset` (`u32::MAX` = the spot
/// wallet, otherwise the `perpDexs` position).
#[derive(Debug, Clone, Copy)]
struct DexRoute {
    source: u32,
    destination: u32,
}

/// Where an EVM→Core credit's log sits: its emitter, the same transaction's
/// earlier logs, and the transaction's call tree (for a CoreDepositWallet
/// route when the credit is not a plain system-address transfer).
#[derive(Clone, Copy)]
struct CreditSite<'a> {
    emitter: Address,
    prior: &'a [(Address, &'a alloy_primitives::LogData)],
    tx_index: Option<usize>,
    traces: Option<&'a [TraceResult]>,
}

impl DexRoute {
    fn new(source: u32, destination: u32) -> Self {
        Self {
            source,
            destination,
        }
    }

    fn spot_to_spot(self) -> bool {
        self.source == corewriter::SPOT_DEX && self.destination == corewriter::SPOT_DEX
    }
}

/// The bridge's own cursor and the persisted state it needs. The cursor lives
/// in the sim's state file (one state root per service).
pub struct Bridge {
    target_rpc: Rpc,
    sim: Arc<Sim>,
    feed: Arc<MarketFeed>,
    /// The scan cadence (the deployment's `bridge_poll_interval_ms`).
    poll: Duration,
    /// The devnet gas stipend for the Core↔EVM system address.
    system_gas_stipend: U256,
    /// The last head whose timestamp was observed (one header read per new
    /// block; the sim's served `time` follows the venue chain's clock).
    observed_head: std::sync::atomic::AtomicU64,
    /// The last scanned V block (0 = not anchored yet); persisted in the
    /// sim's state so a restart does not lose the boundary activity mined
    /// meanwhile.
    cursor: std::sync::atomic::AtomicU64,
    /// The precompile answers last written into V's mocks (the diff base of
    /// [`Self::mirror_precompiles`]); empty = write everything.
    mirrored: std::sync::Mutex<std::collections::HashMap<(Address, U256), precompiles::Answer>>,
    /// Whether a callTracer fault is already spoken (the warn rides its
    /// transition; a per-block fault must not warn once a block for hours).
    trace_fault_spoken: std::sync::atomic::AtomicBool,
    pub metrics: Arc<BridgeMetrics>,
}

impl Bridge {
    pub fn new(
        target_rpc: Rpc,
        sim: Arc<Sim>,
        feed: Arc<MarketFeed>,
        metrics: Arc<BridgeMetrics>,
        policy: BridgePolicy,
    ) -> Result<Self> {
        // A poisoned sim state must not read as "not anchored": that would
        // re-anchor at the head and skip the boundary activity mined while
        // the service was down.
        let cursor = sim.bridge_cursor()?;
        Ok(Self {
            target_rpc,
            sim,
            feed,
            poll: policy.poll,
            system_gas_stipend: policy.system_gas_stipend,
            observed_head: std::sync::atomic::AtomicU64::new(0),
            cursor: std::sync::atomic::AtomicU64::new(cursor),
            mirrored: std::sync::Mutex::default(),
            trace_fault_spoken: std::sync::atomic::AtomicBool::new(false),
            metrics,
        })
    }

    /// Run forever: one scan pass per configured interval.
    ///
    /// A persistent failure speaks on its **transition** and its repeats are
    /// debug: a state that never changes must not warn once a poll for hours
    /// while the facts on the ground stand still (the measured 2026-11-17
    /// projection-writer outage: one identical WARN per pass for hours).
    /// Recovery speaks once too.
    pub async fn run(self) {
        let mut spoken: Option<String> = None;
        loop {
            match self.pass().await {
                Ok(()) => {
                    if spoken.take().is_some() {
                        tracing::info!("venue bridge recovered");
                    }
                }
                Err(e) => {
                    // Warm-up is a readiness state, not a fault: the feed has
                    // no meta yet, the pass retries and nothing is lost.
                    let warming = matches!(e, Error::Warming);
                    let text = e.to_string();
                    if spoken.as_deref() != Some(text.as_str()) {
                        if warming {
                            tracing::debug!(error = %e, "venue bridge is waiting for the market plane");
                        } else {
                            tracing::warn!(error = %e, "venue bridge pass failed; will retry");
                        }
                        spoken = Some(text);
                    } else {
                        tracing::debug!(error = %e, "venue bridge pass still failing (unchanged)");
                    }
                }
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    /// One pass: anchor (pin-aware), then scan every new block.
    pub async fn pass(&self) -> Result<()> {
        let head = self.target_rpc.block_number().await?;
        self.observe_head_time(head).await?;
        let pin = self
            .target_rpc
            .fork_config()
            .await?
            .map(|fork| fork.block)
            .unwrap_or(0);
        let mut from = self.cursor.load(Ordering::Relaxed);
        if from == 0 || from < pin || from > head {
            // First pass, a re-pin, or a chain reset under us: anchor at the
            // devnet's own range (never scan the source's blocks).
            let anchor = head.max(pin);
            from = anchor;
            self.cursor.store(anchor, Ordering::Relaxed);
            self.sim.set_bridge_cursor(anchor)?;
            tracing::info!(block = anchor, pin, head, "venue bridge anchored");
        }
        for n in (from + 1)..=head {
            self.scan_block(n).await?;
            self.cursor.store(n, Ordering::Relaxed);
            self.sim.set_bridge_cursor(n)?;
            // One atomic write per block: the cursor and the block's effects
            // land together, so a crash mid-block re-scans instead of
            // half-applying (a duplicate credit is a silent balance lie).
            self.sim.save_if_dirty()?;
        }
        self.metrics
            .set_lag_blocks(head.saturating_sub(self.cursor.load(Ordering::Relaxed)));
        // The L1 read precompiles follow the sim (trades move them too, not
        // only the chain's blocks); a failure here never stalls the scan.
        if let Err(e) = self.mirror_precompiles(head).await {
            tracing::warn!(error = %e, "venue bridge: precompile mirror failed; will retry");
        }
        Ok(())
    }

    /// Keep V's L1 read precompiles (`precompiles` module docs) equal to the
    /// sim's Core state: install the mock where it is missing (first pass, a
    /// chain reset, a re-install by someone else), then write only the answers
    /// that changed and clear the ones that are gone.
    async fn mirror_precompiles(&self, head: u64) -> Result<()> {
        let Some(spot) = self.feed.spot_meta() else {
            return Ok(());
        };
        let tokens = system::token_registry(&spot);
        let code = precompiles::mock_code();
        let mut mirrored = {
            let mut guard = self
                .mirrored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        if self
            .target_rpc
            .code_at(precompiles::SPOT_BALANCE, head)
            .await?
            != code
        {
            for address in precompiles::MIRRORED {
                self.set_code(address, code.clone()).await?;
            }
            mirrored.clear();
            tracing::info!("venue bridge: L1 read precompile mocks installed");
        }
        let mut wanted = std::collections::HashMap::new();
        for user in self.sim.account_addresses()? {
            let Some(account) = self.sim.account(user)? else {
                continue;
            };
            for answer in precompiles::answers_of(user, &account, &self.feed, &tokens) {
                wanted.insert((answer.target, answer.slot()), answer);
            }
        }
        let result = self.write_answers(&mut mirrored, wanted).await;
        *self
            .mirrored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mirrored;
        result
    }

    /// Install the mock's runtime code at `address` (anvil's `anvil_setCode`;
    /// the RPC client has no typed wrapper for it).
    async fn set_code(&self, address: Address, code: alloy_primitives::Bytes) -> Result<()> {
        self.target_rpc
            .call_raw("anvil_setCode", (address, code))
            .await?;
        Ok(())
    }

    /// Write the answers that differ from `mirrored` and clear those no
    /// longer wanted, recording each in `mirrored` as it lands (a failure
    /// leaves the rest for the next pass).
    async fn write_answers(
        &self,
        mirrored: &mut std::collections::HashMap<(Address, U256), precompiles::Answer>,
        wanted: std::collections::HashMap<(Address, U256), precompiles::Answer>,
    ) -> Result<()> {
        let gone: Vec<(Address, U256)> = mirrored
            .keys()
            .filter(|key| !wanted.contains_key(key))
            .copied()
            .collect();
        for key in gone {
            if let Some(answer) = mirrored.get(&key) {
                let (slot, value) = answer.cleared();
                self.target_rpc
                    .anvil_set_storage_at(answer.target, slot, value)
                    .await?;
            }
            mirrored.remove(&key);
        }
        for (key, answer) in wanted {
            if mirrored.get(&key) == Some(&answer) {
                continue;
            }
            for (slot, value) in answer.storage() {
                self.target_rpc
                    .anvil_set_storage_at(answer.target, slot, value)
                    .await?;
            }
            mirrored.insert(key, answer);
        }
        Ok(())
    }

    /// Keep the sim's served `time` on the venue chain's clock: one header
    /// read per new head (their harness jumps every chain forward; a venue
    /// read must not look stale afterwards).
    async fn observe_head_time(&self, head: u64) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.observed_head.load(Ordering::Relaxed) == head {
            return Ok(());
        }
        let block = self
            .target_rpc
            .block_by_number(head, diorama_anvil::Txs::Hashes)
            .await?;
        let ms = block.header.timestamp.saturating_mul(1_000);
        self.sim.observe_chain_time(ms);
        self.metrics.set_head_time_ms(ms);
        self.observed_head.store(head, Ordering::Relaxed);
        Ok(())
    }

    /// Decode one block's boundary activity and apply it.
    async fn scan_block(&self, n: u64) -> Result<()> {
        let block = self
            .target_rpc
            .block_by_number(n, diorama_anvil::Txs::Full)
            .await?;
        if block.transactions.is_empty() {
            return Ok(());
        }
        let Some(spot) = self.feed.spot_meta() else {
            // Warm-up: the pass is retried; the block is not lost.
            return Err(Error::Warming);
        };
        let tokens = system::token_registry(&spot);

        // The docs' pre-existence rule (interaction timings): the snapshot is
        // taken *before* this block's credits, so an EVM→Core transfer that
        // initializes an account in the same block still cannot act.
        let pre_block = self.sim.account_addresses()?;

        // One call-trace read per block: the EVM→Core deposit routes and the
        // contract-internal CoreWriter calls share it. A trace fault degrades
        // both (deposits land in spot; internal actions are missed) and is
        // counted, never fatal.
        let traces = self.block_traces(n).await;

        // EVM→Core: the docs' intra-block step 3.
        self.apply_credits(n, &tokens, traces.as_deref()).await?;

        // CoreWriter: top-level txs plus contract-internal calls. The Core
        // sorts a block's actions by category before applying them (docs:
        // non-order actions, then cancels, then actions that send Gtc or Ioc
        // orders; within a category, the proposed order) — the bridge
        // reproduces that order. The consensus batches inside a block are not
        // visible from the EVM side; one batch per block is the usual case.
        let mut calls = self.corewriter_calls(&block, traces.as_deref()).await?;
        calls.sort_by_key(|(_, action)| action_rank(action));
        let (calls, refused) = callers_eligible(&pre_block, calls);
        if refused > 0 {
            self.metrics.inc_refusals_by(refused as u64);
            tracing::warn!(
                block = n,
                refused,
                "CoreWriter actions refused: the account must exist on HyperCore before the block (docs: interaction timings)"
            );
        }
        for (caller, action) in calls {
            self.apply_action(caller, action, &tokens).await?;
        }
        Ok(())
    }

    /// The block's EVM→Core side (the docs' intra-block step 3: "EVM -> Core
    /// transfers are processed" before the CoreWriter actions): HYPE's system
    /// contract (`Received`) and every token's system-address transfers,
    /// from the receipts' logs.
    async fn apply_credits(
        &self,
        n: u64,
        tokens: &[TokenInfo],
        traces: Option<&[TraceResult]>,
    ) -> Result<()> {
        let receipts = self.target_rpc.receipts(n).await?;
        for receipt in &receipts {
            // The transaction's index names its call tree when the deposit
            // carries a CoreDepositWallet route.
            let tx_index = receipt.transaction_index.and_then(|i| usize::try_from(i).ok());
            // The logs decoded once, with their emitters, so a helper-hop
            // credit can look back at the same transaction's funding leg.
            let logs: Vec<(Address, &alloy_primitives::LogData)> = receipt
                .logs()
                .iter()
                .map(|log| (log.address(), log.data()))
                .collect();
            for (index, log) in receipt.logs().iter().enumerate() {
                // HYPE's boundary is the system contract's `Received` event
                // (docs): a tx value sent to `0x2222…2` credits Core HYPE.
                if log.address() == system::HYPE_SYSTEM {
                    self.apply_hype_credit(log.data(), tokens)?;
                    continue;
                }
                let Some(transfer) = system::transfer_of(log.data()) else {
                    continue;
                };
                self.apply_credit(
                    &transfer,
                    CreditSite {
                        emitter: log.address(),
                        prior: &logs[..index],
                        tx_index,
                        traces,
                    },
                    tokens,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// The block's call traces, one tree per transaction, or `None` when the
    /// node refuses them. A trace fault is counted once and named: deposits
    /// then land in spot and contract-internal CoreWriter calls are missed
    /// for this block.
    async fn block_traces(&self, n: u64) -> Option<Vec<TraceResult>> {
        match self.target_rpc.trace_block_calls(n).await {
            Ok(traces) => {
                if self.trace_fault_spoken.swap(false, Ordering::Relaxed) {
                    tracing::info!(block = n, "callTracer recovered");
                }
                Some(traces)
            }
            Err(e) => {
                self.metrics.inc_trace_faults();
                if !self.trace_fault_spoken.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        block = n,
                        error = %e,
                        "callTracer unavailable; deposits are credited to spot and contract-internal CoreWriter calls are not seen this block"
                    );
                }
                None
            }
        }
    }

    /// Every CoreWriter call in the block with its Core account (the calling
    /// address). The callTracer includes the top-level frames, so traces are
    /// the single source when available; a trace fault degrades to top-level
    /// txs only (counted — contract-internal calls are missed that block).
    async fn corewriter_calls(
        &self,
        block: &alloy_rpc_types_eth::Block,
        traces: Option<&[TraceResult]>,
    ) -> Result<Vec<(Address, CoreAction)>> {
        if let Some(traces) = traces {
            let mut out = Vec::new();
            for trace in traces {
                collect_internal(trace, &mut out);
            }
            return Ok(out);
        }
        let mut out = Vec::new();
        for tx in block.transactions.txns() {
            if tx.to() == Some(CORE_WRITER) {
                out.push((tx.inner.signer(), corewriter::decode_calldata(tx.input())));
            }
        }
        Ok(out)
    }

    // TRUST: value in = value recorded (token-admission-policy). The guards:
    // a Transfer log from the token's linked EVM contract credits its sender;
    // an entry point's own self-transfer is credited to the same-transaction
    // funding depositor; the Core amount is the log's exact value converted by
    // the pinned decimals.
    /// EVM→Core credit from one transfer log (the linked token's own transfer,
    /// or an entry-point self-transfer with a same-transaction funding leg).
    async fn apply_credit(
        &self,
        transfer: &Transfer,
        site: CreditSite<'_>,
        tokens: &[TokenInfo],
    ) -> Result<()> {
        // The linked token's own log is the ordinary deposit. When a bridge
        // helper moves the tokens on, the helper's self-transfer is resolved
        // back to the depositor that funded it earlier in the same
        // transaction. Both rules refuse a self-transfer that no funding leg
        // backs; the linked token's own self-transfer is never credited (the
        // measured 2026-10-31 USDC deposit credited the token contract
        // itself).
        let credit = system::credit_of(transfer, tokens, site.emitter)
            .or_else(|| system::hop_credit_of(transfer, site.prior, tokens, site.emitter));
        let Some(credit) = credit else {
            if transfer.from == site.emitter {
                tracing::warn!(
                    from = %transfer.from,
                    to = %transfer.to,
                    value = %transfer.value,
                    "bridge: EVM→Core transfer originates at its emitter, and no earlier same-transaction transfer into the emitter funds it — refusing to credit"
                );
            }
            return Ok(());
        };
        let (recipient, wallet) = self.deposit_destination(&credit, transfer.value, site);
        self.sim.credit_evm_deposit_to(
            (recipient, &wallet),
            TokenRef {
                index: credit.token.index,
                coin: &credit.token.name,
            },
            credit.amount,
            &self.feed,
        )?;
        self.metrics.inc_credits();
        tracing::info!(
            from = %credit.sender,
            to = %recipient,
            token = %credit.token.name,
            amount = %credit.amount,
            wallet = ?wallet,
            "bridge: EVM→Core credit"
        );
        Ok(())
    }

    /// The Core account and wallet a deposit lands in. A plain transfer to
    /// the system address, and any deposit whose wallet call cannot be read,
    /// credits the sender's spot wallet. A CoreDepositWallet `deposit` /
    /// `depositFor` names its own: `destinationDex` `u32::MAX` is the spot
    /// wallet, any other index the `perpDexs` position (`0` the default perp
    /// dex), and `depositFor` credits its recipient. A dex the registry does
    /// not list, or one that does not collateralise in the token, falls back
    /// to spot (the funds stay visible rather than vanishing).
    fn deposit_destination(
        &self,
        credit: &system::EvmCredit<'_>,
        value: U256,
        site: CreditSite<'_>,
    ) -> (Address, Wallet) {
        let spot = (credit.sender, Wallet::Spot);
        let Some(evm) = credit.token.evm else {
            return spot;
        };
        let Some(tx_index) = site.tx_index else {
            return spot;
        };
        let Some(frame) = site
            .traces
            .and_then(|traces| traces.get(tx_index))
            .and_then(|trace| trace.success())
            .and_then(|trace| match trace {
                GethTrace::CallTracer(frame) => Some(frame),
                _ => None,
            })
        else {
            return spot;
        };
        let Some(route) = deposit_route_in(frame, evm.address, credit.sender, value) else {
            return spot;
        };
        if route.dex == corewriter::SPOT_DEX {
            return (route.recipient, Wallet::Spot);
        }
        let collateral = |dex: &str| self.feed.collateral_token_of(dex) == credit.token.index;
        match wallet_of(&self.feed, route.dex) {
            Some(Wallet::Perp(dex)) if collateral(&dex) => (route.recipient, Wallet::Perp(dex)),
            _ => {
                tracing::warn!(
                    dex = route.dex,
                    token = %credit.token.name,
                    "bridge: deposit names a dex the registry does not list or that does not take the token; credited to spot"
                );
                (route.recipient, Wallet::Spot)
            }
        }
    }

    /// The EVM→Core HYPE credit (the system contract's `Received` event).
    /// The emitter check is the address itself: only the real system contract
    /// can emit a credit, never a look-alike.
    fn apply_hype_credit(
        &self,
        data: &alloy_primitives::LogData,
        tokens: &[TokenInfo],
    ) -> Result<()> {
        let Some(token) = tokens.iter().find(|t| t.name == "HYPE") else {
            return Ok(());
        };
        let Some(credit) = system::hype_received_of(data, token) else {
            return Ok(());
        };
        self.sim.credit_evm_deposit(
            credit.sender,
            TokenRef {
                index: token.index,
                coin: &token.name,
            },
            credit.amount,
            &self.feed,
        )?;
        self.metrics.inc_credits();
        tracing::info!(from = %credit.sender, amount = %credit.amount, "bridge: EVM→Core HYPE credit");
        Ok(())
    }

    /// Apply one decoded action to the sim.
    async fn apply_action(
        &self,
        caller: Address,
        action: CoreAction,
        tokens: &[TokenInfo],
    ) -> Result<()> {
        self.metrics.count_action(action.id());
        match action {
            CoreAction::UsdClassTransfer { ntl, direction } => {
                self.usd_class_transfer(caller, ntl, direction, tokens)?;
            }
            CoreAction::SpotSend {
                destination,
                token,
                wei,
            } => {
                if let Some(info) = self.token_info(tokens, token) {
                    self.spot_send(caller, destination, info, wei)?;
                }
            }
            CoreAction::SendAsset {
                destination,
                source_dex,
                destination_dex,
                token,
                wei,
                ..
            } => {
                if let Some(info) = self.token_info(tokens, token) {
                    let route = DexRoute::new(source_dex, destination_dex);
                    self.send_asset((caller, destination), info, wei, route)
                        .await?;
                }
            }
            CoreAction::AddApiWallet { wallet, name } => {
                self.add_api_wallet(caller, wallet, &name)?;
            }
            CoreAction::SetAbstraction { user, abstraction } => {
                self.set_abstraction(user, abstraction);
            }
            order @ CoreAction::LimitOrder { .. } => self.limit_order(caller, &order),
            action @ (CoreAction::CancelByOid { .. } | CoreAction::CancelByCloid { .. }) => {
                self.core_cancel(caller, &action);
            }
            CoreAction::Unmodeled { .. } => {}
            CoreAction::Malformed => self.metrics.inc_malformed(),
        }
        Ok(())
    }

    /// The CoreWriter cancels (ids 10/11): resolve the asset, then the sim's
    /// own cancel — the venue's refusal string rides the log.
    fn core_cancel(&self, caller: Address, action: &CoreAction) {
        let (coin, outcome) = match action {
            CoreAction::CancelByOid { asset, oid } => {
                let Some(coin) = self.coin_of(*asset) else {
                    self.metrics.inc_refusals();
                    tracing::warn!(account = %caller, asset, "bridge: cancel for an unknown asset refused");
                    return;
                };
                (
                    coin.clone(),
                    self.sim.cancel(caller, &coin, *oid, CancelSpeed::Normal),
                )
            }
            CoreAction::CancelByCloid { asset, cloid } => {
                let Some(coin) = self.coin_of(*asset) else {
                    self.metrics.inc_refusals();
                    tracing::warn!(account = %caller, asset, "bridge: cancelByCloid for an unknown asset refused");
                    return;
                };
                (
                    coin.clone(),
                    self.sim.cancel_by_cloid(
                        caller,
                        &coin,
                        alloy_primitives::B128::from(*cloid),
                        CancelSpeed::Normal,
                    ),
                )
            }
            _ => return,
        };
        match outcome {
            Ok(()) => {
                tracing::info!(account = %caller, coin = %coin, "bridge: CoreWriter cancel executed");
            }
            Err(e) => {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, coin = %coin, error = %e, "bridge: CoreWriter cancel refused");
            }
        }
    }

    /// The asset index -> coin map the CoreWriter actions address (`None` =
    /// an index no loaded dex carries: a named refusal upstream). The
    /// namespace is the feed's: the default dex's positional indices plus the
    /// HIP-3 `100000 + perp_dex_index*10000 + universe_index` (dex position
    /// from the upstream `perpDexs` order).
    fn coin_of(&self, asset: u32) -> Option<String> {
        self.feed.coin_of_asset(asset)
    }

    /// The CoreWriter limit order (id 1): prices and sizes arrive as 10^8 ×
    /// the human value and the tif byte is the docs' own (1 `Alo`, 2 `Gtc`,
    /// 3 `Ioc`). The order fills against the real book through the same lane
    /// as `/exchange` and `/control/order` — one lane, three doors. An
    /// `Alo`/`Gtc` order rests in the sim's book; a refused fill (no depth,
    /// no margin, unknown asset) is counted, never retried.
    fn limit_order(&self, caller: Address, action: &CoreAction) {
        let CoreAction::LimitOrder { asset, tif, .. } = action else {
            return;
        };
        let Some(tif) = crate::sim::order::Tif::from_corewriter(*tif) else {
            self.metrics.inc_malformed();
            tracing::warn!(account = %caller, tif, "bridge: CoreWriter order with an unknown tif byte");
            return;
        };
        let Some(coin) = self.coin_of(*asset) else {
            self.metrics.inc_refusals();
            tracing::warn!(account = %caller, asset, "bridge: CoreWriter order for an unknown asset refused");
            return;
        };
        let Some(order) = core_order(coin, action, tif) else {
            self.metrics.inc_refusals();
            tracing::warn!(account = %caller, asset, "bridge: CoreWriter order for an unknown asset refused");
            return;
        };
        match self.sim.place(&self.feed, caller, &order) {
            Ok(placed) => {
                if let Some(fill) = &placed.fill {
                    tracing::info!(account = %caller, coin = %order.coin, sz = %fill.total_sz, avg_px = %fill.avg_px, "bridge: CoreWriter order filled");
                }
                if let Some(oid) = placed.resting {
                    tracing::info!(account = %caller, coin = %order.coin, oid, "bridge: CoreWriter order resting");
                }
            }
            Err(e) => {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, coin = %order.coin, error = %e, "bridge: CoreWriter order refused");
            }
        }
    }

    /// `usdClassTransfer`: USDC between the spot and perp wallets.
    fn usd_class_transfer(
        &self,
        caller: Address,
        ntl: u64,
        direction: Direction,
        tokens: &[TokenInfo],
    ) -> Result<()> {
        let Some(usdc) = system::by_name(tokens, "USDC") else {
            return Err(Error::Warming);
        };
        // Action 7 carries the *perp class's* USD (1e6), not the spot token's
        // core wei: the margin agent's recall reads the perp class's
        // withdrawable precompile (1e6) and converts ×100 only for the
        // spot-class bridge leg (`HLConversions.perpToWei`). Decoding at the
        // spot scale read the recall 1/100 small — the measured
        // 0.15-of-15.0 leg that stranded the recovery sweep.
        let Some(amount) = usd_class_amount(ntl) else {
            self.metrics.inc_refusals();
            tracing::warn!(
                wei = ntl,
                "bridge: usdClassTransfer amount is not representable; refused"
            );
            return Ok(());
        };
        let applied = self.sim.usd_class_transfer(
            caller,
            &ClassTransfer {
                token: TokenRef {
                    index: usdc.index,
                    coin: &usdc.name,
                },
                amount,
                direction,
            },
            &self.feed,
        )?;
        match applied {
            Applied::Applied => {
                tracing::info!(account = %caller, amount = %amount, ?direction, "bridge: USD class transfer");
            }
            Applied::Refused => {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, amount = %amount, ?direction, "bridge: USD class transfer refused (insufficient balance)");
            }
        }
        Ok(())
    }

    /// The registry entry for a wire token index; an unknown index is counted
    /// and refused (the bridge never guesses a token).
    fn token_info<'a>(&self, tokens: &'a [TokenInfo], token: u64) -> Option<&'a TokenInfo> {
        if let Some(info) = system::by_index(tokens, u32::try_from(token).ok()?) {
            return Some(info);
        }
        self.metrics.inc_refusals();
        None
    }

    /// `spotSend`: spot→spot inside Core.
    fn spot_send(
        &self,
        caller: Address,
        destination: Address,
        info: &TokenInfo,
        wei: u64,
    ) -> Result<()> {
        let Some(amount) = system::core_to_human(wei, info.wei_decimals) else {
            self.metrics.inc_refusals();
            tracing::warn!(wei, "bridge: spotSend amount is not representable; refused");
            return Ok(());
        };
        let applied = self.sim.spot_send(
            (caller, destination),
            TokenRef {
                index: info.index,
                coin: &info.name,
            },
            amount,
            (RowKind::SpotTransfer, &self.feed),
        )?;
        if matches!(applied, Applied::Refused) {
            self.metrics.inc_refusals();
            tracing::warn!(account = %caller, amount = %amount, "bridge: spot send refused (insufficient balance)");
        }
        Ok(())
    }

    /// `addApiWallet`: register the agent on the account.
    fn add_api_wallet(&self, caller: Address, wallet: Address, name: &str) -> Result<()> {
        self.sim.note_agent(caller, wallet, name)?;
        tracing::info!(account = %caller, wallet = %wallet, name, "bridge: API wallet registered");
        Ok(())
    }

    /// `setAbstraction`: 1 = disabled, 2 = unified account; any other code is
    /// counted and never applied. 3 (portfolio margin) reaches the sim, which
    /// refuses it by name — its cross-asset portfolio is the venue's own
    /// accounting — and the refusal is counted here, never a block failure.
    fn set_abstraction(&self, user: Address, abstraction: u8) {
        let mode = match abstraction {
            1 => UserAbstraction::Disabled,
            2 => UserAbstraction::UnifiedAccount,
            3 => UserAbstraction::PortfolioMargin,
            _ => {
                self.metrics.inc_refusals();
                return;
            }
        };
        match self.sim.set_mode(user, mode, &self.feed) {
            Ok(()) => tracing::info!(account = %user, ?mode, "bridge: abstraction set"),
            Err(e) => {
                self.metrics.inc_refusals();
                tracing::warn!(account = %user, error = %e, "bridge: abstraction refused");
            }
        }
    }

    /// `sendAsset`: spot→spot inside Core, Core→EVM when the destination is
    /// the token's system address (completed by a system-address transfer),
    /// and between the spot wallet and the perp dexes' clearinghouses (or two
    /// dexes) otherwise.
    #[allow(clippy::too_many_lines)] // one rendering/transition table: splitting it would hide the field-to-line mapping
    async fn send_asset(
        &self,
        (caller, destination): (Address, Address),
        info: &TokenInfo,
        wei: u64,
        route: DexRoute,
    ) -> Result<()> {
        let Some(amount) = system::core_to_human(wei, info.wei_decimals) else {
            self.metrics.inc_refusals();
            tracing::warn!(
                wei,
                "bridge: sendAsset amount is not representable; refused"
            );
            return Ok(());
        };
        if !route.spot_to_spot() {
            // A perp dex is an endpoint: the move is between ledgers (the
            // token-checked, margin-bounded `sendAsset` of the sim), never to
            // the EVM side.
            if is_system_destination(destination, info) {
                self.metrics.inc_refusals();
                tracing::warn!(
                    account = %caller,
                    "bridge: sendAsset to a system address from a perp dex refused (Core→EVM leaves the spot wallet only)"
                );
                return Ok(());
            }
            return self.send_between_wallets((caller, destination), info, amount, route);
        }
        if is_system_destination(destination, info) {
            // The HyperEVM gas is paid **in kind** when the wallet cannot pay it
            // in HYPE: a transfer of the whole free balance — what
            // `recallAllFromCore` asks for — is reduced by the gas rather than
            // refused, so the account can always move everything it holds. The
            // gas still appears on the ledger row (its `fee`), and the EVM side
            // receives what the Core side debited.
            let amount = self.sim.core_to_evm_amount_net_of_gas(
                caller,
                TokenRef {
                    index: info.index,
                    coin: &info.name,
                },
                amount,
                &self.feed,
            )?;
            if amount.is_zero() {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, "bridge: Core→EVM amount is zero after the in-kind gas; refused");
                return Ok(());
            }
            if !self.core_to_evm_allowed(caller, info, amount)? {
                return Ok(());
            }
            // Core→EVM: debit the caller (the amount, the HyperEVM gas and any
            // owed activation), then complete on the EVM side.
            let applied = self.sim.debit_core_to_evm(
                &CoreToEvm {
                    from: caller,
                    destination,
                    token: TokenRef {
                        index: info.index,
                        coin: &info.name,
                    },
                    amount,
                    kind: RowKind::Send,
                },
                &self.feed,
            )?;
            if matches!(applied, Applied::Refused) {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, amount = %amount, "bridge: Core→EVM refused (insufficient balance or fees)");
                return Ok(());
            }
            self.complete_core_to_evm(&caller, info, amount).await?;
        } else {
            let applied = self.sim.spot_send(
                (caller, destination),
                TokenRef {
                    index: info.index,
                    coin: &info.name,
                },
                amount,
                (RowKind::SpotTransfer, &self.feed),
            )?;
            if matches!(applied, Applied::Refused) {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, amount = %amount, "bridge: sendAsset refused (insufficient balance)");
            }
        }
        Ok(())
    }

    /// A `sendAsset` with a perp dex at either end: the sim moves the token
    /// between the two wallets (refusals are counted and logged, never a block
    /// failure).
    fn send_between_wallets(
        &self,
        (caller, destination): (Address, Address),
        info: &TokenInfo,
        amount: Decimal,
        route: DexRoute,
    ) -> Result<()> {
        let (Some(source), Some(target)) = (
            wallet_of(&self.feed, route.source),
            wallet_of(&self.feed, route.destination),
        ) else {
            self.metrics.inc_refusals();
            tracing::warn!(
                account = %caller,
                source_dex = route.source,
                destination_dex = route.destination,
                "bridge: sendAsset names a dex index the registry does not list; refused"
            );
            return Ok(());
        };
        let send = crate::sim::transfer::AssetSend {
            from: caller,
            to: destination,
            token: TokenRef {
                index: info.index,
                coin: &info.name,
            },
            amount,
            source,
            destination: target,
            kind: RowKind::Send,
        };
        match self.sim.send_asset(&send, &self.feed) {
            Ok(()) => {
                tracing::info!(account = %caller, to = %destination, token = %info.name, amount = %amount, "bridge: sendAsset between wallets");
                Ok(())
            }
            Err(Error::BadRequest { reason }) => {
                self.metrics.inc_refusals();
                tracing::warn!(account = %caller, amount = %amount, %reason, "bridge: sendAsset between wallets refused");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The Core→EVM transfer bound: the venue's rule bounds the move by the
    /// account's **spot available after maintenance**, not by the spot balance
    /// and not by the perp class's `withdrawable`. A control-patched or
    /// insolvent account can still hold spot cash while its equity is below
    /// the transfer floor; 4a withdrew 0.55 with `withdrawable=0` one block
    /// before its deficit deposit. But a unified account's spot principal is a
    /// **separate ledger** from the perp wallet (the live `cf16` recovery:
    /// 240.510247 spot against 0.000000455 perp), so the perp figure is the
    /// wrong bound for a spot→EVM bridge — it refused the whole recovery leg.
    /// The collateral token is bounded by `tokenToAvailableAfterMaintenance`;
    /// other spot tokens are holdings, bounded by the balance alone.
    fn core_to_evm_allowed(
        &self,
        caller: Address,
        info: &TokenInfo,
        amount: Decimal,
    ) -> Result<bool> {
        if info.index != crate::sim::account::COLLATERAL_TOKEN {
            return Ok(true);
        }
        let Some(account) = self.sim.account(caller)? else {
            self.metrics.inc_refusals();
            tracing::warn!(account = %caller, amount = %amount, "bridge: Core→EVM refused (unknown account)");
            return Ok(false);
        };
        if let Some(bound) =
            crate::sim::account::spot_bridge_bound(&account, &self.feed, info.index)?
        {
            if amount > bound {
                self.metrics.inc_refusals();
                tracing::warn!(
                    account = %caller,
                    amount = %amount,
                    available = %bound,
                    "bridge: Core→EVM refused (amount exceeds spot available after maintenance)"
                );
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Give `address` the deployment's gas stipend unless it already holds
    /// at least that much. The measured bug (2026-11-17, venue-sim logging
    /// `the write did not mine within 10000 ms` once every 11 s for hours):
    /// the gate was `balance.is_zero()`, so a writer holding ~2.3e-5 HYPE —
    /// real, but less than one projection tx's up-front cost — was never
    /// topped up. The stipend is 1 HYPE, orders of magnitude above a write's
    /// cost: topping up *below* the stipend (not only at zero) keeps the next
    /// write valid without guessing a per-tx fee. A balance-read fault
    /// propagates: it must not be read as "empty" and funded over a broken
    /// RPC.
    async fn ensure_gas(&self, address: Address) -> Result<()> {
        let balance = self.target_rpc.balance_latest(address).await?;
        if needs_stipend(balance, self.system_gas_stipend) {
            self.target_rpc
                .anvil_set_balance(address, self.system_gas_stipend)
                .await?;
        }
        Ok(())
    }

    /// The completion tx: `transfer(caller, amount)` on the linked ERC20 from
    /// the system address (auto-impersonate). It lands with the devnet's next
    /// mined block, like the real chain's system tx.
    async fn complete_core_to_evm(
        &self,
        recipient: &Address,
        info: &TokenInfo,
        amount: Decimal,
    ) -> Result<()> {
        let Some(evm) = info.evm else {
            return Err(system::no_evm_link(info));
        };
        let evm_decimals = info.wei_decimals as i32 + evm.extra_decimals;
        let Some(value) = system::human_to_evm(amount, evm_decimals) else {
            self.metrics.inc_refusals();
            tracing::warn!(amount = %amount, "bridge: Core→EVM amount is not representable in EVM wei; refused");
            return Ok(());
        };
        let from = system::system_address(u64::from(info.index));
        // The system address pays gas on V (the real chain's system txs do
        // not); keep it at the deployment's declared stipend so the pool's
        // balance check passes.
        self.ensure_gas(from).await?;
        let tx = TransactionRequest::default()
            .from(from)
            .to(evm.address)
            .input(system::transfer_calldata(*recipient, value).into());
        // Waited to the receipt: the completion's cursor may only advance on
        // a write that actually landed (see send_projection).
        let receipt = self.target_rpc.send_transaction_confirmed(tx).await?;
        self.metrics.inc_completions();
        tracing::info!(
            to = %recipient,
            token = %info.name,
            amount = %amount,
            tx = %receipt.transaction_hash,
            "bridge: Core→EVM completion confirmed"
        );
        Ok(())
    }
}

/// Action 7's `ntl` as the human decimal the sim keeps: the *perp class's*
/// USD (1e6) — `system::PERP_USD_DECIMALS`, not the spot token's core wei.
/// Pure, so the unit rule is testable without a chain.
fn usd_class_amount(ntl: u64) -> Option<Decimal> {
    system::core_to_human(ntl, system::PERP_USD_DECIMALS)
}

/// The wallet a CoreWriter dex index names: `u32::MAX` is the spot wallet,
/// any other index the dex at that `perpDexs` position (`None` = unlisted).
fn wallet_of(feed: &MarketFeed, dex: u32) -> Option<Wallet> {
    if dex == corewriter::SPOT_DEX {
        return Some(Wallet::Spot);
    }
    feed.dex_name_at(dex).map(Wallet::Perp)
}

/// Whether `destination` is the token's Core↔EVM system address.
fn is_system_destination(destination: Address, info: &TokenInfo) -> bool {
    destination == system::system_address(u64::from(info.index))
}

/// Whether a funded mirror sender needs its stipend topped up: any balance
/// below the stipend, not only a zero one. The live bug this answers is a
/// writer holding *some* HYPE but less than one write's up-front cost — anvil
/// admits the tx (no balance check for an impersonated sender) and the miner
/// drops it, so the write silently never mines.
fn needs_stipend(balance: U256, stipend: U256) -> bool {
    balance < stipend
}


/// The Core's intra-block action order (docs: "Within a block, actions are
/// sorted within each consensus batch as 1. Actions that do not send GTC or
/// IOC orders to any book 2. Cancels 3. Actions that send at least one GTC or
/// IOC … Within each category, actions are sorted in the order they were
/// proposed"). An `Alo` (post-only, tif byte 1) cannot match, so it sorts
/// with the non-order actions; `Gtc`/`Ioc` (bytes 2/3) are the book-sending
/// category. `sort_by_key` is stable, so each category keeps the proposed
/// order.
/// The docs' pre-existence rule (interaction timings): "the account
/// performing the CoreWriter action must exist on HyperCore before the EVM
/// block is built. An EVM -> Core transfer to initialize the account in the
/// same block will still result in the CoreWriter action being rejected."
/// The bridge snapshots the accounts before the block's credits and filters
/// the calls through this — pure, so the rule is testable without a chain.
fn callers_eligible(
    pre_block: &std::collections::HashSet<Address>,
    calls: Vec<(Address, CoreAction)>,
) -> (Vec<(Address, CoreAction)>, usize) {
    let mut refused = 0;
    let eligible = calls
        .into_iter()
        .filter(|(caller, _)| {
            let known = pre_block.contains(caller);
            if !known {
                refused += 1;
            }
            known
        })
        .collect();
    (eligible, refused)
}

fn action_rank(action: &CoreAction) -> u8 {
    match action {
        CoreAction::CancelByOid { .. } | CoreAction::CancelByCloid { .. } => 1,
        CoreAction::LimitOrder { tif, .. } if *tif == 2 || *tif == 3 => 2,
        _ => 0,
    }
}

/// The CoreDepositWallet call (`deposit` / `depositFor`) inside a call tree
/// that deposited `value` for `depositor`: its route on Core. Only a
/// successful call to the token's linked contract, made by the account whose
/// funds moved and carrying exactly the amount that moved, counts.
fn deposit_route_in(
    frame: &CallFrame,
    wallet: Address,
    depositor: Address,
    value: U256,
) -> Option<system::DepositRoute> {
    if frame.to == Some(wallet) && frame.from == depositor && frame.error.is_none() {
        if let Some((route, amount)) = system::deposit_call_of(frame.from, &frame.input) {
            if amount == value {
                return Some(route);
            }
        }
    }
    frame
        .calls
        .iter()
        .find_map(|child| deposit_route_in(child, wallet, depositor, value))
}

/// Collect CoreWriter calls from a trace tree (frame order = execution order).
fn collect_internal(trace: &TraceResult, out: &mut Vec<(Address, CoreAction)>) {
    if let Some(GethTrace::CallTracer(frame)) = trace.success() {
        walk_frame(frame, out);
    }
}

fn walk_frame(frame: &CallFrame, out: &mut Vec<(Address, CoreAction)>) {
    if frame.to == Some(CORE_WRITER) && !frame.input.is_empty() {
        out.push((frame.from, corewriter::decode_calldata(&frame.input)));
    }
    for child in &frame.calls {
        walk_frame(child, out);
    }
}

/// The CoreWriter order's units (docs, pinned): prices and sizes are 10^8 ×
/// the human value, and the coin comes from the feed's asset-id resolution
/// ([`crate::feed::MarketFeed::coin_of_asset`], so a HIP-3
/// `100000 + …` index lands on its own market). The tif comes in already
/// mapped (`Tif::from_corewriter`, one home).
fn core_order(
    coin: String,
    action: &CoreAction,
    tif: crate::sim::order::Tif,
) -> Option<crate::sim::order::Order> {
    let CoreAction::LimitOrder {
        side,
        limit_px,
        sz,
        reduce_only,
        cloid,
        ..
    } = action
    else {
        return None;
    };
    let scale = Decimal::from(100_000_000u64);
    Some(crate::sim::order::Order {
        coin,
        is_buy: side.is_buy(),
        size: Decimal::from(*sz) / scale,
        limit_px: Some(Decimal::from(*limit_px) / scale),
        tif,
        reduce_only: *reduce_only,
        // The CoreWriter payload carries the cloid as a uint128 (docs,
        // action 1); zero means "none" (the wire's absent value).
        cloid: (*cloid != 0).then(|| alloy_primitives::B128::from(*cloid)),
        // The CoreWriter has no trigger variant: limit orders only.
        trigger: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `sendAsset`'s dex fields are wallet names: `u32::MAX` is the spot
    /// wallet and any other index is the dex at that `perpDexs` position (the
    /// default dex is index 0), so an unlisted index has no wallet at all.
    #[test]
    fn a_send_assets_dex_index_names_a_wallet() {
        let feed = MarketFeed::memory(Vec::new());
        let now = crate::now_ms();
        feed.put_dex_meta(
            "xyz".to_string(),
            crate::sim::meta_of(&[("xyz:TSLA", 10)]),
            now,
        );
        feed.put_dex_meta(
            "abc".to_string(),
            crate::sim::meta_of(&[("abc:GOLD", 10)]),
            now,
        );
        assert!(matches!(
            wallet_of(&feed, corewriter::SPOT_DEX),
            Some(Wallet::Spot)
        ));
        // No registry: `["", "abc", "xyz"]`, default dex first then sorted.
        let names: Vec<Option<String>> = [0, 1, 2, 3]
            .into_iter()
            .map(|dex| match wallet_of(&feed, dex) {
                Some(Wallet::Perp(name)) => Some(name),
                Some(Wallet::Spot) => panic!("index {dex} is not the spot wallet"),
                None => None,
            })
            .collect();
        assert_eq!(
            names,
            [Some(String::new()), Some("abc".into()), Some("xyz".into()), None]
        );
        assert!(DexRoute::new(corewriter::SPOT_DEX, corewriter::SPOT_DEX).spot_to_spot());
        assert!(!DexRoute::new(corewriter::SPOT_DEX, 1).spot_to_spot());
        assert!(!DexRoute::new(1, corewriter::SPOT_DEX).spot_to_spot());
        assert!(!DexRoute::new(1, 2).spot_to_spot());
    }

    /// The projection's unit rule: the mocks store raw core wei / raw USD
    /// 1e6, floored like every other Core→EVM conversion, and an
    #[test]
    fn a_balance_below_the_stipend_is_topped_up() {
        let stipend = U256::from(1_000_000_000_000_000_000u128);
        assert!(
            needs_stipend(U256::ZERO, stipend),
            "an empty writer is funded"
        );
        assert!(
            needs_stipend(U256::from(22_955_149_261_668u128), stipend),
            "a dust balance below one write's cost is funded too"
        );
        assert!(
            !needs_stipend(stipend, stipend),
            "a writer already holding the stipend is left alone"
        );
        assert!(!needs_stipend(stipend + U256::from(1), stipend));
    }

    fn usd_transfer_input(ntl: u64) -> Vec<u8> {
        let mut input = vec![0x01, 0x00, 0x00, 0x07];
        input.extend_from_slice(&U256::from(ntl).to_be_bytes::<32>());
        input.extend_from_slice(&U256::from(1u64).to_be_bytes::<32>());
        input
    }

    fn frame(from: Address, to: Address, input: Vec<u8>, calls: Vec<CallFrame>) -> CallFrame {
        CallFrame {
            from,
            to: Some(to),
            input: input.into(),
            calls,
            ..Default::default()
        }
    }

    /// A CoreDepositWallet call inside the call tree names where the deposit
    /// lands, but only when the depositor made it, it carries the amount that
    /// moved and it did not revert.
    #[test]
    fn a_deposit_route_is_read_from_the_matching_wallet_call() {
        use alloy_sol_types::SolCall;
        let wallet = Address::repeat_byte(0x6b);
        let agent = Address::repeat_byte(0xa1);
        let value = U256::from(10_000_000u64);
        let call = |dex| {
            system::depositForCall {
                recipient: agent,
                amount: value,
                destinationDex: dex,
            }
            .abi_encode()
        };
        // The agent calls a helper, which calls the wallet one level down.
        let tree = |dex| {
            frame(
                Address::repeat_byte(0x01),
                agent,
                vec![],
                vec![frame(
                    Address::repeat_byte(0x01),
                    agent,
                    vec![],
                    vec![frame(agent, wallet, call(dex), vec![])],
                )],
            )
        };
        let route = deposit_route_in(&tree(0), wallet, agent, value).expect("a route");
        assert_eq!((route.recipient, route.dex), (agent, 0));
        let route = deposit_route_in(&tree(u32::MAX), wallet, agent, value).expect("a route");
        assert_eq!(route.dex, u32::MAX);

        // A different amount, depositor or contract is not this deposit.
        assert!(deposit_route_in(&tree(0), wallet, agent, value + U256::from(1u64)).is_none());
        assert!(deposit_route_in(&tree(0), wallet, Address::repeat_byte(0xcc), value).is_none());
        assert!(deposit_route_in(&tree(0), Address::repeat_byte(0x99), agent, value).is_none());
        // A reverted call made no deposit.
        let mut reverted = tree(0);
        reverted.calls[0].calls[0].error = Some("execution reverted".into());
        assert!(deposit_route_in(&reverted, wallet, agent, value).is_none());
    }

    /// The CoreWriter order's units are the docs' own: 10^8 × human for both
    /// price and size. The coin arrives resolved (the feed's asset namespace);
    /// this mapping only scales and shapes.
    #[test]
    fn corewriter_orders_scale_by_1e8() {
        let action = CoreAction::LimitOrder {
            asset: 0,
            side: crate::sim::order::Side::Buy,
            limit_px: 10_150_000_000,
            sz: 250_000_000,
            reduce_only: false,
            tif: 3,
            cloid: 0,
        };
        let order = core_order("ETH".into(), &action, crate::sim::order::Tif::Ioc)
            .expect("a modeled order");
        assert_eq!(order.coin, "ETH");
        assert!(order.is_buy);
        assert_eq!(order.size, "2.5".parse().unwrap());
        assert_eq!(order.limit_px, Some("101.5".parse().unwrap()));
        assert_eq!(order.tif, crate::sim::order::Tif::Ioc);
    }

    /// Action 7's unit rule: `ntl` is the *perp class's* USD (1e6), not the
    /// spot token's core wei (8). The margin agent's recall sends the clamped
    /// perp-class figure (the `0x0803` withdrawable precompile's own unit) and
    /// converts ×100 only for the spot-class bridge leg — so a 15.0 USDC
    /// recall arrives as `ntl = 15_000_000` and must apply as 15.0. The old
    /// spot-wei reading produced the measured 0.15-of-15.0 leg (R5-02) that
    /// stranded the recovery sweep.
    #[test]
    fn usd_class_amount_is_perp_class_usd_not_spot_wei() {
        assert_eq!(usd_class_amount(15_000_000), Some("15.0".parse().unwrap()));
        assert_eq!(
            usd_class_amount(7_950_068),
            Some("7.950068".parse().unwrap())
        );
        // The defect's reading, pinned as the contrast: the same raw at the
        // spot token's 8-dec scale is 1/100 of the request.
        assert_eq!(
            system::core_to_human(15_000_000, 8),
            Some("0.15".parse().unwrap())
        );
        // Sub-wei dust still converts (the venue floors nothing here — the
        // amount is the caller's exact perp-class figure).
        assert_eq!(usd_class_amount(1), Some("0.000001".parse().unwrap()));
    }

    /// The pre-existence rule is pure: a caller outside the pre-block set is
    /// refused (and counted); a known caller passes.
    #[test]
    fn corewriter_actions_require_a_pre_existing_account() {
        use std::collections::HashSet;
        let known = Address::repeat_byte(0x0a);
        let fresh = Address::repeat_byte(0x0b);
        let pre: HashSet<Address> = [known].into_iter().collect();
        let (eligible, refused) = callers_eligible(
            &pre,
            vec![
                (known, CoreAction::Malformed),
                (fresh, CoreAction::Malformed),
            ],
        );
        assert_eq!(refused, 1, "the same-block initialization still refuses");
        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].0, known);
    }

    #[test]
    fn internal_frames_are_walked_in_order() {
        let outer = CallFrame {
            from: Address::repeat_byte(0x01),
            to: Some(Address::repeat_byte(0x02)),
            input: Default::default(),
            calls: vec![
                CallFrame {
                    from: Address::repeat_byte(0x02),
                    to: Some(CORE_WRITER),
                    input: usd_transfer_input(1).into(),
                    calls: vec![],
                    ..Default::default()
                },
                CallFrame {
                    from: Address::repeat_byte(0x02),
                    to: Some(CORE_WRITER),
                    input: usd_transfer_input(2).into(),
                    calls: vec![],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut out = Vec::new();
        walk_frame(&outer, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].0,
            Address::repeat_byte(0x02),
            "attributed to the caller"
        );
        assert_eq!(out[0].1.id(), 7);
        assert_eq!(out[1].1.id(), 7);
    }
    /// The Core's intra-block action order (docs): non-order actions, then
    /// cancels, then Gtc/Ioc orders — a stable sort, so each category keeps
    /// the proposed order. An Alo is post-only and sorts with the non-orders.
    #[test]
    fn intra_block_actions_sort_by_category() {
        let cancel = |oid: u64| CoreAction::CancelByOid { asset: 0, oid };
        let order = |tif: u8, cloid: u128| CoreAction::LimitOrder {
            asset: 0,
            side: crate::sim::order::Side::Buy,
            limit_px: 100,
            sz: 1,
            reduce_only: false,
            tif,
            cloid,
        };
        let mut calls = [
            order(2, 1),
            cancel(1),
            CoreAction::UsdClassTransfer {
                ntl: 1,
                direction: Direction::ToPerp,
            },
            order(1, 2),
            order(3, 3),
            cancel(2),
        ];
        calls.sort_by_key(action_rank);
        assert!(
            matches!(calls[0], CoreAction::UsdClassTransfer { .. }),
            "a non-order action leads"
        );
        assert!(
            matches!(calls[1], CoreAction::LimitOrder { tif: 1, .. }),
            "the Alo is post-only: it sorts with the non-orders"
        );
        assert!(matches!(calls[2], CoreAction::CancelByOid { oid: 1, .. }));
        assert!(
            matches!(calls[3], CoreAction::CancelByOid { oid: 2, .. }),
            "cancels keep the proposed order"
        );
        assert!(matches!(calls[4], CoreAction::LimitOrder { tif: 2, .. }));
        assert!(
            matches!(calls[5], CoreAction::LimitOrder { tif: 3, .. }),
            "the book-sending orders close the block, in the proposed order"
        );
    }
}
