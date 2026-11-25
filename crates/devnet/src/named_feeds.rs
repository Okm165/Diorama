//! The named-feed contract: the wire shapes of `/admin/feed` (the list),
//! `/admin/feed/override`, `/admin/feed/pause` and `/admin/feed/resume`.
//!
//! Both engines serve these routes with these types, so a caller does not
//! know which chain it is talking to beyond the URL: chain 1's feeds are the
//! mainnet engine's feed bridge, chain 999's are the venue engine's mirrored
//! oracle words and the simulator's prints. The verbs mean the same on both:
//!
//! * **override** `{name, answer}` — a scenario owns the feed at this raw
//!   answer (the feed's own decimals). The harness's writer stops following
//!   the source for this feed, and the engine restates the scripted answer at
//!   the scripted heartbeat, so a scenario does not go stale by itself;
//! * **pause** `{name}` — the outage: the writer stops and nothing restates
//!   the round, so it ages past the consumer's bound;
//! * **resume** `{name}` — the feed goes back to its source.
//!
//! The state is the engine's own and lives with the process: a restarted
//! engine starts every feed on its source again.
use serde::{Deserialize, Serialize};

/// Who owns a feed's value: the harness's writer following the source (the
/// bridge), or a scenario until the hand-back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedOwner {
    Bridge,
    Scenario,
}

/// One row of `GET /admin/feed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedStatus {
    pub name: String,
    /// Where the answer is served on the devnet chain (the address a consumer
    /// reads; for an adapter word, the adapter and its slot).
    pub target: String,
    /// Where the unscripted answer comes from.
    pub source: String,
    pub owner: FeedOwner,
    /// The answer of the round the feed serves, as its writer last knew it.
    pub confirmed_answer: Option<i128>,
    /// That round's `updatedAt`: the source's own stamp while the feed
    /// follows its source, the scripted stamp under an override.
    pub confirmed_source_stamp: Option<u64>,
    /// The scripted answer while a scenario holds the feed at one (`null`
    /// under a pause: an outage has no answer to restate).
    pub scripted_answer: Option<i128>,
    /// The last fault, when one is active: the list must show a stuck feed,
    /// not a stale success.
    pub last_error: Option<String>,
    pub decimals: u8,
}

/// The body of `pause` and `resume`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedNameRequest {
    pub name: String,
}

/// The body of `override`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedOverrideRequest {
    pub name: String,
    /// The raw answer, in the feed's own decimals.
    pub answer: i128,
}

/// The answer to `override`, `pause` and `resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedAck {
    pub name: String,
    pub owner: FeedOwner,
}

/// Whether a scripted round is due its restatement: it is at least the
/// scripted heartbeat old on the devnet chain's own clock.
#[must_use]
pub fn restate_due(head_ts: u64, round_ts: u64, heartbeat_secs: u64) -> bool {
    head_ts.saturating_sub(round_ts) >= heartbeat_secs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire values a caller keys on, pinned: both engines answer them.
    #[test]
    fn the_wire_shape_is_one_for_both_engines() {
        let ack = FeedAck {
            name: "WHYPE/USD".into(),
            owner: FeedOwner::Scenario,
        };
        assert_eq!(
            serde_json::to_string(&ack).unwrap(),
            r#"{"name":"WHYPE/USD","owner":"scenario"}"#
        );
        let request: FeedOverrideRequest =
            serde_json::from_str(r#"{"name":"WHYPE/USD","answer":4000000000}"#).unwrap();
        assert_eq!(request.answer, 4_000_000_000);
        assert!(serde_json::from_str::<FeedNameRequest>(r#"{"name":"x","answer":1}"#).is_err());
    }

    #[test]
    fn a_scripted_round_is_restated_at_its_heartbeat() {
        assert!(!restate_due(1_000, 701, 300));
        assert!(restate_due(1_000, 700, 300));
        // A round stamped ahead of the head is not due.
        assert!(!restate_due(1_000, 1_005, 300));
    }
}
