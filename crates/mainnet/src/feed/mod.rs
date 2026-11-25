//! The feed bridge: the parent chain's live feed rounds → the devnet's
//! mirror aggregators.
//!
//! **The bridge is the single price writer** of every feed it is configured
//! for, and it owns the target end to end: it installs the mirror runtime at
//! the target address itself (the canonical aggregator address, so the
//! consumer reads the address it reads in production) and writes each source
//! round onto it. The value's source is the *parent chain's* aggregator for
//! the same feed, read at the source block the applier last landed on T — the
//! devnet serves the round mainnet served at that block, never a newer one.
//!
//! Stamping carries the source: the target's `updatedAt` is the source
//! round's own `updatedAt`. T's clock is aligned to the source's block
//! timestamps, so a round's age on T is its age on mainnet — a feed that is
//! quiet for its heartbeat reads as old here exactly as it does there, and a
//! stopped publisher goes stale. Nothing re-stamps a round to keep it fresh.
//!
//! Every write is silent (`anvil_setStorageAt`): no transaction, no writer
//! account, no nonce and no block to wait for, so a chain without a producer
//! cannot wedge the bridge (measured 2026-11-23: 17,781 `nonce too low`
//! refusals in five hours while T mined nothing).
//!
//! Scenario discipline: a scenario's crash writes the target directly. The
//! bridge detects that (the target no longer holds the round the bridge last
//! wrote) and **pauses the feed** instead of overwriting the scenario's
//! value; `resume` hands the feed back.
pub(crate) mod chainlink;
pub(crate) mod http;
pub(crate) mod metrics;
pub(crate) mod policy;

use crate::ctx::Ctx;
use crate::error::{Error, Result};
use diorama_config::FeedSection;
use diorama_devnet::facts::Fact;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(crate) use http::admin_routes;

use crate::feed::chainlink::{
    install, is_installed, read_decimals, read_round, read_target_round, write_round, Round,
};
pub(crate) use crate::feed::metrics::FeedBridgeMetrics;
use crate::feed::policy::{step, Step};

/// Who owns a feed's value: the bridge writes it from the source; a scenario
/// owns it (the pause) until the hand-back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FeedOwner {
    Bridge,
    Scenario,
}

impl FeedOwner {
    /// The byte the atomic carries.
    fn byte(self) -> u8 {
        match self {
            FeedOwner::Bridge => 0,
            FeedOwner::Scenario => 1,
        }
    }

    /// The byte back (an unknown value reads as the bridge's own: the safe
    /// default).
    fn of_byte(byte: u8) -> Self {
        match byte {
            0 => FeedOwner::Bridge,
            _ => FeedOwner::Scenario,
        }
    }
}

/// An atomic [`FeedOwner`] (Rust has no atomic enums): the pass's read path
/// never takes the values lock.
struct AtomicOwner(AtomicU8);

impl AtomicOwner {
    fn new(owner: FeedOwner) -> Self {
        Self(AtomicU8::new(owner.byte()))
    }

    fn load(&self) -> FeedOwner {
        FeedOwner::of_byte(self.0.load(Ordering::Relaxed))
    }

    fn store(&self, owner: FeedOwner) {
        self.0.store(owner.byte(), Ordering::Relaxed);
    }
}

/// One feed's runtime state (the section is the config; this is the truth the
/// pass compares against).
struct FeedRuntime {
    section: FeedSection,
    /// The round the bridge last wrote (or found already in step). `None` is
    /// first contact: a fresh install, a restart, or a hand-back.
    written: Mutex<Option<Round>>,
    /// Who owns this feed's value: the bridge from the source, or a scenario
    /// (the pause) until the hand-back.
    owner: AtomicOwner,
    /// The last pass fault, when one happened (the verifier caught a wiped
    /// target error-looping invisibly: /admin/feed showed a stale value and
    /// the counter never moved).
    last_error: Mutex<Option<String>>,
    /// The source's decimals (read at boot; the install writes the same).
    decimals: u8,
}

impl FeedRuntime {
    fn written(&self) -> Option<Round> {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_written(&self, round: Option<Round>) {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner) = round;
    }

    fn set_last_error(&self, error: Option<String>) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = error;
    }
}

// TRUST: the mirror aggregators are the devnet's own price surface. The
// guards: the install writes the source's decimals (an unscaled answer would
// poison every consumer), and a round the bridge did not write pauses the
// feed — a scenario's crash is never overwritten.

pub(crate) struct FeedBridge {
    feeds: Vec<FeedRuntime>,
    poll: Duration,
    /// The cheatcode batch bound the applier uses (the deployment's contract).
    chunk_size: usize,
    /// Shared with the Ctx so `/metrics` renders the bridge's counters.
    pub metrics: Arc<FeedBridgeMetrics>,
}

