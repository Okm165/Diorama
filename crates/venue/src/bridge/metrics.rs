//! The bridge's metrics: what crossed the Core↔EVM boundary.
use diorama_devnet::metrics::push_counter;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(crate) struct BridgeMetrics {
    /// EVM→Core credits applied.
    credits: AtomicU64,
    /// Core→EVM completions submitted.
    completions: AtomicU64,
    /// Actions/effects refused (insufficient balance, unrepresentable amount).
    refusals: AtomicU64,
    /// Action streams that did not decode.
    malformed: AtomicU64,
    /// Blocks whose callTracer failed (internal calls unseen that block).
    trace_faults: AtomicU64,
    /// V head minus the processed cursor: the `venue_bridge_pending`
    /// intent — a growing lag is a stuck bridge, a zero lag is caught up.
    lag_blocks: AtomicU64,
    /// The timestamp (ms) of the newest V block the bridge has seen; zero
    /// before the first. Its age against the wall is V's liveness: a head
    /// that stopped advancing keeps `lag_blocks` at zero (the bridge is caught
    /// up to a chain that is not moving).
    head_time_ms: AtomicU64,
    /// Decoded actions by id (index = id; ids are ≤ 24 bits — the array is
    /// dense for the ids the docs define, and a rare unknown id saturates the
    /// last slot).
    actions: [AtomicU64; 18],
}

impl BridgeMetrics {
    pub fn inc_credits(&self) {
        self.credits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_completions(&self) {
        self.completions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_refusals(&self) {
        self.refusals.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_refusals_by(&self, n: u64) {
        self.refusals.fetch_add(n, Ordering::Relaxed);
    }

    pub fn inc_malformed(&self) {
        self.malformed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_trace_faults(&self) {
        self.trace_faults.fetch_add(1, Ordering::Relaxed);
    }

    /// V head minus the processed cursor: `0` = the sim's chain side is
    /// caught up (the market-plane heartbeat's own chain fact).
    pub(crate) fn lag_blocks(&self) -> u64 {
        self.lag_blocks.load(Ordering::Relaxed)
    }

    pub fn set_lag_blocks(&self, lag: u64) {
        self.lag_blocks.store(lag, Ordering::Relaxed);
    }

    pub fn set_head_time_ms(&self, ms: u64) {
        self.head_time_ms.store(ms, Ordering::Relaxed);
    }

    /// How old V's newest block is at `now_ms`, in whole seconds; `None`
    /// before the bridge has seen a block. V stamps a block every second at
    /// the wall clock, so anything past a few seconds is a chain that stopped.
    pub(crate) fn head_age_s(&self, now_ms: u64) -> Option<u64> {
        match self.head_time_ms.load(Ordering::Relaxed) {
            0 => None,
            head => Some(now_ms.saturating_sub(head) / 1_000),
        }
    }

    pub fn count_action(&self, id: u32) {
        let slot = usize::try_from(id)
            .unwrap_or(usize::MAX)
            .min(self.actions.len() - 1);
        self.actions[slot].fetch_add(1, Ordering::Relaxed);
    }

    #[allow(clippy::too_many_lines)] // one rendering/transition table: splitting it would hide the field-to-line mapping
    pub fn render(&self) -> String {
        let mut out = String::with_capacity(1024);
        let c = |out: &mut String, name: &str, help: &str, v: u64| {
            push_counter(out, name, help, &[], v);
        };
        c(
            &mut out,
            "venue_bridge_credits_total",
            "EVM→Core credits applied",
            self.credits.load(Ordering::Relaxed),
        );
        c(
            &mut out,
            "venue_bridge_completions_total",
            "Core→EVM completions submitted",
            self.completions.load(Ordering::Relaxed),
        );
        c(
            &mut out,
            "venue_bridge_refusals_total",
            "bridge effects refused",
            self.refusals.load(Ordering::Relaxed),
        );
        c(
            &mut out,
            "venue_bridge_malformed_total",
            "undecodable CoreWriter action streams",
            self.malformed.load(Ordering::Relaxed),
        );
        c(
            &mut out,
            "venue_bridge_trace_faults_total",
            "blocks whose callTracer failed",
            self.trace_faults.load(Ordering::Relaxed),
        );
        diorama_devnet::metrics::push_metric(
            &mut out,
            diorama_devnet::metrics::GAUGE,
            "venue_bridge_lag_blocks",
            "V head minus the bridge's processed cursor (growing = stuck)",
            self.lag_blocks.load(Ordering::Relaxed),
        );
        // One family, one HELP/TYPE, then the observed series.
        if self.actions.iter().any(|c| c.load(Ordering::Relaxed) > 0) {
            out.push_str("# HELP venue_bridge_actions_total decoded CoreWriter actions by id\n");
            out.push_str("# TYPE venue_bridge_actions_total counter\n");
        }
        for (id, count) in self.actions.iter().enumerate() {
            let v = count.load(Ordering::Relaxed);
            if v > 0 {
                out.push_str(&format!("venue_bridge_actions_total{{id=\"{id}\"}} {v}\n"));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DI-04: a V that stopped mining reads old, while the block lag stays 0.
    /// The 2026-11-25 stall: the newest block was stamped 13:50:42, and the
    /// heartbeat at 13:53:35 must say 173 s, not "caught up".
    #[test]
    fn a_stalled_head_reads_its_age_while_the_lag_stays_zero() {
        let metrics = BridgeMetrics::default();
        assert_eq!(metrics.head_age_s(1_000), None, "no block seen yet");
        let stamped = 1_795_614_642_000; // 13:50:42Z
        metrics.set_head_time_ms(stamped);
        metrics.set_lag_blocks(0);
        assert_eq!(metrics.head_age_s(stamped + 173_000), Some(173));
        assert_eq!(metrics.lag_blocks(), 0);
        assert_eq!(
            metrics.head_age_s(stamped - 500),
            Some(0),
            "a head ahead of the wall is fresh"
        );
    }
}
