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
//! Scenario discipline, the named-feed contract both engines serve
//! (`diorama_devnet::named_feeds`): `override` holds a feed at a scripted
//! answer, which the bridge restates at the scripted heartbeat so the
//! scenario does not go stale by itself; `pause` is the outage — the bridge
//! stops and the round ages; `resume` hands the feed back to its source. A
//! write that did not come through those doors is a scenario too: the bridge
//! detects it (the target no longer holds the round it last wrote) and
//! pauses the feed instead of overwriting the value.
pub(crate) mod chainlink;
pub(crate) mod http;
pub(crate) mod metrics;
pub(crate) mod policy;

use crate::ctx::Ctx;
use crate::error::{Error, Result};
use diorama_config::FeedSection;
use diorama_devnet::facts::Fact;
use diorama_devnet::named_feeds::{restate_due, FeedOwner, FeedStatus};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(crate) use http::admin_routes;

use crate::feed::chainlink::{
    install, is_installed, read_decimals, read_round, read_target_round, write_round, Round,
};
pub(crate) use crate::feed::metrics::FeedBridgeMetrics;
use crate::feed::policy::{step, Step};

/// What a scenario holds a feed at, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Nothing: the bridge follows the source.
    Source,
    /// The outage: nobody writes the feed, and its round ages.
    Paused,
    /// A scripted answer, restated at the scripted heartbeat.
    Scripted(i128),
}

impl Hold {
    fn owner(self) -> FeedOwner {
        match self {
            Hold::Source => FeedOwner::Bridge,
            Hold::Paused | Hold::Scripted(_) => FeedOwner::Scenario,
        }
    }
}

/// One feed's runtime state (the section is the config; this is the truth the
/// pass compares against).
struct FeedRuntime {
    section: FeedSection,
    /// The round the bridge last wrote (or found already in step). `None` is
    /// first contact: a fresh install, a restart, or a hand-back.
    written: Mutex<Option<Round>>,
    /// What a scenario holds the feed at.
    hold: Mutex<Hold>,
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