impl FeedBridge {
    /// Build the bridge: read the source's decimals for every feed up front
    /// (an unreachable source feed is a boot fault naming it — a silently
    /// mis-scaled price would poison every scenario).
    pub async fn new(ctx: &Ctx) -> Result<Self> {
        let section = ctx
            .engine
            .feed_bridge
            .as_ref()
            .ok_or(Error::FeedBridgeUnconfigured)?;
        let mut feeds = Vec::with_capacity(section.feeds.len());
        for feed in &section.feeds {
            let decimals = read_decimals(&ctx.source_rpc, feed.source)
                .await
                .map_err(|e| Error::FeedBridgeFeed {
                    feed: feed.name.clone(),
                    what: "source decimals",
                    source: Box::new(e),
                })?;
            feeds.push(FeedRuntime {
                section: feed.clone(),
                written: Mutex::new(None),
                owner: AtomicOwner::new(FeedOwner::Bridge),
                last_error: Mutex::new(None),
                decimals,
            });
        }
        Ok(Self {
            feeds,
            poll: Duration::from_millis(section.poll_interval_ms),
            chunk_size: ctx.engine.loops.chunk_size,
            metrics: ctx.feed_bridge_metrics.clone(),
        })
    }

    /// Run forever: one pass per applied source block, with the configured
    /// interval as the reconciliation net.
    ///
    /// A source feed answer can only move in a source block, and the applier
    /// mirrors every one, so `ctx.feed_wake` is the primary cadence. The timer
    /// remains for the cases the wake cannot cover (a bridge that started
    /// after the block, a source read that failed transiently, a catch-up
    /// that does not wake per block).
    pub async fn run(self: Arc<Self>, ctx: Arc<Ctx>) {
        loop {
            for feed in &self.feeds {
                if let Err(e) = self.pass_one(&ctx, feed).await {
                    self.metrics.inc_pass_errors();
                    feed.set_last_error(Some(e.to_string()));
                    tracing::warn!(feed = %feed.section.name, error = %e, "feed bridge pass failed; will retry");
                } else {
                    feed.set_last_error(None);
                }
            }
            tokio::select! {
                biased;
                _ = ctx.feed_wake.notified() => {}
                _ = tokio::time::sleep(self.poll) => {}
            }
        }
    }

    /// One feed, one pass: make sure the target is the bridge's own runtime,
    /// read both sides, and apply the policy's decision.
    async fn pass_one(&self, ctx: &Ctx, feed: &FeedRuntime) -> Result<()> {
        if feed.owner.load() == FeedOwner::Scenario {
            return Ok(());
        }
        // The source is read at the block T mirrors, not at the source's own
        // head: a round T's clock has not reached yet would carry a stamp in
        // T's future. Before the first applied block there is nothing to
        // mirror.
        let Some(at) = ctx.plane.state.source_last_block()? else {
            return Ok(());
        };
        self.ensure_installed(ctx, feed).await?;
        let (source, _) = read_round(&ctx.source_rpc, feed.section.source, Some(at)).await?;
        let Some((target, served_round_id)) =
            read_target_round(&ctx.target_rpc, feed.section.target).await?
        else {
            // The runtime is there but its words are not a round: the target
            // is not serving a feed. Install it again (every word) and let the
            // next pass make first contact — one line, not a fault per pass.
            self.install_target(ctx, feed, "its words did not decode as a round")
                .await?;
            return Ok(());
        };
        match step(feed.written(), target, source) {
            Step::Held => feed.set_written(Some(source)),
            Step::Publish => self.publish(ctx, feed, source, served_round_id).await?,
            Step::Pause { found } => self.pause_on(ctx, feed, found),
        }
        Ok(())
    }

    /// Write the source's round onto the target and record it as the bridge's.
    async fn publish(
        &self,
        ctx: &Ctx,
        feed: &FeedRuntime,
        source: Round,
        served_round_id: u128,
    ) -> Result<()> {
        write_round(
            &ctx.target_rpc,
            feed.section.target,
            source,
            served_round_id,
            self.chunk_size,
        )
        .await?;
        feed.set_written(Some(source));
        self.metrics.record_update(&feed.section.name);
        ctx.plane.facts.publish(Fact::FeedPublished {
            chain: "t",
            feed: feed.section.name.clone(),
            target: feed.section.target,
            answer: source.answer,
            source_stamp: source.updated_at,
        });
        tracing::info!(
            feed = %feed.section.name,
            answer = source.answer,
            source_stamp = source.updated_at,
            "feed bridge published"
        );
        Ok(())
    }

