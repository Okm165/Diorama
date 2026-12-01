//! The venue engine's named feeds: chain 999's side of the contract both
//! engines serve (`diorama_devnet::named_feeds`) — `/admin/feed` (the list),
//! `/admin/feed/override`, `/admin/feed/pause`, `/admin/feed/resume`.
//!
//! Two kinds of feed live on V, each with one unscripted writer:
//!
//! * an **oracle word** of the RedStone multi-feed adapter. The follow
//!   mirrors it from the source (a fixed closure); its packed word carries the
//!   relayer's own timestamps. A hold marks the word devnet-owned, which is
//!   the follow's existing copy-on-write rule: the follow keeps running and
//!   skips exactly that word;
//! * a **print**: a `MirrorPriceFeed` aggregator the simulator's `print_sync`
//!   writes from its own oracle, through this engine's `POST /admin/feed`. A
//!   hold makes that door refuse the print (409), so the simulator's loop
//!   cannot fight a scenario or end an outage.
//!
//! Under an override the engine itself restates the scripted answer at the
//! scripted heartbeat; under a pause nothing does, and the round ages. A
//! resume puts the source's current word back at once (through the follow's
//! own read, so it is the word the follow's next window would find) or lets
//! `print_sync` step the print back.
//!
//! The hold is this process's state. A word found marked at boot with no hold
//! behind it is one a previous process left; it is released, because a
//! scenario nobody is restating must not look like a live feed.
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::sol;
use diorama_devnet::engine::Engine as _;
use diorama_devnet::feeds::{FeedControlRequest, FeedMode};
use diorama_devnet::named_feeds::{restate_due, FeedOwner, FeedStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

sol! {
    interface Aggregator {
        function decimals() external view returns (uint8);
    }
}

/// How often the loop looks for a scripted round that is due.
const RESTATE_POLL: Duration = Duration::from_secs(5);
/// The adapter's USD feeds answer in 8 decimals; the aggregator's own
/// `decimals()` is read for the list and this is only the fallback.
const WORD_DECIMALS: u8 = 8;

/// One served round: the answer and the stamp it carries on V.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Round {
    answer: i128,
    stamp: u64,
}

/// The adapter's packed word: `[flag: 8][value: 152][blockTimestamp: 48][dataTimestamp ms: 48]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Word {
    flag: u8,
    value: U256,
    block_ts: u64,
    data_ts_ms: u64,
}

const MASK48: u64 = (1 << 48) - 1;

impl Word {
    fn unpack(word: U256) -> Self {
        let low = |shift: usize| (word >> shift).as_limbs()[0] & MASK48;
        Self {
            flag: (word >> 248usize).as_limbs()[0] as u8,
            value: (word >> 96usize) & ((U256::from(1) << 152usize) - U256::from(1)),
            block_ts: low(48),
            data_ts_ms: low(0),
        }
    }

    fn pack(self) -> U256 {
        (U256::from(self.flag) << 248usize)
            | (self.value << 96usize)
            | (U256::from(self.block_ts & MASK48) << 48usize)
            | U256::from(self.data_ts_ms & MASK48)
    }

    /// The word a scripted answer is written as: this word's flag kept, the
    /// value replaced, both timestamps at `stamp`.
    fn scripted(self, answer: i128, stamp: u64) -> Result<Self> {
        let value = u128::try_from(answer)
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| Error::bad_request(format!("answer {answer} is not a price")))?;
        Ok(Self {
            flag: self.flag,
            value: U256::from(value),
            block_ts: stamp,
            data_ts_ms: stamp.saturating_mul(1000),
        })
    }

    fn round(self) -> Option<Round> {
        let answer = u128::try_from(self.value)
            .ok()
            .and_then(|value| i128::try_from(value).ok())?;
        Some(Round {
            answer,
            stamp: self.block_ts,
        })
    }
}

/// What a scenario holds a feed at, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Nothing: the feed follows its source.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A mirrored adapter word; `feed` is the aggregator a consumer reads.
    Word {
        adapter: Address,
        slot: U256,
        feed: Address,
    },
    /// A simulator print (a `MirrorPriceFeed` aggregator).
    Print { aggregator: Address },
}

