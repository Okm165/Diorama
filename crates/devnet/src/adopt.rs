//! Adoption: a watched account the cursor's history does not cover.
//!
//! A mirror applies the source forward from its cursor and never revisits
//! `(pin, cursor]`. An account added to the watch scope of a running mirror
//! therefore holds two states at once: the fork pin's value for every key last
//! changed before the cursor it was added at, the source's for every key
//! changed since. Measured 2026-11-25 on chain 1, 1 h 48 min after the three
//! wstETH pools were added to a mirror 1,716 blocks past its pin: the
//! wstETH/USDC 0.05 % pool's `slot0` equalled the source's and its
//! `liquidity` did not (1.78099e14 on T, 2.09942e14 on the source at T's
//! applied block 26,494,348).
//!
//! The state file records the accounts the cursor's history covers. A watched
//! account outside that record is pending: its changes over `(pin, cursor]`
//! are folded block by block from the source's own change lists (the same
//! lists the applier reads), the applier meanwhile carries on, and when the
//! fold has reached the cursor the folded changes are the account's state at
//! the cursor — written once, under the same COW filter as every other source
//! write. Nothing is written before that, so a pending account never steps
//! back, and a key the applier wrote after the fold began holds the value the
//! fold ends with.
use crate::cow::{filter_bal, WatchSet};
use crate::shadow::Shadow;
use alloy_eips::eip7928::{AccountChanges, BlockAccessList};
use alloy_primitives::Address;
use diorama_anvil::Write;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// The watched accounts the cursor's history does not cover. No record is no
/// coverage: nothing proves any account was followed from the pin.
pub fn pending(watch: &HashSet<Address>, covered: Option<&BTreeSet<Address>>) -> BTreeSet<Address> {
    watch
        .iter()
        .filter(|address| covered.is_none_or(|covered| !covered.contains(*address)))
        .copied()
        .collect()
}

/// One adoption in flight: the pending accounts and their changes folded so
/// far. In memory only — a restart begins again at the pin, and loses nothing
/// because nothing was written.
pub struct Adoption {
    /// The accounts the record gains when the adoption lands.
    pending: BTreeSet<Address>,
    /// The pending accounts whose changes are folded: a fixture is devnet-owned
    /// whole (the COW filter drops every change of it), so its history is not
    /// kept.
    folded: BTreeSet<Address>,
    /// The first block folded (`pin + 1`).
    first: u64,
    /// The next source block to fold.
    next: u64,
    changes: BTreeMap<Address, AccountChanges>,
}

/// A landed adoption: what to write, and what the record gains.
pub struct Adopted {
    pub accounts: BTreeSet<Address>,
    pub writes: Vec<Write>,
    pub first: u64,
    pub last: u64,
}

impl Adoption {
    pub fn begin(pending: BTreeSet<Address>, fixtures: &BTreeSet<Address>, pin: u64) -> Self {
        let folded = pending.difference(fixtures).copied().collect();
        Self {
            pending,
            folded,
            first: pin + 1,
            next: pin + 1,
            changes: BTreeMap::new(),
        }
    }

    pub fn accounts(&self) -> &BTreeSet<Address> {
        &self.pending
    }

    pub fn first(&self) -> u64 {
        self.first
    }

    /// The next source block to fold. Past the cursor, the fold is the
    /// accounts' state at the cursor and the adoption can land.
    pub fn next(&self) -> u64 {
        self.next
    }

    /// Fold block [`Self::next`]'s changes: the pending accounts' are kept,
    /// the last change of a key wins.
    pub fn fold(&mut self, bal: BlockAccessList) {
        let kept = bal
            .into_iter()
            .filter(|account| self.folded.contains(&account.address))
            .collect();
        crate::bal::merge_into(&mut self.changes, kept);
        self.next += 1;
    }

