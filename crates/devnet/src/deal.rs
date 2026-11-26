//! `deal` — the unlimited ERC20 faucet.
//!
//! Anvil's own `anvil_dealERC20` cannot discover balance slots on a forked,
//! no-mining chain ("no slot found", measured): its probe writes never reach a
//! mined state. This one discovers the slot with `eth_call` + a `stateDiff`
//! override — no mining involved — then writes it silently and marks it
//! devnet-owned so parent diffs can never overwrite it.
use crate::admin::AdminSurface;
use crate::error::Result;
use crate::journal::{JournalEntry, JournalSink};
use alloy_primitives::{Address, Bytes, B256, U256};
use alloy_rpc_types_eth::state::{AccountOverride, StateOverride};
use diorama_anvil::Rpc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DealRequest {
    pub token: Address,
    pub to: Address,
    /// Base units (e.g. 100 USDC = 100000000).
    pub amount: U256,
}

/// `POST /admin/deals`: several deals, answered in order, with the registry
/// saved and the undo entries journaled once for all of them. A drip is one
/// such call per chain: one durable save where there were one per token
/// (measured 2026-11-26 on a busy disk: identical single deals took 0.46 s to
/// 4.7 s each, the spread being the save).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DealBatchRequest {
    pub deals: Vec<DealRequest>,
}

/// The deal's answer, shaped for the admin route: exactly one of the cases —
/// a discovered slot, a probe fault, no standard layout, or a failed write.
/// `None` fields are skipped, so each case serializes to its own JSON shape.
#[derive(Debug, Clone, Serialize)]
pub struct DealOutcome {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<Bytes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) probes: Vec<ProbeRecord>,
}

/// One slot-probe record (diagnostics carried by the error shape): the slot
/// tried, the node's answer (absent when the probe faulted), and the sentinel
/// it was looking for.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProbeRecord {
    pub slot: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Bytes>,
    pub want: String,
}

/// Discover the token's balance slot, write `amount` silently and verify it,
/// marking the write devnet-owned. A probe that could not run is a fault, not
/// "this slot is not the balance slot" (boundary-discipline): if no slot
/// matches, the fault is reported instead of a layout verdict.
///
/// `journal` records the write's before-value so `/admin/rewind` can undo it:
/// `Some(JournalSink)` on a deployment whose journal is its *own* writes
/// (the venue — its follow windows are source state, not journaled devnet
/// writes), `None` on the mainnet
/// (its journal is the applier's parent before-values; mixing engine writes in
/// would change what a rewind means).
pub async fn deal(
    surface: &AdminSurface<'_>,
    journal: Option<JournalSink<'_>>,
    req: &DealRequest,
) -> Result<DealOutcome> {
    let mut outcomes = deal_batch(surface, journal, std::slice::from_ref(req)).await?;
    Ok(outcomes.remove(0))
}

/// Deal each request in order. A verified write is marked devnet-owned at
/// once, in memory, so a source diff can never land on it; the registry is
/// saved and the undo entries are journaled once, after the last deal. One
/// deal's refusal (no slot, a write that did not land) is its own outcome and
/// the rest go on.
///
/// A fault that stops the batch (a before-value that cannot be read) still
/// saves what the earlier deals wrote before it is returned: the writes are on
/// the chain, and a mark that exists only in memory is lost by a restart.
pub async fn deal_batch(
    surface: &AdminSurface<'_>,
    journal: Option<JournalSink<'_>>,
    reqs: &[DealRequest],
) -> Result<Vec<DealOutcome>> {
    let mut undo: Vec<JournalEntry> = Vec::new();
    let mut outcomes = Vec::with_capacity(reqs.len());
    let mut fault = None;
    for req in reqs {
        match deal_one(surface, Journaling::of(journal.is_some()), req, &mut undo).await {
            Ok(outcome) => outcomes.push(outcome),
            Err(error) => {
                fault = Some(error);
                break;
            }
        }
    }
    if outcomes.iter().any(|outcome| outcome.ok) {
        // The undo entries first, as the feed control does: a crash between
        // the two leaves a journal row for a value the rewind rewrites
        // (harmless), never a saved mark the rewind cannot see.
        if let Some(sink) = journal {
            sink.journal.append(sink.at, &undo)?;
        }
        surface.plane.save_shadow()?;
    }
    match fault {
        Some(error) => Err(error),
        None => Ok(outcomes),
    }
}

