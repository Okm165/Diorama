//! `print_sync` — keep the mirror's on-chain spot prints in step with the sim's
//! own oracle.
//!
//! Why this exists
//! ---------------
//! A venue-sim mirror seeds each `MirrorPriceFeed` once at deploy; only a
//! scenario control moves it. The consumer (the indexer) refuses any round that
//! diverges more than 1500 bps from the sim venue's own `oraclePx`, and any
//! round that moves more than 2000 bps from the previous served answer; on a
//! refusal it keeps the previous served price. A long-running sim walks its
//! oracle, so a seeded print drifts out of the bound and the asset becomes
//! unpricable (measured 2026-11-21: the x-* set sat 4–12 % high after a day,
//! xSOXL 29 % — refused every round, held at the deploy print).
//!
//! The loop reads the sim's oracle in-process (the same value `/info` serves),
//! reads the feed's current answer and decimals off V, and steps the print
//! toward the oracle through the engine's journaled `/admin/feed` control —
//! clamped per pass and with a deadband, so both of the consumer's bounds hold
//! by construction. A scenario control that moves a feed is followed, not
//! fought: the next pass steps from whatever the chain holds.
//!
//! The loop is each feed's **only writer**. The deadband is the feed's
//! deviation threshold; `heartbeat_secs` is its heartbeat: an unmoved print is
//! restated once its round is that old, and only while the sim's own oracle
//! for the coin is live — a stalled market plane writes nothing, so the print
//! ages and the consumer's staleness rule can fire. Nothing else re-stamps a
//! round to keep it looking fresh.
//!
//! The step function is pure and pinned by a table; the loop is the IO shell.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::Address;
use diorama_anvil::Rpc;
use diorama_config::PrintSyncSection;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

use crate::feed::MarketFeed;

/// The answer to write this pass, or `None` when the print is inside the
/// deadband (or either side is not a positive price — a foreign feed layout,
/// which the caller must not guess at).
///
/// `deadband_bps` is measured against the current answer (the served value the
/// consumer compares), and the step is capped at `max_step_bps` of the same
/// base — the consumer's own two bounds are 1500/2000 bps, so a policy well
/// under them leaves margin for a rounding unit.
#[must_use]
pub(crate) fn next_print(current: i128, oracle: i128, deadband_bps: u16, max_step_bps: u16) -> Option<i128> {
    if current <= 0 || oracle <= 0 {
        return None;
    }
    let delta = oracle - current;
    let magnitude = delta.unsigned_abs();
    let base = current.unsigned_abs();
    if magnitude.saturating_mul(10_000) <= base.saturating_mul(u128::from(deadband_bps)) {
        return None;
    }
    let cap = base.saturating_mul(u128::from(max_step_bps)) / 10_000;
    let step = magnitude.min(cap) as i128;
    if step == 0 {
        return None;
    }
    let next = if delta < 0 { current - step } else { current + step };
    (next > 0 && next != current).then_some(next)
}

/// A venue Decimal at the feed's own decimals, as the integer the feed stores.
fn scale(price: Decimal, decimals: u32) -> Option<i128> {
    price.checked_mul(Decimal::from(10u32.checked_pow(decimals)?))?.to_i128()
}

/// Start the follow loop when `[services.venue_sim.print_sync]` is configured.
///
/// Refuses (loudly, once) when the two endpoints it needs are absent: the
/// engine admin to write through and anvil V to read the current answer.
pub(crate) fn spawn(sim_section: &diorama_config::VenueSimSection, feed: &Arc<MarketFeed>, http: reqwest::Client) {
    let Some(sync) = &sim_section.print_sync else {
        return;
    };
    let (Some(admin_base), Some(anvil_url)) = (&sim_section.engine_admin_url, &sim_section.anvil_url) else {
        tracing::warn!(
            "print_sync is configured but engine_admin_url/anvil_url is unset — the print follow is disabled"
        );
        return;
    };
    let feeds = parse_feeds(sync);
    if feeds.len() != sync.feeds.len() {
        tracing::warn!(
            configured = sync.feeds.len(),
            parsed = feeds.len(),
            "print_sync: an entry has an unparseable feed address and was dropped"
        );
    }
    if feeds.is_empty() {
        return;
    }
    let url = format!("{}/admin/feed", admin_base.trim_end_matches('/'));
    let anvil_url = anvil_url.clone();
    let interval = Duration::from_millis(sync.interval_ms);
    let policy = Policy {
        deadband_bps: sync.deadband_bps,
        max_step_bps: sync.max_step_bps,
        heartbeat_secs: sync.heartbeat_secs,
        interval_secs: sync.interval_ms.div_ceil(1_000),
    };
    let timeout = Duration::from_secs(sim_section.rpc_timeout_secs);
    let feed = Arc::clone(feed);
    tokio::spawn(async move {
        let Ok(rpc) = Rpc::new(&anvil_url, timeout) else {
            tracing::warn!("print_sync: anvil V client build failed — the print follow is disabled");
            return;
        };
        follow_loop(rpc, feed, http, url, feeds, policy, interval).await;
    });
}

