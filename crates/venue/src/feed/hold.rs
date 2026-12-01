//! A held price's provenance: which scenario holds a coin's mark and oracle,
//! how the hold is served, which planes follow it, and the journal of every
//! hold and release.
//!
//! Two questions a held price answers, separately:
//!
//! - **posture** — is the hold served `controlOwned`? The default
//!   ([`Posture::Owned`]) is: the consumer refuses the mark as a risk input,
//!   on purpose. [`Posture::Market`] (the controlled-test posture,
//!   `make price … MODE=market`) serves the same mark, oracle and book with
//!   no ownership bit, so the consumer reads it as an ordinary market. It is
//!   still a scenario: the hold, its reason and its journal entries are kept
//!   here and served on `GET /control/scenarios`, so evidence can always tell
//!   a scenario from organic data, even though the market data cannot.
//! - **scope** — which of the harness's planes follow the held price?
//!   [`Scope::Asset`] (`make price`, `crash`, `rally`): the chain-999 pool's
//!   arbitrageur and the print loop follow it. [`Scope::Perp`]
//!   (`make basis`): only the venue's perp is moved; the pool and the chain
//!   print stay on the live market, which is what makes a basis move.
//!
//! A price with no [`Hold`] entry is owned and asset-wide: the state files
//! written before postures existed keep their meaning.
//!
//! The journal is append-only and bounded ([`JOURNAL_LEN`]); it survives a
//! hand-back and a `/control/reset` (a reset is itself an entry) and is
//! cleared only with the simulator's state at a new epoch.
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// How a held price is served.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Posture {
    /// Served `controlOwned`: the consumer refuses it as a risk input.
    #[default]
    Owned,
    /// Served without `controlOwned`: the consumer reads it as a market. The
    /// hold is a scenario all the same (journaled, attested, reset).
    Market,
}

impl Posture {
    /// The name the control API and the scripts use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Market => "market",
        }
    }
}

/// Which planes follow a held price.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// The asset on every plane: the arbitrageur holds the pool to the held
    /// price and the print loop steps the chain print toward it.
    #[default]
    Asset,
    /// The venue's perp alone: the pool and the chain print follow the live
    /// market underneath (the basis move).
    Perp,
}

impl Scope {
    /// The name the control API and the scripts use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asset => "asset",
            Self::Perp => "perp",
        }
    }
}

/// One held price's provenance (persisted beside the price in `feed.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub posture: Posture,
    pub scope: Scope,
    /// When the hold was (last) written, epoch milliseconds.
    pub since_ms: u64,
    /// Who asked: the scenario verb's own command line, or the control route.
    pub reason: String,
    /// Whether the coin's scripted book is the move's own (shifted with the
    /// price). A book scripted by `/control/set_book` is a control write and is
    /// served `controlOwned` whatever the price's posture.
    #[serde(default)]
    pub book: bool,
}

impl Hold {
    /// An owned, asset-wide hold (the percentage verbs and the tests).
    #[must_use]
    pub fn owned(reason: impl Into<String>) -> Self {
        Self {
            posture: Posture::Owned,
            scope: Scope::Asset,
            since_ms: crate::now_ms(),
            reason: reason.into(),
            book: false,
        }
    }
}

/// What a journal entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// A price was held (or a held price moved to a new number).
    Hold,
    /// A held price was handed back to the live market.
    Release,
    /// `/control/reset`: every override dropped at once.
    Reset,
}

/// One control write on a coin's price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub at_ms: u64,
    /// The coin; `*` for a reset.
    pub coin: String,
    pub action: Action,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posture: Option<Posture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl JournalEntry {
    pub(crate) fn hold(coin: &str, mark: Decimal, hold: &Hold) -> Self {
        Self {
            at_ms: crate::now_ms(),
            coin: coin.to_string(),
            action: Action::Hold,
            posture: Some(hold.posture),
            scope: Some(hold.scope),
            mark: Some(mark),
            reason: Some(hold.reason.clone()),
        }
    }

    pub(crate) fn release(coin: &str, hold: Option<&Hold>) -> Self {
        let hold = hold.cloned().unwrap_or_else(|| Hold::owned(""));
        Self {
            at_ms: crate::now_ms(),
            coin: coin.to_string(),
            action: Action::Release,
            posture: Some(hold.posture),
            scope: Some(hold.scope),
            mark: None,
            reason: None,
        }
    }

    pub(crate) fn reset() -> Self {
        Self {
            at_ms: crate::now_ms(),
            coin: "*".to_string(),
            action: Action::Reset,
            posture: None,
            scope: None,
            mark: None,
            reason: None,
        }
    }
}

/// The journal's bound: the newest entries are kept. A scenario run writes a
/// handful (one per step and one per release), so this covers days of drills.
pub const JOURNAL_LEN: usize = 512;