/// One deal of a batch: discover, write, verify, mark in memory. The undo
/// entry of a verified write is pushed to `undo`; nothing is saved here.
async fn deal_one(
    surface: &AdminSurface<'_>,
    journaling: Journaling,
    req: &DealRequest,
    undo: &mut Vec<JournalEntry>,
) -> Result<DealOutcome> {
    let data = balance_of_calldata(req.to);
    let discovery = discover_balance_slot(surface.target, req, &data, deal_sentinel()).await;
    let Some(slot) = discovery.found else {
        return Ok(no_slot(discovery.fault, discovery.probes));
    };
    let write = diorama_anvil::Write::Storage {
        address: req.token,
        slot: slot.idx,
        value: req.amount,
    };
    // The undo entry's before-value must be read *before* the write; a fault
    // here refuses the deal with nothing written (fail-closed: an unjournaled
    // write on a journaling deployment is an undo that later writes a wrong
    // value).
    let before = read_before(surface.target, journaling, req.token, slot.idx).await?;
    if let Err(refused) = write_slot(surface.target, surface.chunk_size, &write, &slot.hex).await {
        return Ok(refused);
    }
    // Read back *before* marking: only a verified write becomes devnet-owned.
    // A read fault leaves the slot unmarked (nothing was claimed) and the
    // balance absent, never an empty string that looks like a value.
    let after = surface.target.call_latest(req.token, &data).await.ok();
    let ok = after.as_ref() == Some(&req.amount.to_be_bytes::<32>().into());
    if ok {
        surface.plane.shadow.lock()?.mark(&write);
        if let Before::Recorded(value) = before {
            undo.push(JournalEntry::Storage {
                address: req.token,
                slot: slot.idx,
                before: value,
            });
        }
    }
    tracing::info!(
        token = %req.token,
        to = %req.to,
        slot = %slot.hex,
        ok,
        "devnet ERC20 deal (silent storage write, marked devnet-owned)"
    );
    Ok(DealOutcome {
        ok,
        slot: Some(slot.hex),
        balance: after,
        error: None,
        probes: Vec::new(),
    })
}

/// The no-slot outcome: the probe fault when one occurred, else the layout
/// verdict — a probe that could not run is never reported as a verdict.
fn no_slot(fault: Option<diorama_anvil::Error>, probes: Vec<ProbeRecord>) -> DealOutcome {
    let error = match fault {
        Some(e) => format!("balance-slot probe failed: {e}"),
        None => "no balance slot found in slots 0..16 or at the upgradeable ERC-20 slot 51 \
                 (non-standard layout): write the slot yourself with anvil_setStorageAt"
            .to_string(),
    };
    DealOutcome {
        ok: false,
        slot: None,
        balance: None,
        error: Some(error),
        probes,
    }
}

/// The slot's before-value for the undo entry: recorded when the deployment
/// journals its own writes, frozen on a deployment whose deals have no undo
/// (the mainnet's).
enum Before {
    Recorded(U256),
    Frozen,
}

/// Read the slot's before-value when the deployment journals its own writes
/// (the rewind undo entry) — the mainnet does not journal its deals (frozen
/// behavior).
async fn read_before(
    target: &Rpc,
    journaling: Journaling,
    token: Address,
    slot: U256,
) -> Result<Before> {
    match journaling {
        Journaling::Journaled => Ok(Before::Recorded(U256::from_be_bytes(
            target.storage_at_latest(token, slot).await?.0,
        ))),
        Journaling::Frozen => Ok(Before::Frozen),
    }
}

/// Whether the deployment journals its own writes (the rewind undo entry) or
/// leaves them frozen (the mainnet's deals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Journaling {
    /// Writes get an undo entry (`/admin/rewind` restores them).
    Journaled,
    /// The mainnet's frozen deals: no undo.
    Frozen,
}

impl Journaling {
    /// The deployment's own answer: a journal is configured or not.
    fn of(configured: bool) -> Self {
        if configured {
            Journaling::Journaled
        } else {
            Journaling::Frozen
        }
    }
}