    fn hold(&self) -> Hold {
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_hold(&self, hold: Hold) {
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner) = hold;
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
    /// How old a scripted round may get before the bridge restates it.
    scripted_heartbeat_secs: u64,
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
                hold: Mutex::new(Hold::Source),
                last_error: Mutex::new(None),
                decimals,
            });
        }
        Ok(Self {
            feeds,
            poll: Duration::from_millis(section.poll_interval_ms),
            chunk_size: ctx.engine.loops.chunk_size,
            scripted_heartbeat_secs: ctx.engine.scripted_feed_heartbeat_secs,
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

    /// One feed, one pass: a held feed is the scenario's (restated when it is
    /// scripted and due, left alone when it is paused); otherwise make sure
    /// the target is the bridge's own runtime, read both sides, and apply the
    /// policy's decision.
    async fn pass_one(&self, ctx: &Ctx, feed: &FeedRuntime) -> Result<()> {
        match feed.hold() {
            Hold::Source => {}
            Hold::Paused => return Ok(()),
            Hold::Scripted(answer) => return self.restate_if_due(ctx, feed, answer).await,
        }
        // The source is read at the block T mirrors, not at the source's own
        // head: a round T's clock has not reached yet would carry a stamp in
        // T's future. Before the first applied block there is nothing to
        // mirror.
        let Some(at) = ctx.plane.state.source_last_block()? else {
            return Ok(());
        };
        self.ensure_installed(ctx, feed).await?;
        let (source, source_id) =
            read_round(&ctx.source_rpc, feed.section.source, Some(at)).await?;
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
            Step::Publish => {
                self.publish(ctx, feed, (source, source_id), (target, served_round_id))
                    .await?;
            }
            Step::Pause { found } => self.pause_on(ctx, feed, found),
        }
        Ok(())
    }

    /// Restate a scripted answer once its round is the scripted heartbeat old
    /// on T's own clock. A target that no longer holds the scripted answer
    /// was moved through another door (the silent `/admin/feed` control): the
    /// bridge stops restating and leaves the value alone.
    async fn restate_if_due(&self, ctx: &Ctx, feed: &FeedRuntime, answer: i128) -> Result<()> {
        let Some((target, served_round_id)) =
            read_target_round(&ctx.target_rpc, feed.section.target).await?
        else {
            return Ok(());
        };
        if target.answer != answer {
            feed.set_hold(Hold::Paused);
            tracing::warn!(
                feed = %feed.section.name,
                scripted = answer,
                found = target.answer,
                "the scripted answer was moved by another writer; the bridge stops restating it"
            );
            return Ok(());
        }
        let head_ts = head_timestamp(ctx).await?;
        if !restate_due(head_ts, target.updated_at, self.scripted_heartbeat_secs) {
            return Ok(());
        }
        let round = Round {
            answer,
            updated_at: head_ts,
        };
        write_round(
            &ctx.target_rpc,
            feed.section.target,
            Some((target, served_round_id)),
            (round, None),
            self.chunk_size,
        )
        .await?;
        feed.set_written(Some(round));
        tracing::info!(
            feed = %feed.section.name,
            answer,
            stamp = head_ts,
            "feed bridge restated the scripted answer (its heartbeat)"
        );
        Ok(())
    }

    /// Write the source's round onto the target and record it as the bridge's;
    /// `served` is the round the target serves now, which the write keeps in
    /// the target's history.
    async fn publish(
        &self,
        ctx: &Ctx,
        feed: &FeedRuntime,
        (source, source_id): (Round, u128),
        served: (Round, u128),
    ) -> Result<()> {
        write_round(
            &ctx.target_rpc,
            feed.section.target,
            Some(served),
            (source, Some(source_id)),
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
        feed.set_hold(Hold::Paused);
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
                let hold = f.hold();
                FeedStatus {
                    name: f.section.name.clone(),
                    target: format!("{:?}", f.section.target).to_lowercase(),
                    source: format!("{:?}", f.section.source).to_lowercase(),
                    owner: hold.owner(),
                    confirmed_answer: written.map(|r| r.answer),
                    confirmed_source_stamp: written.map(|r| r.updated_at),
                    scripted_answer: match hold {
                        Hold::Scripted(answer) => Some(answer),
                        Hold::Source | Hold::Paused => None,
                    },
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

    /// The outage: the bridge stops writing this feed and nothing restates
    /// its round, so it ages past the consumer's bound.
    pub fn pause(&self, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        feed.set_hold(Hold::Paused);
        tracing::warn!(feed = %feed.section.name, "feed paused: its round ages until resume");
        Ok(())
    }

    /// Hand a feed back to the bridge; the written round is forgotten so the
    /// next pass is first contact and re-establishes the source's round (the
    /// hand-back rule).
    pub fn resume(&self, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        feed.set_written(None);
        feed.set_hold(Hold::Source);
        tracing::info!(feed = %feed.section.name, "feed resumed: the bridge follows the source again");
        Ok(())
    }

    /// Hold a feed at `answer`: write it now and restate it at the scripted
    /// heartbeat. The round is stamped at T's head — a scenario's observation
    /// is made on the devnet, at the devnet's time.
    pub async fn override_answer(&self, ctx: &Ctx, name: &str, answer: i128) -> Result<()> {
        let feed = self.find(name)?;
        self.ensure_installed(ctx, feed).await?;
        let served = read_target_round(&ctx.target_rpc, feed.section.target).await?;
        let round = Round {
            answer,
            updated_at: head_timestamp(ctx).await?,
        };
        // The hold first: a pass racing the write must not read the
        // scenario's round as a foreign one, nor as its own to overwrite.
        feed.set_hold(Hold::Scripted(answer));
        write_round(
            &ctx.target_rpc,
            feed.section.target,
            served,
            (round, None),
            self.chunk_size,
        )
        .await?;
        feed.set_written(Some(round));
        tracing::warn!(feed = %feed.section.name, answer, stamp = round.updated_at, "feed overridden: a scenario holds its answer");
        Ok(())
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

/// T's head timestamp: the devnet's own clock, which a scripted round is
/// stamped and aged on.
async fn head_timestamp(ctx: &Ctx) -> Result<u64> {
    let head = ctx.target_rpc.block_number().await?;
    let (_, block) = ctx.target_rpc.head_and_block(head).await?;
    Ok(block.header.timestamp)
}
