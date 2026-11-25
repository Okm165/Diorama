//! The applier's adoption step: a watched account the cursor's history does
//! not cover is brought to the cursor before it counts as followed.
//!
//! The rule and its measured defect are `diorama_devnet::adopt`'s. This is
//! the applier's half: one source block folded per idle pass (the applier
//! keeps T at the follow head meanwhile — the fold reads the source, it
//! writes nothing), and one write of the folded state when the fold has
//! reached the cursor. The pass is the applier's own task, so no parent block
//! lands between the last fold and the write.
use crate::ctx::Ctx;
use crate::error::Result;
use alloy_primitives::Address;
use diorama_devnet::adopt::Adoption;
use diorama_devnet::bal::{Composer, Window};
use diorama_devnet::cow::{Scope, SkipSet, WatchSet};
use std::collections::BTreeSet;

/// An adoption and the scope its blocks are composed under (the pending
/// accounts: the trace rung plans its keys from it when a block carries no
/// native list).
pub(crate) struct InFlight {
    adoption: Adoption,
    scope: Scope,
}

/// What an idle pass did: `Worked` asks for the next pass at once.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    Idle,
    Worked,
}

fn watched(ctx: &Ctx) -> BTreeSet<Address> {
    ctx.mirror
        .scope()
        .watch()
        .accounts
        .iter()
        .copied()
        .collect()
}

/// The applier starts at the fork pin (a fresh or reset chain): every watched
/// account's history is about to be applied, so the record is the watch set.
pub(crate) fn cover_all(ctx: &Ctx) -> Result<()> {
    record(ctx, watched(ctx))
}

/// Write the record when it differs from what is stored.
fn record(ctx: &Ctx, covered: BTreeSet<Address>) -> Result<()> {
    if ctx.plane.state.covered()?.as_ref() != Some(&covered) {
        ctx.plane.state.set_covered(covered)?;
        ctx.plane.save_state()?;
    }
    Ok(())
}

/// One idle pass. Nothing pending: the record forgets an account that left
/// the watch scope (it would otherwise count as covered when it returns).
/// Pending: fold the next block, or land the adoption once the fold has
/// reached the cursor.
pub(crate) async fn step(ctx: &Ctx, in_flight: &mut Option<InFlight>) -> Result<Progress> {
    let watch = &ctx.mirror.scope().watch().accounts;
    let covered = ctx.plane.state.covered()?;
    let pending = diorama_devnet::adopt::pending(watch, covered.as_ref());
    if pending.is_empty() {
        *in_flight = None;
        if let Some(covered) = covered {
            record(ctx, covered.intersection(&watched(ctx)).copied().collect())?;
        }
        return Ok(Progress::Idle);
    }
    // Nothing is applied yet, or T is not a fork: the applier's own start
    // decides (a start at the pin covers every account).
    let (Some(cursor), Some(pin)) = (
        ctx.plane.state.cursor()?,
        ctx.target_rpc.fork_block().await?,
    ) else {
        *in_flight = None;
        return Ok(Progress::Idle);
    };
    let flight = match in_flight {
        Some(flight) => flight,
        None => in_flight.insert(begin(ctx, pending, pin, cursor.block)?),
    };
    if flight.adoption.next() <= cursor.block {
        fold(ctx, flight).await?;
        return Ok(Progress::Worked);
    }
    if let Some(flight) = in_flight.take() {
        land(ctx, flight.adoption).await?;
    }
    Ok(Progress::Worked)
}

fn begin(ctx: &Ctx, pending: BTreeSet<Address>, pin: u64, cursor: u64) -> Result<InFlight> {
    let fixtures = ctx.plane.shadow.lock()?.fixtures.clone();
    tracing::info!(
        accounts = pending.len(),
        from = pin + 1,
        cursor,
        "watched accounts the cursor's history does not cover: folding their source changes since the pin"
    );
    let scope = Scope::new(WatchSet::new(pending.iter().copied().collect()), Vec::new());
    Ok(InFlight {
        adoption: Adoption::begin(pending, &fixtures, pin),
        scope,
    })
}

async fn fold(ctx: &Ctx, flight: &mut InFlight) -> Result<()> {
    let n = flight.adoption.next();
    let (window, _) = Composer {
        source: ctx.mirror.follow_source().as_ref(),
        target: ctx.target.as_ref(),
        scope: &flight.scope,
    }
    .compose(&SkipSet::default(), Window::single(n))
    .await?;
    flight.adoption.fold(window.bal);
    Ok(())
}

/// The fold has reached the cursor: mark the devnet's own blocks first (a
/// devnet write mined since the last scan must not be overwritten — the same
/// order the applier keeps), write the kept changes, extend the record. A
/// fault leaves the record as it was, and the next idle pass begins again.
async fn land(ctx: &Ctx, adoption: Adoption) -> Result<()> {
    crate::apply::prepend::mark_own_writes(ctx).await?;
    let adopted = {
        let shadow = ctx.plane.shadow.lock()?;
        adoption.finish(&shadow)
    };
    let applied = diorama_anvil::apply_writes(
        &ctx.target_rpc,
        &adopted.writes,
        ctx.engine.loops.chunk_size,
    )
    .await?;
    let mut covered = ctx.plane.state.covered()?.unwrap_or_default();
    covered.extend(adopted.accounts.iter().copied());
    record(ctx, covered)?;
    tracing::info!(
        accounts = adopted.accounts.len(),
        from = adopted.first,
        to = adopted.last,
        applied,
        "watched accounts adopted: their source changes since the pin are on T"
    );
    Ok(())
}