/// The follow loop: one pass over every configured feed, then the pinned-cadence sleep.
///
/// The lead the restate threshold subtracts is the **visit period**, not the configured
/// sleep: a pass that overruns the sleep runs back-to-back, so each coin is revisited once
/// per pass duration. Seeding the period with the configured interval keeps the first pass's
/// lead honest to what the loop was asked to do; every later pass uses its measured period.
#[allow(clippy::too_many_arguments)] // the loop's inputs, named; a struct would hide the call contract
async fn follow_loop(rpc: Rpc, feed: Arc<MarketFeed>, http: reqwest::Client, url: String, feeds: Vec<(String, Address)>, policy: Policy, interval: Duration) {
    let mut decimals: HashMap<Address, u32> = HashMap::new();
    let mut period = interval;
    loop {
        let started = tokio::time::Instant::now();
        let pass = Policy {
            interval_secs: period.as_secs().max(1),
            ..policy
        };
        for (coin, address) in &feeds {
            follow_one(&rpc, &feed, &http, &url, &mut decimals, coin, *address, pass).await;
        }
        let elapsed = started.elapsed();
        period = pass_period(elapsed, interval);
        // Pin the **start-to-start** cadence. Sleeping the interval *after* the pass adds the
        // pass's own work to every period: measured 2026-12-01, a ~55 s pass over the venue
        // prints against a 15 s sleep made each coin's period ~55 s while the heartbeat lead
        // subtracted 15 s, so the worst served round reached 355 s against the 300 s
        // heartbeat — and the consumer's no-grace guard refused those coins mid-rotation.
        // Submitting the elapsed time keeps the period at the declared interval whenever a
        // pass fits inside it.
        if elapsed < interval {
            tokio::time::sleep(interval - elapsed).await;
        }
    }
}

/// The section's write policy (the pass's three numbers, named).
#[derive(Clone, Copy)]
struct Policy {
    deadband_bps: u16,
    max_step_bps: u16,
    heartbeat_secs: Option<u64>,
    /// The pass's **start-to-start period** (see [`pass_period`]). The heartbeat is due one
    /// period early: the loop can only restate on a visit, so waiting for the round to reach
    /// the declared heartbeat guarantees the next visit lands past the consumer's bound. The
    /// lead is the real visit period — the sleep plus a pass's own work when the pass
    /// overruns it — not a margin invented here.
    interval_secs: u64,
}

/// The print pass's **start-to-start period**: the cadence is pinned at `interval`, so a pass
/// that finishes inside it yields `interval`; a pass that overruns it runs back-to-back and
/// *is* the period. The heartbeat lead must subtract this, never the configured sleep alone:
/// a sleep-after-pass loop's real period is `interval + pass`.
#[must_use]
pub(crate) fn pass_period(elapsed: Duration, interval: Duration) -> Duration {
    elapsed.max(interval)
}

/// Whether an unmoved print is due its heartbeat: the round plus the loop's
/// next tick would reach `heartbeat_secs`, **and** the sim's oracle for the coin
/// was updated within the market plane's staleness window. A publisher that has
/// stopped hearing its source must not vouch for the price.
///
/// The tick lead is what keeps the round inside the declared heartbeat: the
/// loop restates at `heartbeat - interval` so the *published* round is at most
/// `heartbeat` old when the consumer reads it. Without it, a writer whose tick
/// lands just after the bound crosses it on every cycle by construction.
#[must_use]
pub(crate) fn heartbeat_due(
    heartbeat_secs: Option<u64>,
    updated_at_s: u64,
    oracle_at_ms: Option<u64>,
    now_ms: u64,
    interval_secs: u64,
) -> bool {
    let (Some(heartbeat), Some(oracle_at)) = (heartbeat_secs, oracle_at_ms) else {
        return false;
    };
    let round_age_s = (now_ms / 1000).saturating_sub(updated_at_s);
    let oracle_live = now_ms.saturating_sub(oracle_at) <= MarketFeed::MAX_STALE_MS;
    oracle_live && round_age_s.saturating_add(interval_secs) >= heartbeat
}