    /// The accounts' state at the last folded block, as the writes the COW
    /// filter keeps: a key the devnet wrote stays the devnet's.
    pub fn finish(self, shadow: &Shadow) -> Adopted {
        let watch = WatchSet::new(self.folded.iter().copied().collect());
        let (kept, _) = filter_bal(&watch, shadow, self.changes.into_values().collect());
        Adopted {
            accounts: self.pending,
            writes: diorama_anvil::flatten_bal(&kept),
            first: self.first,
            last: self.next - 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip7928::{BlockAccessIndex, SlotChanges, StorageChange};
    use alloy_primitives::{address, U256};

    const POOL: Address = address!("00000000000000000000000000000000000000a1");
    const FEED: Address = address!("00000000000000000000000000000000000000b2");
    const TOKEN: Address = address!("00000000000000000000000000000000000000c3");

    fn slot(account: Address, slot: u64, value: u64) -> AccountChanges {
        AccountChanges::new(account).with_storage_change(
            SlotChanges::with_capacity(U256::from(slot), 1).with_change(StorageChange::new(
                BlockAccessIndex::new(1),
                U256::from(value),
            )),
        )
    }

    fn storage(address: Address, slot: u64, value: u64) -> Write {
        Write::Storage {
            address,
            slot: U256::from(slot),
            value: U256::from(value),
        }
    }

    /// No record is no coverage; a record covers exactly what it names, and
    /// an account that left the watch scope is not pending.
    #[test]
    fn an_account_outside_the_record_is_pending() {
        let watch: HashSet<Address> = [POOL, FEED].into_iter().collect();
        assert_eq!(pending(&watch, None), [POOL, FEED].into_iter().collect());
        let covered: BTreeSet<Address> = [FEED, TOKEN].into_iter().collect();
        assert_eq!(
            pending(&watch, Some(&covered)),
            [POOL].into_iter().collect()
        );
        let all: BTreeSet<Address> = [POOL, FEED].into_iter().collect();
        assert!(pending(&watch, Some(&all)).is_empty());
    }

    /// The defect this exists for. The pool is added to a mirror whose cursor
    /// is at pin + 3: its liquidity (slot 4) last changed at pin + 1 and its
    /// price (slot 0) at pin + 3. Applying forward from the cursor would never
    /// write slot 4. The adoption lands both, at their last values, and writes
    /// nothing of an account that is already covered.
    #[test]
    fn an_adopted_account_holds_every_change_since_the_pin() {
        let mut adoption = Adoption::begin([POOL].into_iter().collect(), &BTreeSet::new(), 100);
        assert_eq!(adoption.next(), 101);
        adoption.fold(vec![slot(POOL, 4, 7), slot(POOL, 0, 1), slot(FEED, 9, 1)]);
        adoption.fold(vec![slot(FEED, 9, 2)]);
        adoption.fold(vec![slot(POOL, 0, 3)]);
        assert_eq!(adoption.next(), 104);

        let adopted = adoption.finish(&Shadow::default());
        assert_eq!((adopted.first, adopted.last), (101, 103));
        assert_eq!(adopted.accounts, [POOL].into_iter().collect());
        assert_eq!(adopted.writes.len(), 2);
        assert!(adopted.writes.contains(&storage(POOL, 0, 3)));
        assert!(adopted.writes.contains(&storage(POOL, 4, 7)));
    }

    /// COW holds for an adoption as for any source write: a slot the devnet
    /// wrote stays the devnet's, and a fixture is neither folded nor written
    /// — but both accounts join the record, since nothing of theirs is owed.
    #[test]
    fn an_adoption_never_writes_a_devnet_owned_key() {
        let mut shadow = Shadow::default();
        shadow.set_fixtures([TOKEN].into_iter().collect());
        shadow.mark(&storage(POOL, 0, 99));
        let mut adoption =
            Adoption::begin([POOL, TOKEN].into_iter().collect(), &shadow.fixtures, 100);
        adoption.fold(vec![slot(POOL, 0, 1), slot(POOL, 4, 7), slot(TOKEN, 2, 5)]);

        let adopted = adoption.finish(&shadow);
        assert_eq!(adopted.writes, vec![storage(POOL, 4, 7)]);
        assert_eq!(adopted.accounts, [POOL, TOKEN].into_iter().collect());
    }
}
