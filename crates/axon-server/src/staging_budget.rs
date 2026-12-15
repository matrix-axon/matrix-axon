//! The staging area's byte budget (ADR 0143 section 6).
//!
//! `media.max_concurrent_uploads` bounds how many uploads are written at
//! once, not how many bytes staging keeps once they are written. This budget
//! counts every byte staging holds on disk, across accounts: an upload being
//! written holds a [`Reservation`], which becomes a tracked file when its row
//! commits, and a tracked file stays counted, claimed by a send or not, until
//! the file is deleted and [`StagingBudget::release`] runs.
//!
//! The accounting is in memory and starts out not ready: the staging service
//! rebuilds it from the durable rows ([`StagingBudget::rebuild`]) before it
//! grants the first reservation after boot. Like the rest of staging, it
//! assumes one Axon process per database.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use uuid::Uuid;

/// Why a reservation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetError {
    /// Granting it would take staging past its budget.
    Full,
    /// The accounting has not been rebuilt since boot.
    NotReady,
}

/// See the module docs.
pub(crate) struct StagingBudget {
    capacity: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    ready: bool,
    /// Bytes held by live [`Reservation`]s: uploads still being written or
    /// being cleaned up.
    reserved: u64,
    /// Committed staging files by upload id.
    files: HashMap<Uuid, TrackedFile>,
    /// The sum of `files`' bytes.
    file_bytes: u64,
}

struct TrackedFile {
    bytes: u64,
    path: PathBuf,
}

impl StagingBudget {
    pub(crate) fn new(capacity: u64) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            state: Mutex::new(State::default()),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // The state stays consistent under a panic: every update is a few
        // plain assignments that cannot panic halfway.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn capacity(&self) -> u64 {
        self.capacity
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.state().ready
    }

    /// Bytes counted now: reservations and tracked files.
    pub(crate) fn used(&self) -> u64 {
        let state = self.state();
        state.reserved.saturating_add(state.file_bytes)
    }

    /// Replace the tracked files with `files`, the rows staging holds, and
    /// open the budget. Live reservations keep counting. The rebuilt total
    /// may exceed the capacity, after an operator lowered it: reservations
    /// then fail until enough is released.
    pub(crate) fn rebuild(&self, files: impl IntoIterator<Item = (Uuid, u64, PathBuf)>) {
        let files: HashMap<Uuid, TrackedFile> = files
            .into_iter()
            .map(|(upload_id, bytes, path)| (upload_id, TrackedFile { bytes, path }))
            .collect();
        let file_bytes = files
            .values()
            .fold(0_u64, |total, file| total.saturating_add(file.bytes));
        let mut state = self.state();
        state.files = files;
        state.file_bytes = file_bytes;
        state.ready = true;
    }

    /// Reserve `bytes` for an upload about to be written. An upload of
    /// unknown length reserves nothing up front, so it is refused unless at
    /// least one more byte fits.
    pub(crate) fn try_reserve(self: &Arc<Self>, bytes: u64) -> Result<Reservation, BudgetError> {
        let mut state = self.state();
        Self::take(&mut state, self.capacity, bytes)?;
        Ok(Reservation {
            budget: Arc::clone(self),
            bytes,
        })
    }

    fn take(state: &mut State, capacity: u64, bytes: u64) -> Result<(), BudgetError> {
        if !state.ready {
            return Err(BudgetError::NotReady);
        }
        let used = state.reserved.saturating_add(state.file_bytes);
        match used.checked_add(bytes.max(1)) {
            Some(total) if total <= capacity => {
                state.reserved = state.reserved.saturating_add(bytes);
                Ok(())
            }
            _ => Err(BudgetError::Full),
        }
    }

    /// Stop counting `upload_id`'s file, once it is gone from disk. Returns
    /// the bytes released, or `None` for a file not tracked (already
    /// released, or never committed).
    pub(crate) fn release(&self, upload_id: Uuid) -> Option<u64> {
        let mut state = self.state();
        let file = state.files.remove(&upload_id)?;
        state.file_bytes = state.file_bytes.saturating_sub(file.bytes);
        Some(file.bytes)
    }

    /// The tracked files now, for checking them against the rows.
    pub(crate) fn tracked(&self) -> Vec<(Uuid, PathBuf)> {
        self.state()
            .files
            .iter()
            .map(|(upload_id, file)| (*upload_id, file.path.clone()))
            .collect()
    }
}