/// One feed's pass: read the oracle and the chain's answer, and step the print
/// when the drift clears the deadband (or restate it on its heartbeat). Every
/// early return is "nothing to do or nothing this loop may safely touch" — a
/// feed that is not installed, a coin the sim does not carry, or a drift
/// inside the deadband.
#[allow(clippy::too_many_arguments)] // one pass's inputs, named; a struct would hide the call contract
async fn follow_one(
    rpc: &Rpc,
    feed: &MarketFeed,
    http: &reqwest::Client,
    url: &str,
    decimals: &mut HashMap<Address, u32>,
    coin: &str,
    address: Address,
    policy: Policy,
) {
    // The asset's oracle: a perp-only hold (`make basis`) is not followed.
    let Some(oracle) = feed.asset_oracle(coin) else { return };
    let Some((current, scale_by)) = installed_print(rpc, decimals, address).await else {
        return;
    };
    let Some(oracle) = scale(oracle, scale_by) else { return };
    let (answer, heartbeat) = if let Some(answer) =
        next_print(current, oracle, policy.deadband_bps, policy.max_step_bps)
    {
        (answer, false)
    } else {
        let Ok(Some(updated_at)) = diorama_devnet::feeds::read_feed_updated_at(rpc, address).await else {
            return;
        };
        if !heartbeat_due(policy.heartbeat_secs, updated_at, feed.last_ctx_at(coin), crate::now_ms(), policy.interval_secs) {
            return;
        }
        (current, true)
    };
    let request = diorama_devnet::feeds::FeedControlRequest {
        feed: address,
        mode: diorama_devnet::feeds::FeedMode::Set,
        pct: None,
        answer: Some(answer),
    };
    match http.post(url).json(&request).send().await {
        Ok(response) if response.status().is_success() => {
            tracing::info!(
                coin = %coin,
                before = current,
                oracle,
                answer,
                heartbeat,
                "print_sync: wrote the mirror print (a step toward the sim oracle, or its heartbeat)"
            );
        }
        // A scenario holds the feed by name (`/admin/feed/override` or
        // `/pause` on the engine): the engine's door is shut on purpose, and
        // this loop writes again on the pass after the resume.
        Ok(response) if response.status() == reqwest::StatusCode::CONFLICT => {
            tracing::debug!(coin = %coin, "print_sync: the feed is held by a scenario; not written");
        }
        Ok(response) => {
            tracing::warn!(
                coin = %coin,
                status = %response.status(),
                "print_sync: the engine refused a feed write"
            );
        }
        // `without_url`: reqwest prints the request URL in its own message.
        Err(e) => tracing::warn!(coin = %coin, error = %e.without_url(), "print_sync: engine admin unreachable"),
    }
}

/// The feed's current answer and decimals, when a mirror feed is installed at
/// `address`.
///
/// The answer is read first: a feed that is not installed yet reads zero in
/// every slot, and its zero `decimals` must never be remembered — the install
/// lands later (the consumer's deploy), and a print scaled at 0 decimals would
/// be walked down 15 % a pass toward a price a hundred million times too small.
async fn installed_print(
    rpc: &Rpc,
    decimals: &mut HashMap<Address, u32>,
    address: Address,
) -> Option<(i128, u32)> {
    let current = diorama_devnet::feeds::read_feed_answer(rpc, address).await.ok()??;
    if current <= 0 {
        return None;
    }
    if let Some(known) = decimals.get(&address) {
        return Some((current, *known));
    }
    match diorama_devnet::feeds::read_feed_decimals(rpc, address).await {
        Ok(Some(d)) if d > 0 => {
            decimals.insert(address, u32::from(d));
            Some((current, u32::from(d)))
        }
        // Half-installed, or a layout this loop must not guess at.
        _ => None,
    }
}

