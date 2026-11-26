//! State shared across tasks, with a named poison policy.
//!
//! `std::sync::Mutex` poisoning is a corruption signal: a panic inside a
//! critical section may have left the value mid-update. The devnet registries
//! are the mirror's memory of what it owns, so neither silent recovery nor a
//! per-call panic is acceptable (boundary-discipline: corrupt is named where
//! it is detected): every lock returns [`Error::Poisoned`] and the caller
//! decides — the engine's loops propagate it (the mirror halts loudly);
//! read-only admin handlers answer 503.
use crate::error::{Error, Result};
use std::sync::{Arc, Mutex, MutexGuard};

pub struct Shared<T> {
    what: &'static str,
    value: Arc<Mutex<T>>,
    /// The turn of whoever is writing the value to disk ([`Self::save_with`]).
    /// It guards no data, so its poisoning carries no corruption.
    saving: Arc<Mutex<()>>,
}

impl<T> Clone for Shared<T> {
    /// A clone shares the protected value (the `Arc`), not a copy of it: the
    /// reset detectors hold the same state file the plane writes.
    fn clone(&self) -> Self {
        Self {
            what: self.what,
            value: Arc::clone(&self.value),
            saving: Arc::clone(&self.saving),
        }
    }
}

impl<T> Shared<T> {
    /// `what` names the protected value in every poisoning fault it raises.
    pub fn new(what: &'static str, value: T) -> Self {
        Self {
            what,
            value: Arc::new(Mutex::new(value)),
            saving: Arc::new(Mutex::new(())),
        }
    }

    /// Lock; poisoning is a typed fault, not a panic.
    pub fn lock(&self) -> Result<MutexGuard<'_, T>> {
        self.value
            .lock()
            .map_err(|_| Error::Poisoned { what: self.what })
    }

    /// Save the value: `snapshot` reads it under the lock, `write` puts the
    /// snapshot on disk after the lock is released.
    ///
    /// A write waits on the disk (seconds on a busy node), and the value's
    /// lock is taken by request handlers (`/status` reads the cursor and the
    /// shadow registry). Writing under it parked each such handler's worker
    /// thread for the length of the disk wait. Savers take turns instead: the
    /// snapshot and its write are one turn, so an older snapshot can never be
    /// renamed over a newer one, and only another saver waits for the disk.
    /// The whole turn runs off the runtime's workers, because waiting for the
    /// turn is waiting for another saver's disk write.
    pub fn save_with<S>(
        &self,
        snapshot: impl FnOnce(&T) -> Result<S>,
        write: impl FnOnce(S) -> Result<()>,
    ) -> Result<()> {
        diorama_config::boot::off_worker(|| {
            let _turn = self
                .saving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let snapshot = snapshot(&*self.lock()?)?;
            write(snapshot)
        })
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("what", &self.what)
            .field("value", &self.value)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_lock_is_a_typed_fault_not_a_panic() {
        let shared = Shared::new("test registry", 1u32);
        // Poison it: panic while holding the guard.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = shared.lock().unwrap();
            panic!("mid-update");
        }));
        assert!(poisoned.is_err());
        // The next lock is a named error, and the process is still alive.
        let err = shared.lock().unwrap_err();
        assert!(matches!(
            err,
            Error::Poisoned {
                what: "test registry"
            }
        ));
        assert!(err.to_string().contains("test registry"), "{err}");
    }

    /// While one saver's write is on the disk, the value is not locked (a
    /// reader and a writer both get it at once), and a second saver has not
    /// taken its snapshot: it takes it after the first write, so it writes the
    /// newer value last.
    #[test]
    fn a_save_writes_outside_the_lock_and_savers_take_turns() {
        use std::sync::mpsc;
        let shared = Shared::new("test registry", 1u32);
        let written = Arc::new(Mutex::new(Vec::<u32>::new()));
        let (in_write, first_is_writing) = mpsc::channel::<()>();
        let (release, may_finish) = mpsc::channel::<()>();

        let (shared, written) = (&shared, &written);
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                shared.save_with(
                    |value| Ok(*value),
                    |snapshot| {
                        in_write.send(()).unwrap();
                        may_finish.recv().unwrap();
                        written.lock().unwrap().push(snapshot);
                        Ok(())
                    },
                )
            });
            first_is_writing.recv().unwrap();

            // The first write is "on the disk". The value is free.
            *shared.lock().unwrap() = 2;

            let (snapshotted, second_snapshotted) = mpsc::channel::<u32>();
            let second = scope.spawn(move || {
                shared.save_with(
                    |value| {
                        snapshotted.send(*value).unwrap();
                        Ok(*value)
                    },
                    |snapshot| {
                        written.lock().unwrap().push(snapshot);
                        Ok(())
                    },
                )
            });
            // The second saver waits for its turn: no snapshot while the first
            // write is in flight. (A snapshot here would be the bug: it could
            // then be renamed under the first one.)
            assert!(second_snapshotted
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err());
            *shared.lock().unwrap() = 3;

            release.send(()).unwrap();
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
            assert_eq!(second_snapshotted.recv().unwrap(), 3);
        });
        // The first wrote what it read; the second read after the first's
        // write and after both updates, and wrote last.
        assert_eq!(*written.lock().unwrap(), vec![1, 3]);
    }

    /// A snapshot that fails writes nothing and frees the turn.
    #[test]
    fn a_failed_snapshot_writes_nothing_and_frees_the_turn() {
        let shared = Shared::new("test registry", 1u32);
        let err = shared
            .save_with(
                |_| Err::<u32, _>(Error::Poisoned { what: "snapshot" }),
                |_| panic!("no snapshot, no write"),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Poisoned { what: "snapshot" }));
        let mut wrote = None;
        shared
            .save_with(
                |value| Ok(*value),
                |snapshot| {
                    wrote = Some(snapshot);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(wrote, Some(1));
    }
}