struct Feed {
    name: String,
    kind: Kind,
    hold: Mutex<Hold>,
    last_error: Mutex<Option<String>>,
}

impl Feed {
    fn new(name: String, kind: Kind) -> Self {
        Self {
            name,
            kind,
            hold: Mutex::new(Hold::Source),
            last_error: Mutex::new(None),
        }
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

/// The engine's feed table and the holds on it.
pub(crate) struct NamedFeeds {
    feeds: Vec<Feed>,
    heartbeat_secs: u64,
    /// Whether the words a previous process left marked have been released.
    leftovers_released: AtomicBool,
}

impl NamedFeeds {
    /// The table: the engine's own oracle words, then the simulator's prints
    /// (`[services.venue_sim.print_sync]`, named by their coin).
    pub(crate) fn new(
        engine: &diorama_config::EngineSection,
        prints: Vec<(String, Address)>,
    ) -> Self {
        let words = engine.oracle_words.iter().map(|w| {
            Feed::new(
                w.name.clone(),
                Kind::Word {
                    adapter: w.adapter,
                    slot: w.slot,
                    feed: w.feed,
                },
            )
        });
        let prints = prints
            .into_iter()
            .map(|(name, aggregator)| Feed::new(name, Kind::Print { aggregator }));
        Self {
            feeds: words.chain(prints).collect(),
            heartbeat_secs: engine.scripted_feed_heartbeat_secs,
            leftovers_released: AtomicBool::new(false),
        }
    }

    fn find(&self, name: &str) -> Result<&Feed> {
        self.feeds
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| Error::NotFound {
                what: format!("feed `{name}` (GET /admin/feed lists the names)"),
            })
    }

    /// Whether a scenario holds the print at `aggregator` — the question the
    /// shared `POST /admin/feed` door asks before it writes one.
    pub(crate) fn holds_print(&self, aggregator: Address) -> bool {
        self.feeds.iter().any(|f| {
            f.kind == Kind::Print { aggregator } && f.hold() != Hold::Source
        })
    }

    /// `GET /admin/feed`: every feed with the round V serves now.
    pub(crate) async fn list(&self, ctx: &Ctx) -> Vec<FeedStatus> {
        let mut rows = Vec::with_capacity(self.feeds.len());
        for feed in &self.feeds {
            let served = served_round(ctx, feed.kind).await;
            let hold = feed.hold();
            let (target, source) = match feed.kind {
                Kind::Word {
                    adapter,
                    slot,
                    feed: aggregator,
                } => (
                    format!("{aggregator:?}").to_lowercase(),
                    format!("{adapter:?} word {slot:#066x}").to_lowercase(),
                ),
                Kind::Print { aggregator } => (
                    format!("{aggregator:?}").to_lowercase(),
                    format!("venue-sim oracle {}", feed.name),
                ),
            };
            let read_error = served.as_ref().err().map(ToString::to_string);
            let round = served.ok().flatten();
            rows.push(FeedStatus {
                name: feed.name.clone(),
                target,
                source,
                owner: hold.owner(),
                confirmed_answer: round.map(|r| r.answer),
                confirmed_source_stamp: round.map(|r| r.stamp),
                scripted_answer: match hold {
                    Hold::Scripted(answer) => Some(answer),
                    Hold::Source | Hold::Paused => None,
                },
                last_error: read_error.or_else(|| {
                    feed.last_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                }),
                decimals: decimals(ctx, feed.kind).await,
            });
        }
        rows
    }

    /// `POST /admin/feed/override`: hold the feed at `answer`, written now and
    /// restated at the scripted heartbeat.
    pub(crate) async fn override_answer(&self, ctx: &Ctx, name: &str, answer: i128) -> Result<()> {
        let feed = self.find(name)?;
        // The hold first: the follow and the simulator must already be off
        // the feed when the scripted round lands.
        if let Kind::Word { adapter, slot, .. } = feed.kind {
            mark(ctx, adapter, slot)?;
        }
        let before = feed.hold();
        feed.set_hold(Hold::Scripted(answer));
        match write_scripted(ctx, feed.kind, answer).await {
            Ok(stamp) => {
                tracing::warn!(feed = %feed.name, answer, stamp, "feed overridden: a scenario holds its answer");
                Ok(())
            }
            Err(e) => {
                // Nothing was written: the feed is as held as it was before.
                feed.set_hold(before);
                if before == Hold::Source {
                    if let Kind::Word { adapter, slot, .. } = feed.kind {
                        unmark(ctx, adapter, slot)?;
                    }
                }
                Err(e)
            }
        }
    }

    /// `POST /admin/feed/pause`: the outage. The feed's writer stops and
    /// nothing restates the round, so it ages past the consumer's bound.
    pub(crate) fn pause(&self, ctx: &Ctx, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        if let Kind::Word { adapter, slot, .. } = feed.kind {
            mark(ctx, adapter, slot)?;
        }
        feed.set_hold(Hold::Paused);
        tracing::warn!(feed = %feed.name, "feed paused: its round ages until resume");
        Ok(())
    }

    /// `POST /admin/feed/resume`: back to the source. A word gets the
    /// source's current value at once; a print is `print_sync`'s again on its
    /// next pass.
    pub(crate) async fn resume(&self, ctx: &Ctx, name: &str) -> Result<()> {
        let feed = self.find(name)?;
        if let Kind::Word { adapter, slot, .. } = feed.kind {
            release_word(ctx, adapter, slot).await?;
        }
        feed.set_hold(Hold::Source);
        feed.set_last_error(None);
        tracing::info!(feed = %feed.name, "feed resumed: it follows its source again");
        Ok(())
    }

    /// One pass of the loop: release what a previous process left held, then
    /// restate every scripted round that is due.
    async fn pass(&self, ctx: &Ctx) {
        if !self.leftovers_released.load(Ordering::Relaxed) {
            match self.release_leftovers(ctx).await {
                Ok(()) => self.leftovers_released.store(true, Ordering::Relaxed),
                Err(e) => tracing::warn!(error = %e, "named feeds: could not release the words a previous process left held; will retry"),
            }
        }
        for feed in &self.feeds {
            let Hold::Scripted(answer) = feed.hold() else {
                continue;
            };
            match self.restate_if_due(ctx, feed, answer).await {
                Ok(()) => feed.set_last_error(None),
                Err(e) => {
                    feed.set_last_error(Some(e.to_string()));
                    tracing::warn!(feed = %feed.name, error = %e, "named feeds: restating a scripted answer failed; will retry");
                }
            }
        }
    }

    /// A word marked devnet-owned with no hold in this process is a scenario
    /// a previous process held: nobody is restating it, so it goes back to
    /// its source.
    async fn release_leftovers(&self, ctx: &Ctx) -> Result<()> {
        for feed in &self.feeds {
            let Kind::Word { adapter, slot, .. } = feed.kind else {
                continue;
            };
            if feed.hold() != Hold::Source || !is_marked(ctx, adapter, slot)? {
                continue;
            }
            release_word(ctx, adapter, slot).await?;
            tracing::warn!(feed = %feed.name, "named feeds: released a word a previous process left held; it follows its source again");
        }
        Ok(())
    }

    /// Restate a scripted answer once its round is the scripted heartbeat old
    /// on V's clock. A feed that no longer serves the scripted answer was
    /// moved through another door: the engine stops restating and leaves the
    /// value alone (the feed stays held, as a pause).
    async fn restate_if_due(&self, ctx: &Ctx, feed: &Feed, answer: i128) -> Result<()> {
        let Some(served) = served_round(ctx, feed.kind).await? else {
            return Ok(());
        };
        if served.answer != answer {
            feed.set_hold(Hold::Paused);
            tracing::warn!(feed = %feed.name, scripted = answer, found = served.answer, "the scripted answer was moved by another writer; the engine stops restating it");
            return Ok(());
        }
        if !restate_due(head_timestamp(ctx).await?, served.stamp, self.heartbeat_secs) {
            return Ok(());
        }
        let stamp = write_scripted(ctx, feed.kind, answer).await?;
        tracing::info!(feed = %feed.name, answer, stamp, "named feeds: restated the scripted answer (its heartbeat)");
        Ok(())
    }
}

/// The engine's own loop over the holds (it writes nothing while every feed
/// follows its source).
pub(crate) async fn run(ctx: Arc<Ctx>) {
    loop {
        ctx.feeds.pass(&ctx).await;
        tokio::time::sleep(RESTATE_POLL).await;
    }
}

/// V's head timestamp: the clock a scripted round is stamped and aged on.
async fn head_timestamp(ctx: &Ctx) -> Result<u64> {
    let head = ctx.target_rpc.block_number().await?;
    let (_, block) = ctx.target_rpc.head_and_block(head).await?;
    Ok(block.header.timestamp)
}

async fn read_word(rpc: &diorama_anvil::Rpc, adapter: Address, slot: U256) -> Result<U256> {
    Ok(U256::from_be_bytes(
        rpc.storage_at_latest(adapter, slot).await?.0,
    ))
}

/// The round V serves for the feed now (`None`: no round a price reader
/// could use — an empty print, a word wider than a price).
async fn served_round(ctx: &Ctx, kind: Kind) -> Result<Option<Round>> {
    match kind {
        Kind::Word { adapter, slot, .. } => {
            Ok(Word::unpack(read_word(&ctx.target_rpc, adapter, slot).await?).round())
        }
        Kind::Print { aggregator } => {
            let answer = diorama_devnet::feeds::read_feed_answer(&ctx.target_rpc, aggregator).await?;
            let stamp =
                diorama_devnet::feeds::read_feed_updated_at(&ctx.target_rpc, aggregator).await?;
            Ok(answer
                .zip(stamp)
                .filter(|(answer, _)| *answer > 0)
                .map(|(answer, stamp)| Round { answer, stamp }))
        }
    }
}

async fn decimals(ctx: &Ctx, kind: Kind) -> u8 {
    match kind {
        Kind::Word { feed, .. } => ctx
            .target_rpc
            .call_decode(feed, &Aggregator::decimalsCall {})
            .await
            .unwrap_or(WORD_DECIMALS),
        Kind::Print { aggregator } => {
            diorama_devnet::feeds::read_feed_decimals(&ctx.target_rpc, aggregator)
                .await
                .ok()
                .flatten()
                .unwrap_or(0)
        }
    }
}

/// Write the scripted answer as a fresh round; returns its stamp.
async fn write_scripted(ctx: &Ctx, kind: Kind, answer: i128) -> Result<u64> {
    match kind {
        Kind::Word { adapter, slot, .. } => {
            let current = Word::unpack(read_word(&ctx.target_rpc, adapter, slot).await?);
            // Never at or below the stamp already served: a consumer reads a
            // lower stamp as a feed that went backwards.
            let stamp = head_timestamp(ctx).await?.max(current.block_ts + 1);
            let word = current.scripted(answer, stamp)?.pack();
            ctx.target_rpc
                .anvil_set_storage_at(adapter, slot, B256::from(word.to_be_bytes::<32>()))
                .await?;
            Ok(stamp)
        }
        Kind::Print { aggregator } => {
            // A print the consumer's deploy has not seeded has no decimals
            // and no round: an answer written there would be a price at an
            // unknown scale.
            let seeded = diorama_devnet::feeds::read_feed_decimals(&ctx.target_rpc, aggregator)
                .await?
                .is_some_and(|d| d > 0);
            if !seeded {
                return Err(Error::bad_request(format!(
                    "the print at {aggregator} is not seeded yet (no decimals, no round); it cannot be scripted"
                )));
            }
            let outcome = ctx
                .admin()
                .feed_control(&FeedControlRequest {
                    feed: aggregator,
                    mode: FeedMode::Set,
                    pct: None,
                    answer: Some(answer),
                })
                .await?;
            if !outcome.ok {
                return Err(Error::bad_request(outcome.error.unwrap_or_else(|| {
                    "the print refused the scripted answer".to_owned()
                })));
            }
            head_timestamp(ctx).await
        }
    }
}

/// Mark the word devnet-owned: the follow's copy-on-write rule skips it.
fn mark(ctx: &Ctx, adapter: Address, slot: U256) -> Result<()> {
    ctx.plane.shadow.lock()?.mark_slot(adapter, slot);
    Ok(ctx.plane.save_shadow()?)
}

fn unmark(ctx: &Ctx, adapter: Address, slot: U256) -> Result<()> {
    ctx.plane.shadow.lock()?.unmark_slot(adapter, slot);
    Ok(ctx.plane.save_shadow()?)
}

fn is_marked(ctx: &Ctx, adapter: Address, slot: U256) -> Result<bool> {
    Ok(ctx
        .plane
        .shadow
        .lock()?
        .is_shadowed_key(&diorama_anvil::Key::Storage {
            address: adapter,
            slot,
        }))
}

/// Hand the word back to the follow and put the source's current value on V
/// now. The mark goes first, so an update the relayer lands meanwhile is the
/// follow's to write. The read is the follow's own — its source, in its turn,
/// at or past the head the source reports now — so the word is never one the
/// follow has already moved V past (the plain `latest` read it replaces was
/// answered by whichever pool member was picked: measured 2026-11-25, a
/// release at 14:48:16Z put back the round stamped 14:41:35 while the source
/// served 14:48:15).
async fn release_word(ctx: &Ctx, adapter: Address, slot: U256) -> Result<()> {
    unmark(ctx, adapter, slot)?;
    let _turn = ctx.source_turn.lock().await;
    let source = ctx.mirror.follow_source();
    let head = source.head().await?;
    let word = source.storage_at(adapter, slot, head).await?;
    ctx.plane.save_state()?;
    ctx.target_rpc
        .anvil_set_storage_at(adapter, slot, word)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The word measured on the source 2026-11-25 (HYPE/USD): the codec reads
    /// the three fields and packs them back to the same word.
    #[test]
    fn the_adapter_word_round_trips() {
        let raw = U256::from_str_radix(
            "00000000000000000000000000000001581edc7e00006b06c6d001a212788ce0",
            16,
        )
        .unwrap();
        let word = Word::unpack(raw);
        assert_eq!(word.flag, 0);
        assert_eq!(word.value, U256::from(5_773_384_830u64));
        assert_eq!(word.block_ts, 0x6b06_c6d0);
        assert_eq!(word.data_ts_ms, 0x01a2_1278_8ce0);
        assert_eq!(word.pack(), raw);
        assert_eq!(
            word.round(),
            Some(Round {
                answer: 5_773_384_830,
                stamp: 0x6b06_c6d0
            })
        );
    }

    /// A scripted word keeps the flag, replaces the value, and carries one
    /// instant in both timestamp fields (seconds and milliseconds).
    #[test]
    fn a_scripted_word_carries_the_answer_and_one_instant() {
        let current = Word {
            flag: 1,
            value: U256::from(5_773_384_830u64),
            block_ts: 1_795_606_224,
            data_ts_ms: 1_795_606_223_000,
        };
        let scripted = current.scripted(4_000_000_000, 1_795_610_000).unwrap();
        assert_eq!(scripted.flag, 1);
        assert_eq!(scripted.value, U256::from(4_000_000_000u64));
        assert_eq!(scripted.block_ts, 1_795_610_000);
        assert_eq!(scripted.data_ts_ms, 1_795_610_000_000);
        assert_eq!(Word::unpack(scripted.pack()), scripted);
        // Not a price: refused, never written.
        assert!(current.scripted(0, 1).is_err());
        assert!(current.scripted(-5, 1).is_err());
    }

    /// A value wider than a price is not a round a reader could use.
    #[test]
    fn a_word_wider_than_a_price_serves_no_round() {
        let word = Word {
            flag: 0,
            value: U256::from(1) << 140usize,
            block_ts: 1,
            data_ts_ms: 1000,
        };
        assert_eq!(word.round(), None);
    }

    #[test]
    fn a_held_feed_is_the_scenarios() {
        assert_eq!(Hold::Source.owner(), FeedOwner::Bridge);
        assert_eq!(Hold::Paused.owner(), FeedOwner::Scenario);
        assert_eq!(Hold::Scripted(1).owner(), FeedOwner::Scenario);
    }
}
