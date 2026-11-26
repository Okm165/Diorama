//! The venue engine's context: V's client, the devnet plane (registry,
//! journal, cursor state, admin gauges and flags) as one [`Plane`] — the same
//! bundle the mainnet engine embeds — and the venue's own metrics.
//!
//! Narrow by construction: the context carries exactly the sections the venue
//! profile reads (the run path moves them out of the instance), so a venue
//! build never sees the mainnet sections and vice versa. The divergence set
//! itself lives in the mirror bundle (`profile.rs`): the context only assembles
//! it. One client handle per endpoint (`Arc`): the context, the source views,
//! the composer's target and the driver all reference the same objects.
use crate::error::{Error, Result};
use crate::metrics::VenueMetrics;
use diorama_anvil::Rpc;
use diorama_config::{Endpoints, EngineSection};
use diorama_devnet::drift::Drift;
use diorama_devnet::engine::{Engine, EngineCore};
use diorama_devnet::metrics::Registry as _;
use diorama_devnet::plane::Plane;
use diorama_devnet::probes::ProbeOutcome;
use diorama_devnet::scan::ScanWalk;
use diorama_devnet::source::Source;
use diorama_devnet::spine::Mirror;
use futures_util::future::BoxFuture;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

pub struct Ctx {
    /// The engine's section (cadence, chunk size, probes, http) — the same
    /// `[services.engine]` section the mainnet engine carries, read for this
    /// profile's fields.
    pub(crate) engine: EngineSection,
    /// The id V answers on the wire (`[chains.venue] evm_chain_id`, the mirror
    /// rule's 900000999): the boot and post-reset chain asserts pin it. The
    /// source V forks is still chain 999.
    pub(crate) evm_chain_id: u64,
    /// The target chain's client (the local devnet, forking chain 999).
    pub(crate) target_rpc: Arc<Rpc>,
    /// The fork source V derives from (the unshadow re-sync truth at the pin).
    pub(crate) source_rpc: Arc<Rpc>,
    /// V's fork pin ([`diorama_devnet::pin::PIN_UNRESOLVED`] until the
    /// driver's reconcile resolves it): the anchor the pinned source reads at
    /// (V's base state *is* the source's state at the pin) and the driver's
    /// epoch key. Shared with the source, set by the driver's reconcile.
    pub(crate) pin: Arc<AtomicU64>,
    /// The mirror bundle: the HL public API as the truth (hand-back and follow
    /// views), the pin canary, the declared scope, and the policies (see
    /// `profile.rs` — the divergence set, in the profile's own folder).
    pub(crate) mirror: Arc<dyn Mirror>,
    /// The composer's target side: V itself (shared with the anvil handle).
    pub(crate) target: Arc<dyn Source>,
    /// The devnet plane: the shadow registry, the journal, the cursor state,
    /// the shared admin gauges and flags — the same bundle the mainnet engine
    /// embeds. The venue never freezes and has no clock offset; those fields
    /// keep the shared surface's shape (documented on the plane).
    pub(crate) plane: Plane,
    /// The venue's own gauges/counters.
    pub(crate) venue_metrics: VenueMetrics,
    /// The shared forensic log (`drift.jsonl`, one home for both mirrors):
    /// the follow's anomalies — a gap-guard pause, a source reorg, uncovered
    /// log emitters — the mainnet applier's counterpart.
    pub(crate) drift: Drift,
    /// The uncovered emitters the drift log has already carried. The counter
    /// counts every window; only emitters *new* to the log are written —
    /// a busy chain's narrow scope would otherwise write one line per window
    /// forever (measured live: ~40 emitters per window, mostly different
    /// bots). A restart re-reports the first window's set once.
    pub(crate) uncovered_seen: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The turn to put source state on V. Two tasks do it — a follow window
    /// and a feed's release — and each reads the source, then writes V; held
    /// from the read through the write, the turn keeps one task's older read
    /// from landing over the other's newer one.
    pub(crate) source_turn: tokio::sync::Mutex<()>,
    /// The named feeds `/admin/feed` serves and the holds a scenario has on
    /// them (the oracle words the follow mirrors, the simulator's prints).
    pub(crate) feeds: crate::feeds::NamedFeeds,
}

