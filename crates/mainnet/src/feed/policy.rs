//! The bridge's publish policy: when the target follows the source, and when
//! a divergence is a scenario's write (pause, never overwrite). Pure — the
//! rules are testable without a chain.
use crate::feed::chainlink::Round;

/// The pass decision.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The target already serves the source's round: nothing to write. The
    /// caller records it as the bridge's own (a restarted bridge adopts the
    /// round it wrote before, without a second write).
    Held,
    /// Write the source's round.
    Publish,
    /// The target holds a round the bridge did not write: a scenario owns it.
    Pause { found: Round },
}

/// The rules, in order:
/// 1. the bridge wrote a round and the target no longer holds it → a scenario
///    wrote it: pause, never overwrite a scenario's value;
/// 2. the target serves the source's round (answer **and** stamp) → in step;
/// 3. otherwise publish the source's round. The stamp is part of the round:
///    Chainlink's heartbeat republishes an unchanged answer with a new
///    `updatedAt`, and a consumer's max-age is measured from that stamp, so
///    the same answer under a newer stamp is a round to forward.
pub(crate) fn step(written: Option<Round>, target: Round, source: Round) -> Step {
    if let Some(written) = written {
        if target != written {
            return Step::Pause { found: target };
        }
    }
    if target == source {
        return Step::Held;
    }
    Step::Publish
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(answer: i128, updated_at: u64) -> Round {
        Round { answer, updated_at }
    }

    #[test]
    fn the_pause_rule_never_overwrites_a_scenario() {
        // The bridge wrote 2000; the target now holds 1500 (a crash): pause.
        assert_eq!(
            step(Some(round(2000, 10)), round(1500, 11), round(2000, 10)),
            Step::Pause {
                found: round(1500, 11)
            }
        );
        // A re-stamp of the bridge's own answer is a foreign write too: the
        // bridge is the only writer of the stamp it carries.
        assert_eq!(
            step(Some(round(2000, 10)), round(2000, 99), round(2000, 10)),
            Step::Pause {
                found: round(2000, 99)
            }
        );
    }

    #[test]
    fn the_target_follows_the_source_answer_and_stamp() {
        // The target still holds the bridge's round; the source moved: publish.
        assert_eq!(
            step(Some(round(2000, 10)), round(2000, 10), round(2100, 22)),
            Step::Publish
        );
        // Nothing moved: no write.
        assert_eq!(
            step(Some(round(2000, 10)), round(2000, 10), round(2000, 10)),
            Step::Held
        );
    }

    /// The source republished the same answer on its heartbeat. The answer did
    /// not move, but the stamp did, and the stamp is what the target carries.
    #[test]
    fn a_source_heartbeat_is_a_round_to_forward() {
        assert_eq!(
            step(Some(round(2000, 10)), round(2000, 10), round(2000, 3610)),
            Step::Publish
        );
    }

    /// First contact (a fresh install, or a restarted bridge): whatever the
    /// target holds is replaced by the source's round, and a target that
    /// already serves it is adopted without a write.
    #[test]
    fn first_contact_publishes_or_adopts() {
        assert_eq!(step(None, round(0, 0), round(2000, 10)), Step::Publish);
        assert_eq!(step(None, round(999, 5), round(2000, 10)), Step::Publish);
        assert_eq!(step(None, round(2000, 10), round(2000, 10)), Step::Held);
    }
}