    /// A scenario owns this feed's value now; the bridge pauses it (resume
    /// hands back).
    fn pause_on(&self, ctx: &Ctx, feed: &FeedRuntime, found: Round) {
        feed.owner.store(FeedOwner::Scenario);
        self.metrics.record_pause(&feed.section.name);
        ctx.plane.facts.publish(Fact::FeedPaused {
            chain: "t",
            feed: feed.section.name.clone(),
            target: feed.section.target,
            found: found.answer,
        });
        tracing::warn!(
            feed = %feed.section.name,
            written = ?feed.written(),
            found = ?found,
            "a scenario owns this feed's value now; the bridge paused it (resume to hand back)"
        );
    }

    /// The target holds the mirror runtime with the source's decimals, or the
    /// bridge installs it now. A fresh fork serves the real aggregator proxy
    /// at the canonical address (whose round is frozen at the pin), and a
    /// chain reset takes an install with it; either way the next pass is
    /// first contact.
    async fn ensure_installed(&self, ctx: &Ctx, feed: &FeedRuntime) -> Result<()> {
        if is_installed(&ctx.target_rpc, feed.section.target, feed.decimals).await? {
            return Ok(());
        }
        self.install_target(ctx, feed, "the target did not hold the mirror aggregator")
            .await
    }

    /// Install the mirror aggregator at the feed's target and forget what the
    /// bridge wrote there before.
    async fn install_target(&self, ctx: &Ctx, feed: &FeedRuntime, why: &'static str) -> Result<()> {
        install(
            &ctx.target_rpc,
            feed.section.target,
            feed.decimals,
            self.chunk_size,
        )
        .await?;
        feed.set_written(None);
        tracing::info!(
            feed = %feed.section.name,
            target = %feed.section.target,
            decimals = feed.decimals,
            why,
            "feed bridge installed the mirror aggregator at the target"
        );
        Ok(())
    }

    /// The admin list: each feed's state.
    pub fn list(&self) -> Vec<FeedStatus> {
        self.feeds
            .iter()
            .map(|f| {
                let written = f.written();
                FeedStatus {
                    name: f.section.name.clone(),
                    target: format!("{:?}", f.section.target).to_lowercase(),
                    source: format!("{:?}", f.section.source).to_lowercase(),
                    owner: f.owner.load(),
                    confirmed_answer: written.map(|r| r.answer),
                    confirmed_source_stamp: written.map(|r| r.updated_at),
                    last_error: f
                        .last_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone(),
                    decimals: f.decimals,
                }
            })
            .collect()
    }

    /// Pause a feed (the scenario takes the value).
    pub fn pause(&self, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        feed.owner.store(FeedOwner::Scenario);
        Ok(())
    }

    /// Hand a feed back to the bridge; the written round is forgotten so the
    /// next pass is first contact and re-establishes the source's round (the
    /// hand-back rule).
    pub fn resume(&self, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        feed.set_written(None);
        feed.owner.store(FeedOwner::Bridge);
        Ok(())
    }

    /// Own a feed's value now: write `answer` and pause (a scripted crash).
    /// The round is stamped at T's head — a scenario's observation is made on
    /// the devnet, at the devnet's time.
    pub async fn override_answer(&self, ctx: &Ctx, name: &str, answer: i128) -> Result<()> {
        let feed = self.find(name)?;
        self.ensure_installed(ctx, feed).await?;
        let head = ctx.target_rpc.block_number().await?;
        let (_, block) = ctx.target_rpc.head_and_block(head).await?;
        let served_round_id = read_target_round(&ctx.target_rpc, feed.section.target)
            .await?
            .map_or(0, |(_, id)| id);
        // The owner first: a pass racing the write must not read the
        // scenario's round as its own to overwrite.
        feed.owner.store(FeedOwner::Scenario);
        write_round(
            &ctx.target_rpc,
            feed.section.target,
            Round {
                answer,
                updated_at: block.header.timestamp,
            },
            served_round_id,
            self.chunk_size,
        )
        .await
    }

    fn find(&self, name: &str) -> Result<&FeedRuntime> {
        self.feeds
            .iter()
            .find(|f| f.section.name == name)
            .ok_or_else(|| Error::FeedBridgeUnknown {
                feed: name.to_string(),
            })
    }
}

/// The `/admin/feed` list row.
#[derive(Debug, serde::Serialize)]
pub(crate) struct FeedStatus {
    pub name: String,
    pub target: String,
    pub source: String,
    /// Who owns the value now (the pause's own name).
    pub owner: FeedOwner,
    /// The answer of the round the bridge last wrote (or found in step).
    pub confirmed_answer: Option<i128>,
    /// That round's `updatedAt` — the source's own stamp, and the stamp the
    /// target serves.
    pub confirmed_source_stamp: Option<u64>,
    /// The last pass fault (a source outage, a refused write), when one is
    /// active: /admin/feed must show a stuck feed, not a stale success.
    pub last_error: Option<String>,
    /// The feed's decimals (the source's; the install writes the same).
    pub decimals: u8,
}