/// Apply the write. `Err(outcome)` is the shaped refusal for a slot whose
/// write did not land: a refused write (e.g. `-32602`) must not be marked — a
/// mark on a slot whose write never landed would freeze the source's value
/// under a devnet mark, the worst of both worlds.
async fn write_slot(
    target: &Rpc,
    chunk_size: usize,
    write: &diorama_anvil::Write,
    slot_hex: &str,
) -> std::result::Result<(), DealOutcome> {
    match diorama_anvil::apply_writes(target, std::slice::from_ref(write), chunk_size).await {
        Ok(1) => Ok(()),
        Ok(applied) => Err(write_refused(
            slot_hex.to_string(),
            format!("write refused ({applied} of 1 applied)"),
        )),
        Err(e) => Err(write_refused(
            slot_hex.to_string(),
            format!("write failed: {e}"),
        )),
    }
}

/// The outcome for a discovered slot whose write did not land: nothing is
/// marked, and the reason is named.
fn write_refused(slot: String, error: String) -> DealOutcome {
    DealOutcome {
        ok: false,
        slot: Some(slot),
        balance: None,
        error: Some(error),
        probes: Vec::new(),
    }
}

/// ABI `balanceOf(address)` calldata: selector + the 32-byte left-padded
/// address. Built byte-wise: the old `format!`-then-decode path could
/// silently yield empty calldata (a bare `0x` compared against the sentinel)
/// if it ever failed to parse.
fn balance_of_calldata(to: Address) -> Bytes {
    let mut calldata = Vec::with_capacity(36);
    calldata.extend_from_slice(&[0x70, 0xa0, 0x82, 0x31]);
    calldata.extend_from_slice(&[0u8; 12]);
    calldata.extend_from_slice(to.as_slice());
    Bytes::from(calldata)
}

/// The probe sentinel: deliberately not the target amount — a balance that
/// already equals the target makes *any* slot look like the balance slot
/// (measured: a re-run matched slot 0 because the previous deal had left the
/// exact amount at slot 3). Kept below 2^255 so packed layouts (USDC's
/// `balanceAndBlacklistStates`) return it unmasked.
fn deal_sentinel() -> U256 {
    (U256::from(0x5eed_0000u64) << 192) | U256::from(0x1234_5678u64)
}

/// Probe the candidate slots for the balance slot: write the sentinel into the
/// mapping slot with a `stateDiff` override and read `balanceOf` back — one
/// `eth_call` per probe, no mining, ~5 ms. See [`balance_slot_candidates`].
///
/// Returns the found slot (with its hex index), the first four probe records
/// (the error shape carries them) and the first probe *fault*: a probe that
/// could not run is not "this is not the balance slot" (boundary-discipline).
/// One candidate probe's answer: the raw word, or the read fault.
enum ProbeAnswer {
    Answered(Bytes),
    Faulted(diorama_anvil::Error),
}

/// One candidate slot: override `token`'s slot `idx` with the full-width
/// sentinel word and re-run `balanceOf`. The override is alloy's own
/// state-override model — anvil rejects quantized (short) hex here (measured).
async fn probe_candidate(
    target: &Rpc,
    token: Address,
    data: &Bytes,
    idx: B256,
    sentinel: U256,
) -> ProbeAnswer {
    let over = StateOverride::from_iter([(
        token,
        AccountOverride {
            state_diff: Some([(idx, B256::from(sentinel))].into_iter().collect()),
            ..Default::default()
        },
    )]);
    match target.call_with_override(token, data, &over).await {
        Ok(probe) => ProbeAnswer::Answered(probe),
        Err(e) => ProbeAnswer::Faulted(e),
    }
}

/// The slot OpenZeppelin's `ERC20Upgradeable` keeps `_balances` at: the
/// initializer's word, then `ContextUpgradeable`'s fifty-slot gap. Measured on
/// HyperEVM 2026-11-25: USDT0 (the LayerZero OFT at 0xB8CE…5ebb) answers the
/// sentinel at mapping base 51 and at no base in 0..16 — the faucet refused
/// it as a non-standard layout, so the one token of the USDT0/USDC pool the
/// harness could not mint was the pool's own asset.
const UPGRADEABLE_ERC20_BALANCES_SLOT: u64 = 51;