impl Ctx {
    /// Build the context. Every boundary that must exist for the driver to be
    /// correct is fallible here (clients, state files): a missing boundary is
    /// a boot error naming it, never a degraded start.
    pub fn new(
        mut cfg: diorama_config::Instance,
        source_urls: &Endpoints,
        v_url: &str,
    ) -> Result<Self> {
        // The simulator's prints, by coin: the same file names them for the
        // simulator's follow loop, and this engine's feed routes hold them.
        let prints: Vec<(String, alloy_primitives::Address)> = cfg
            .services
            .venue_sim
            .as_ref()
            .and_then(|sim| sim.print_sync.as_ref())
            .map(|sync| {
                sync.feeds
                    .iter()
                    .filter_map(|f| f.feed.parse().ok().map(|a| (f.coin.clone(), a)))
                    .collect()
            })
            .unwrap_or_default();
        let (chain, engine) = cfg.take_venue()?;
        let evm_chain_id = chain.evm_chain_id;
        let feeds = crate::feeds::NamedFeeds::new(&engine, prints);
        let plane = Plane::from_engine(&engine)?;
        let drift = Drift::from_engine(&engine)?;
        // The engine's configured RPC budget, the same one the source reads
        // use: V is a local anvil and the public source is the slow side.
        let pool = diorama_devnet::engine::source_pool(&cfg, source_urls)?;
        let timeout = Duration::from_secs(engine.source.request_timeout_secs);
        let (source_rpc, target_rpc) = diorama_devnet::engine::build_clients(pool, v_url, timeout)?;
        let uncovered_seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let venue_metrics = VenueMetrics::default();
        let wiring = crate::profile::build(
            &engine,
            crate::profile::Deps {
                state: plane.state.clone(),
                source_rpc: source_rpc.clone(),
                target_rpc: target_rpc.clone(),
                watch: cfg.watch_set(),
            },
        );
        Ok(Self {
            engine,
            evm_chain_id,
            target_rpc,
            source_rpc,
            pin: wiring.pin,
            mirror: wiring.mirror,
            target: wiring.target,
            plane,
            venue_metrics,
            drift,
            uncovered_seen,
            source_turn: tokio::sync::Mutex::new(()),
            feeds,
        })
    }
}

/// The shell's view of this context (`diorama_devnet::engine::Engine`): the
/// facts that differ, in one place — the chain (V), the source URL, the
/// journal semantics (the engine's own writes), the probes, the counters,
/// the status document, and the metric exposition. The admin surface, the
/// epoch re-pin, the boot asserts, the HTTP surface and the service tail are
/// the shell's.
impl Engine for Ctx {
    type Error = Error;
    type Status = crate::http::StatusResponse;

    fn core(&self) -> EngineCore<'_> {
        EngineCore {
            plane: &self.plane,
            mirror: &self.mirror,
            target: &self.target_rpc,
            source: &self.source_rpc,
            engine: &self.engine,
        }
    }

    fn probes_now(&self) -> BoxFuture<'_, Result<ProbeOutcome>> {
        Box::pin(crate::driver::probes_now(self))
    }

    fn record_scan(&self, walk: &ScanWalk) {
        self.venue_metrics.record_scan(
            walk,
            &self.venue_metrics.shadow_scanned_blocks,
            &self.venue_metrics.shadow_skipped_empty_blocks,
        );
    }

    fn profile_metrics(&self) -> String {
        self.venue_metrics.render()
    }

    fn scenario_holds_feed(&self, feed: alloy_primitives::Address) -> bool {
        self.feeds.holds_print(feed)
    }

    fn status(&self) -> BoxFuture<'_, Result<Self::Status>> {
        Box::pin(crate::http::status_doc(self))
    }
}