/// Bytes reserved for one upload being written. Dropped, it returns them,
/// so a writer drops it only once its temporary file is gone; committed, it
/// becomes a tracked file.
pub(crate) struct Reservation {
    budget: Arc<StagingBudget>,
    bytes: u64,
}

impl Reservation {
    /// The bytes reserved now.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Grow the reservation to at least `total` bytes.
    pub(crate) fn grow_to(&mut self, total: u64) -> Result<(), BudgetError> {
        let Some(more) = total.checked_sub(self.bytes).filter(|more| *more > 0) else {
            return Ok(());
        };
        let mut state = self.budget.state();
        StagingBudget::take(&mut state, self.budget.capacity, more)?;
        self.bytes = total;
        Ok(())
    }

    /// The upload's row committed: count its file, `bytes` long at `path`,
    /// in place of the reservation.
    pub(crate) fn commit(mut self, upload_id: Uuid, bytes: u64, path: PathBuf) {
        let mut state = self.budget.state();
        state.reserved = state.reserved.saturating_sub(self.bytes);
        self.bytes = 0;
        if let Some(previous) = state.files.insert(upload_id, TrackedFile { bytes, path }) {
            state.file_bytes = state.file_bytes.saturating_sub(previous.bytes);
        }
        state.file_bytes = state.file_bytes.saturating_add(bytes);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let mut state = self.budget.state();
            state.reserved = state.reserved.saturating_sub(self.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BudgetError, StagingBudget};
    use std::path::PathBuf;
    use uuid::Uuid;

    #[test]
    fn nothing_is_granted_before_the_rebuild() {
        let budget = StagingBudget::new(100);
        assert_eq!(budget.try_reserve(0).err(), Some(BudgetError::NotReady));
        budget.rebuild([]);
        assert!(budget.try_reserve(100).is_ok());
    }

    #[test]
    fn reservations_grow_commit_and_release() {
        let budget = StagingBudget::new(100);
        let old = Uuid::new_v4();
        budget.rebuild([(old, 30, PathBuf::from("old"))]);
        assert_eq!(budget.used(), 30);

        let mut first = budget.try_reserve(40).unwrap();
        assert_eq!(budget.used(), 70);
        assert_eq!(budget.try_reserve(31).err(), Some(BudgetError::Full));
        // Growing counts only the difference, and never shrinks.
        first.grow_to(60).unwrap();
        first.grow_to(10).unwrap();
        assert_eq!(budget.used(), 90);
        assert_eq!(first.grow_to(71).err(), Some(BudgetError::Full));
        assert_eq!(budget.used(), 90, "a refused growth takes nothing");

        // A commit counts the file's real length in place of the reservation.
        let id = Uuid::new_v4();
        first.commit(id, 55, PathBuf::from("new"));
        assert_eq!(budget.used(), 85);

        // A dropped reservation returns its bytes.
        let second = budget.try_reserve(15).unwrap();
        assert_eq!(budget.used(), 100);
        // With nothing left, even an upload of unknown length is refused.
        assert_eq!(budget.try_reserve(0).err(), Some(BudgetError::Full));
        drop(second);
        assert!(budget.try_reserve(0).is_ok());
        assert_eq!(budget.used(), 85);

        assert_eq!(budget.release(old), Some(30));
        assert_eq!(budget.release(old), None, "releasing twice is a no-op");
        assert_eq!(budget.used(), 55);
        assert_eq!(budget.tracked(), vec![(id, PathBuf::from("new"))]);
    }

    #[test]
    fn a_rebuild_keeps_live_reservations_and_may_start_over_capacity() {
        let budget = StagingBudget::new(100);
        budget.rebuild([]);
        let live = budget.try_reserve(20).unwrap();
        budget.rebuild([(Uuid::new_v4(), 150, PathBuf::from("big"))]);
        assert_eq!(budget.used(), 170);
        assert_eq!(budget.try_reserve(0).err(), Some(BudgetError::Full));
        drop(live);
        assert_eq!(budget.used(), 150);
    }

    #[test]
    fn overflow_is_refused_not_wrapped() {
        let budget = StagingBudget::new(u64::MAX);
        budget.rebuild([(Uuid::new_v4(), u64::MAX - 1, PathBuf::from("huge"))]);
        assert_eq!(budget.try_reserve(2).err(), Some(BudgetError::Full));
        let mut one = budget.try_reserve(1).unwrap();
        assert_eq!(one.grow_to(u64::MAX).err(), Some(BudgetError::Full));
    }
}