/// The mapping bases a token's balances are looked for at, in order: 0..16
/// covers the plain layouts and the common packed ones (USDC's
/// `balanceAndBlacklistStates` sits at slot 9, WHYPE's balances at 3), then
/// the upgradeable ERC-20's slot. Each is a layout a listed token was
/// measured to use; a token outside them is reported, not guessed at.
fn balance_slot_candidates() -> impl Iterator<Item = u64> {
    (0u64..16).chain(std::iter::once(UPGRADEABLE_ERC20_BALANCES_SLOT))
}

/// A discovered ERC-20 balance slot: its mapping index and its hex form.
struct DiscoveredSlot {
    idx: U256,
    hex: String,
}

/// The deal's slot discovery: the found slot (when one matched), the probes
/// the caller reports, and the first fault seen (a fault keeps the probes;
/// the slot stays `None`).
struct SlotDiscovery {
    found: Option<DiscoveredSlot>,
    probes: Vec<ProbeRecord>,
    fault: Option<diorama_anvil::Error>,
}

async fn discover_balance_slot(
    target: &Rpc,
    req: &DealRequest,
    data: &Bytes,
    sentinel: U256,
) -> SlotDiscovery {
    let (token, to) = (req.token, req.to);
    let sentinel_hex = format!("0x{sentinel:064x}");
    let sentinel_bytes = sentinel.to_be_bytes::<32>();
    let mut probes: Vec<ProbeRecord> = Vec::new();
    let mut fault: Option<diorama_anvil::Error> = None;
    for slot in balance_slot_candidates() {
        let idx = diorama_anvil::mapping_slot(to, U256::from(slot));
        let idx_hex = format!("0x{idx:064x}");
        let probe = match probe_candidate(target, token, data, B256::from(idx), sentinel).await {
            ProbeAnswer::Answered(probe) => Some(probe),
            ProbeAnswer::Faulted(e) => {
                tracing::warn!(slot = %idx_hex, error = %e, "deal probe failed");
                fault = Some(e);
                None
            }
        };
        if probes.len() < 4 {
            probes.push(ProbeRecord {
                slot: idx_hex.clone(),
                result: probe.clone(),
                want: sentinel_hex.clone(),
            });
        }
        if probe
            .as_ref()
            .is_some_and(|p| p.as_ref() == sentinel_bytes.as_slice())
        {
            return SlotDiscovery {
                found: Some(DiscoveredSlot { idx, hex: idx_hex }),
                probes,
                fault,
            };
        }
    }
    SlotDiscovery {
        found: None,
        probes,
        fault,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::Plane;
    use crate::shadow::Shadow;
    use alloy_primitives::{address, b256};

    /// The bases the faucet looks at are the layouts its tokens were measured
    /// to use: USDC's packed word at 9, WHYPE's balances at 3, and USDT0's —
    /// OpenZeppelin's upgradeable ERC-20 — at 51, which 0..16 alone missed.
    #[test]
    fn the_candidates_cover_every_measured_layout() {
        let candidates: Vec<u64> = balance_slot_candidates().collect();
        for measured in [3, 9, UPGRADEABLE_ERC20_BALANCES_SLOT] {
            assert!(candidates.contains(&measured), "base {measured} is not probed");
        }
        assert_eq!(candidates.len(), 17, "0..16 and the upgradeable slot, each once");
        assert_eq!(candidates.last(), Some(&51));
    }

    /// The word the probe overrides for base 51 is the one USDT0 answered the
    /// sentinel from on V (2026-11-25, the arbitrageur's account).
    #[test]
    fn the_upgradeable_base_maps_to_the_word_usdt0_answered_from() {
        let account = address!("00000000000000000000000000000000005ce0a1");
        let word = diorama_anvil::mapping_slot(account, U256::from(UPGRADEABLE_ERC20_BALANCES_SLOT));
        assert_eq!(
            B256::from(word),
            b256!("bb8ede2725294f6f2db66ddb592849c93c6ac4167b667315403b2257bae3b147")
        );
    }
    /// A node that knows three things: a token whose balances sit at mapping
    /// base `BASE`, `eth_call(balanceOf)` with a `stateDiff` override, and the
    /// two storage methods a deal uses. Everything else is method-not-found.
    mod node {
        use alloy_primitives::{Address, U256};
        use std::collections::HashMap;
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        pub(super) const BASE: u64 = 9;
        pub(super) type Storage = Arc<Mutex<HashMap<(Address, U256), U256>>>;

        fn word(value: &serde_json::Value) -> U256 {
            value
                .as_str()
                .and_then(|s| s.parse().ok())
                .expect("a hex word")
        }

        fn hex(word: U256) -> serde_json::Value {
            serde_json::Value::String(format!("0x{word:064x}"))
        }

        /// `(account, slot)` of a storage call's first two params.
        fn key(params: &serde_json::Value) -> (Address, U256) {
            (
                params[0].as_str().unwrap().parse().unwrap(),
                word(&params[1]),
            )
        }

        /// `balanceOf(holder)`: the holder's mapping word, from the call's
        /// `stateDiff` override when it names that word, else from storage.
        fn balance_of(storage: &Storage, params: &serde_json::Value) -> serde_json::Value {
            let call = &params[0];
            let token: Address = call["to"].as_str().unwrap().parse().unwrap();
            let data = call["input"].as_str().or(call["data"].as_str()).unwrap();
            let holder: Address = format!("0x{}", &data[data.len() - 40..]).parse().unwrap();
            let slot = diorama_anvil::mapping_slot(holder, U256::from(BASE));
            let overridden = params[2]
                .as_object()
                .and_then(|accounts| accounts.values().next())
                .and_then(|account| account["stateDiff"].as_object())
                .and_then(|diff| {
                    diff.iter()
                        .find(|(key, _)| key.parse::<U256>().ok() == Some(slot))
                })
                .map(|(_, value)| word(value));
            let stored = storage.lock().unwrap().get(&(token, slot)).copied();
            hex(overridden.or(stored).unwrap_or_default())
        }

        fn answer(storage: &Storage, call: &serde_json::Value) -> serde_json::Value {
            let params = &call["params"];
            let result = match call["method"].as_str().unwrap_or_default() {
                "eth_call" => Some(balance_of(storage, params)),
                "eth_getStorageAt" => {
                    let stored = storage.lock().unwrap().get(&key(params)).copied();
                    Some(hex(stored.unwrap_or_default()))
                }
                "anvil_setStorageAt" => {
                    storage
                        .lock()
                        .unwrap()
                        .insert(key(params), word(&params[2]));
                    Some(serde_json::Value::Bool(true))
                }
                _ => None,
            };
            match result {
                Some(result) => {
                    serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
                }
                None => {
                    serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "error": {"code": -32601, "message": "method not found"}})
                }
            }
        }

        /// Serve until the test's process ends; one request per connection.
        pub(super) fn serve(storage: Storage) -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!("http://{}", listener.local_addr().expect("local address"));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let body = loop {
                        let Ok(n) = stream.read(&mut chunk) else {
                            break None;
                        };
                        if n == 0 {
                            break None;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        let Some(split) = text.find("\r\n\r\n") else {
                            continue;
                        };
                        let length: usize = text[..split]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if raw.len() >= split + 4 + length {
                            break Some(raw[split + 4..split + 4 + length].to_vec());
                        }
                    };
                    let Some(body) = body else { continue };
                    let request: serde_json::Value =
                        serde_json::from_slice(&body).expect("json-rpc");
                    let response = match request.as_array() {
                        Some(batch) => serde_json::Value::Array(
                            batch.iter().map(|call| answer(&storage, call)).collect(),
                        ),
                        None => answer(&storage, &request),
                    }
                    .to_string();
                    let _ = stream.write_all(
                        format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).as_bytes(),
                    );
                }
            });
            url
        }
    }

    /// The pieces a deal needs, over the node above: its storage, a client, and
    /// a plane in a directory of its own.
    struct Bench {
        storage: node::Storage,
        rpc: std::sync::Arc<Rpc>,
        dir: std::path::PathBuf,
        plane: Plane,
        source: crate::source::RawSource,
    }

    impl Bench {
        fn new(tag: &str) -> Self {
            let storage = node::Storage::default();
            let url = node::serve(storage.clone());
            let rpc =
                std::sync::Arc::new(Rpc::new(&url, std::time::Duration::from_secs(5)).unwrap());
            let dir = crate::test_dir(tag);
            let _ = std::fs::remove_dir_all(&dir);
            let plane = Plane::open(&dir, dir.join("journal"), 64, &[]).unwrap();
            let source =
                crate::source::RawSource::new(rpc.clone(), crate::source::Capabilities::none());
            Self {
                storage,
                rpc,
                dir,
                plane,
                source,
            }
        }

        fn surface(&self) -> AdminSurface<'_> {
            AdminSurface {
                plane: &self.plane,
                target: &self.rpc,
                source: &self.source,
                chunk_size: 100,
                journal_scope: crate::engine::JournalScope::OwnWrites,
            }
        }

        fn sink(&self, at: u64) -> JournalSink<'_> {
            JournalSink {
                journal: &self.plane.journal,
                at,
            }
        }

        /// The block's undo entries, as `(token, before-value)`.
        fn befores(&self, block: u64) -> Vec<(Address, U256)> {
            let entries = self.plane.journal.load(block).unwrap();
            entries
                .into_iter()
                .map(|entry| match entry {
                    JournalEntry::Storage {
                        address, before, ..
                    } => (address, before),
                    other => panic!("{other:?}"),
                })
                .collect()
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn request(token: Address, to: Address, amount: u64) -> DealRequest {
        DealRequest {
            token,
            to,
            amount: U256::from(amount),
        }
    }

    /// A batch of deals: every balance is written and marked, the registry on
    /// disk holds every mark, and the journal holds every undo entry at the
    /// one block — including the entry of a deal made at that block before
    /// the batch, which `record` used to erase.
    #[tokio::test]
    async fn a_batch_deals_every_token_and_saves_and_journals_once() {
        let bench = Bench::new("deal-batch");
        let to = address!("00000000000000000000000000000000000000aa");
        let tokens = [1u8, 2, 3].map(Address::repeat_byte);
        let slot = diorama_anvil::mapping_slot(to, U256::from(node::BASE));
        // The second token already holds a balance: its undo entry is that value.
        let held = U256::from(7u64);
        bench
            .storage
            .lock()
            .unwrap()
            .insert((tokens[1], slot), held);

        // One single deal first, at the same block the batch lands at.
        let first = request(tokens[0], to, 100);
        assert!(
            deal(&bench.surface(), Some(bench.sink(40)), &first)
                .await
                .unwrap()
                .ok
        );
        let batch = [request(tokens[1], to, 500), request(tokens[2], to, 500)];
        let outcomes = deal_batch(&bench.surface(), Some(bench.sink(40)), &batch)
            .await
            .unwrap();
        assert_eq!(
            outcomes.iter().map(|o| o.ok).collect::<Vec<_>>(),
            [true, true]
        );

        for (token, amount) in [(tokens[0], 100u64), (tokens[1], 500), (tokens[2], 500)] {
            assert_eq!(
                bench.storage.lock().unwrap()[&(token, slot)],
                U256::from(amount)
            );
        }
        // The registry on disk, not the one in memory.
        let saved = Shadow::load(&bench.dir.join("shadow.json")).unwrap();
        for token in tokens {
            assert!(
                saved.slots[&token].contains(&slot),
                "{token} is not marked on disk"
            );
        }
        // One block, three undo entries, each the value before its deal.
        assert_eq!(
            bench.befores(40),
            vec![
                (tokens[0], U256::ZERO),
                (tokens[1], held),
                (tokens[2], U256::ZERO)
            ]
        );
    }

    /// An empty batch writes nothing and saves nothing.
    #[tokio::test]
    async fn an_empty_batch_touches_nothing() {
        let bench = Bench::new("deal-batch-empty");
        let outcomes = deal_batch(&bench.surface(), None, &[]).await.unwrap();
        assert!(outcomes.is_empty());
        assert!(!bench.dir.join("shadow.json").exists());
    }
}