fn parse_feeds(section: &PrintSyncSection) -> Vec<(String, Address)> {
    section
        .feeds
        .iter()
        .filter_map(|f| Address::from_str(&f.feed).ok().map(|a| (f.coin.clone(), a)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{heartbeat_due, next_print};

    /// The heartbeat restates a quiet print once its round is old enough, and
    /// only while the sim still hears its own source: a stalled market plane
    /// must let the print age.
    #[test]
    fn the_heartbeat_needs_an_old_round_and_a_live_oracle() {
        let now = 10_000_000u64; // ms
        let secs = now / 1000;
        let live = Some(now - 5_000);
        // Not configured: never.
        assert!(!heartbeat_due(None, 0, live, now, 15));
        // The round is younger than the heartbeat: not yet.
        assert!(!heartbeat_due(Some(300), secs - 284, live, now, 15));
        // Old enough, oracle live: due.
        assert!(heartbeat_due(Some(300), secs - 285, live, now, 15));
        // Old enough, but the oracle has not been heard inside the staleness
        // window (or never): the print must age.
        assert!(!heartbeat_due(Some(300), secs - 900, Some(now - 31_000), now, 15));
        assert!(!heartbeat_due(Some(300), secs - 900, None, now, 15));
    }

    /// The decision table: the deadband holds a quiet feed quiet, a real drift
    /// steps toward the oracle, and a step larger than the cap is clamped — the
    /// consumer's two bounds (1_500 bps divergence, 2_000 bps per round) hold by
    /// construction with the policy's defaults (100/1_500).
    /// The lead is the pass's real period: a pass inside the interval keeps the pinned
    /// cadence, a pass that overruns it (the measured 55 s print sweep over a 15 s sleep)
    /// becomes the period, so the restate lands before the heartbeat rather than one sleep
    /// after it.
    #[test]
    fn the_pass_period_is_the_pinned_cadence_or_the_pass_itself() {
        use std::time::Duration;
        assert_eq!(
            super::pass_period(Duration::from_secs(5), Duration::from_secs(15)),
            Duration::from_secs(15),
            "a pass inside the interval keeps the declared cadence"
        );
        assert_eq!(
            super::pass_period(Duration::from_secs(55), Duration::from_secs(15)),
            Duration::from_secs(55),
            "an overrunning pass is the period; the lead must name it"
        );
    }

    #[test]
    fn the_print_step_holds_the_deadband_and_clamps_the_cap() {
        // Inside the deadband: no write (a price's own dust must not churn rounds).
        assert_eq!(next_print(3_201_200_000, 3_210_000_000, 100, 1_500), None);
        // Exactly at the deadband: still held (<=, not <).
        assert_eq!(next_print(10_000_000_000, 10_010_000_000, 100, 1_500), None);
        // A small drift: the exact oracle is written.
        assert_eq!(next_print(32_012_000_000, 32_500_000_000, 100, 1_500), Some(32_500_000_000));
        assert_eq!(next_print(32_012_000_000, 31_500_000_000, 100, 1_500), Some(31_500_000_000));
        // A drift beyond the cap: one bounded step (15 % of the current answer).
        let step = next_print(10_000_000_000, 6_000_000_000, 100, 1_500).expect("a step");
        assert_eq!(step, 8_500_000_000, "100 down by at most 15 % per pass");
        let step = next_print(10_000_000_000, 14_000_000_000, 100, 1_500).expect("a step");
        assert_eq!(step, 11_500_000_000, "100 up by at most 15 % per pass");
        // A foreign layout is never guessed at.
        assert_eq!(next_print(0, 100, 100, 1_500), None);
        assert_eq!(next_print(100, 0, 100, 1_500), None);
        assert_eq!(next_print(-5, 100, 100, 1_500), None);
        // A cap small enough to round to zero changes nothing.
        assert_eq!(next_print(100, 10_000, 0, 1), None);
    }

    /// A correcting pass converges: repeated capped steps reach the oracle and
    /// then stop (no infinite churn around the deadband).
    #[test]
    fn repeated_steps_converge_and_then_hold() {
        let mut answer = 10_000_000_000i128;
        let oracle = 6_000_000_000i128;
        let mut passes = 0;
        while let Some(next) = next_print(answer, oracle, 100, 1_500) {
            answer = next;
            passes += 1;
            assert!(passes < 100, "the cap must converge");
        }
        assert!(
            (answer - oracle).unsigned_abs() * 10_000 <= answer.unsigned_abs() * 100,
            "converged inside the deadband"
        );
    }
}
