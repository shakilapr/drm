//! Wire-layout consumer records in an attached segment
//! ([consumer-registration.md](../../../docs/algorithms/runtime/consumer-registration.md),
//! [attached-data-path.md](../../../docs/algorithms/runtime/attached-data-path.md)).
//!
//! `CONSUMER_RECORD_SIZE` (40 bytes) is the on-segment layout: state, generation,
//! owner pid, pad, owner start, hazard word, acknowledgement floor. The mapped
//! record is `#[repr(C)]` with compile-time size/offset asserts so a second
//! process can claim, borrow, and acknowledge without process-local state.
//!
//! REQ: REQ-CORE-006, REQ-CORE-007, REQ-CORE-008, REQ-CORE-009, REQ-CORE-103.

use std::mem::{offset_of, size_of};
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::channel::ccb::ChannelControlBlock;
use crate::channel::registration::RegistrationState;
use crate::hazard::{AcquireErr, Borrow, HAZARD_NONE, HazardWord, pack};
use crate::ring::HistoryRing;
use crate::shm::{LockBackend, LockHandle, ProcessIdentity};
use drm_types::Status;

/// Wire size of one consumer record (`consumer-registration.md`).
/// REQ: REQ-CORE-009.
pub const MAPPED_CONSUMER_RECORD_SIZE: usize = 40;

/// On-segment consumer record (40 bytes, naturally aligned).
/// REQ: REQ-CORE-009.
#[repr(C)]
pub struct MappedConsumerRec {
    /// Registration state (`RegistrationState` raw value).
    pub state: AtomicU32,
    /// Registration generation (bumped on reuse; stale words match nothing).
    pub generation: AtomicU32,
    /// Owner pid snapshot (diagnostic only).
    pub owner_pid: AtomicI32,
    /// Padding to keep `owner_start` 8-aligned.
    pub pad0: AtomicU32,
    /// Owner start-ticks snapshot (diagnostic only).
    pub owner_start: AtomicU64,
    /// Hazard word `{generation, slot | NONE}`.
    pub hazard: HazardWord,
    /// First sequence still needed by a required-sequential consumer.
    pub ack_seq: AtomicU64,
}

const _: () = assert!(size_of::<MappedConsumerRec>() == MAPPED_CONSUMER_RECORD_SIZE);
const _: () = assert!(offset_of!(MappedConsumerRec, generation) == 4);
const _: () = assert!(offset_of!(MappedConsumerRec, owner_pid) == 8);
const _: () = assert!(offset_of!(MappedConsumerRec, owner_start) == 16);
const _: () = assert!(offset_of!(MappedConsumerRec, hazard) == 24);
const _: () = assert!(offset_of!(MappedConsumerRec, ack_seq) == 32);

impl MappedConsumerRec {
    /// Decodes the registration state word.
    /// REQ: REQ-CORE-007.
    ///
    /// # Errors
    /// [`Status::InvalidData`] for an unknown state word.
    pub fn state(&self) -> Result<RegistrationState, Status> {
        RegistrationState::from_raw(self.state.load(Ordering::Acquire))
    }

    /// Publishes a registration state.
    /// REQ: REQ-CORE-007.
    pub fn set_state(&self, state: RegistrationState) {
        self.state.store(state as u32, Ordering::Release);
    }

    /// Current registration generation.
    /// REQ: REQ-CORE-007.
    #[must_use]
    pub fn generation_word(&self) -> u32 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Publishes the next registration generation.
    /// REQ: REQ-CORE-007.
    pub fn set_generation(&self, generation: u32) {
        self.generation.store(generation, Ordering::Relaxed);
    }

    /// Hazard word verbatim.
    /// REQ: REQ-CORE-005.
    #[must_use]
    pub fn hazard_word(&self) -> u64 {
        self.hazard.raw()
    }

    /// Stores a hazard word verbatim.
    /// REQ: REQ-CORE-007.
    pub fn set_hazard_word(&self, word: u64) {
        self.hazard.store_raw(word);
    }

    /// Persisted acknowledgement floor (first sequence still needed).
    /// REQ: REQ-CORE-005.
    #[must_use]
    pub fn ack_floor(&self) -> u64 {
        self.ack_seq.load(Ordering::Acquire)
    }

    /// Raises the acknowledgement floor monotonically.
    /// REQ: REQ-CORE-005.
    pub fn raise_ack_floor(&self, floor: u64) {
        self.ack_seq.fetch_max(floor, Ordering::Release);
    }

    /// Acknowledges one completed sequence (`seq + 1`).
    /// REQ: REQ-CORE-001.
    ///
    /// # Errors
    /// [`Status::SequenceExhausted`] at `u64::MAX`.
    pub fn ack_completed(&self, seq: u64) -> Result<(), Status> {
        let next = seq.checked_add(1).ok_or(Status::SequenceExhausted)?;
        self.ack_seq.fetch_max(next, Ordering::Release);
        Ok(())
    }

    /// REQ: REQ-CORE-040 — publish may retire `retire_seq` iff strictly past it.
    #[must_use]
    pub fn may_retire(&self, retire_seq: u64) -> bool {
        self.ack_floor() > retire_seq
    }

    /// Diagnostic identity snapshot.
    /// REQ: REQ-CORE-008.
    #[must_use]
    pub fn identity(&self) -> ProcessIdentity {
        ProcessIdentity {
            pid: self.owner_pid.load(Ordering::Relaxed),
            start_ticks: self.owner_start.load(Ordering::Relaxed),
        }
    }

    /// Publishes the owner identity snapshot.
    /// REQ: REQ-CORE-008.
    pub fn set_identity(&self, me: ProcessIdentity) {
        self.owner_pid.store(me.pid, Ordering::Relaxed);
        self.owner_start.store(me.start_ticks, Ordering::Relaxed);
    }
}

/// A held mapped-record claim: generation, persisted acknowledgement floor, and
/// the OS lock that proves exclusive ownership.
/// REQ: REQ-CORE-006.
#[derive(Debug)]
pub struct MappedClaim {
    /// Generation assigned to this claim.
    pub generation: u32,
    /// First sequence this consumer still needs.
    pub next_needed: u64,
    /// OS registration lock; dropping releases authority.
    pub lock: LockHandle,
}

/// Claims a mapped consumer record (`claim` in consumer-registration.md).
/// REQ: REQ-CORE-006, REQ-CORE-007, REQ-CORE-008.
///
/// # Errors
/// [`Status::Busy`] when a live owner holds the lock; [`Status::GenerationExhausted`].
pub fn claim<L: LockBackend>(
    locks: &L,
    rec: &MappedConsumerRec,
    path: &Path,
    me: ProcessIdentity,
    floor: u64,
) -> Result<MappedClaim, Status> {
    let lock = locks.try_exclusive(path).map_err(|_| Status::Busy)?;
    rec.set_hazard_word(pack(0, HAZARD_NONE));
    rec.set_state(RegistrationState::Claiming);
    let Some(generation) = rec.generation_word().checked_add(1).filter(|g| *g != 0) else {
        rec.set_state(RegistrationState::Vacant);
        return Err(Status::GenerationExhausted);
    };
    rec.set_identity(me);
    rec.set_generation(generation);
    rec.set_hazard_word(pack(generation, HAZARD_NONE));
    rec.raise_ack_floor(floor);
    let next_needed = rec.ack_floor();
    rec.set_state(RegistrationState::Active);
    Ok(MappedClaim {
        generation,
        next_needed,
        lock,
    })
}

/// Clean close of a mapped record (`close` in consumer-registration.md).
/// REQ: REQ-CORE-005.
///
/// # Errors
/// [`Status::Busy`] while a borrow is outstanding; [`Status::InvalidData`] when
/// the record is not in a closable state.
pub fn close(rec: &MappedConsumerRec, generation: u32) -> Result<(), Status> {
    match rec.state()? {
        RegistrationState::Active => rec.set_state(RegistrationState::Closing),
        RegistrationState::Closing => {}
        RegistrationState::Vacant | RegistrationState::Claiming => {
            return Err(Status::InvalidData);
        }
    }
    if rec.hazard_word() != pack(generation, HAZARD_NONE) {
        return Err(Status::Busy);
    }
    rec.set_state(RegistrationState::Vacant);
    Ok(())
}

/// Best-effort cleanup on drop without an explicit close: vacate only when no
/// borrow is outstanding; an outstanding borrow leaves `Closing` for takeover.
/// REQ: REQ-CORE-005, REQ-CORE-006.
pub fn abandon(rec: &MappedConsumerRec, generation: u32) {
    if matches!(
        rec.state(),
        Ok(RegistrationState::Active | RegistrationState::Closing)
    ) && rec.hazard_word() == pack(generation, HAZARD_NONE)
    {
        rec.set_state(RegistrationState::Vacant);
    }
}

/// Acquisition against a mapped consumer record (hazard protocol steps 1-6).
/// REQ: REQ-CORE-030, REQ-CORE-103.
///
/// # Errors
/// [`AcquireErr`] per the hazard protocol race matrix.
pub fn acquire_mapped(
    ring: &HistoryRing,
    ccb: &ChannelControlBlock,
    target_seq: u64,
    rec: &MappedConsumerRec,
) -> Result<Borrow, AcquireErr> {
    let my_generation = rec.generation.load(Ordering::Acquire);
    let empty = pack(my_generation, HAZARD_NONE);
    let e1 = ring
        .lookup_sc(ccb, target_seq)
        .map_err(AcquireErr::Lookup)?;
    if !rec
        .hazard
        .compare_exchange(empty, pack(my_generation, e1.slot))
    {
        return Err(AcquireErr::Status(Status::Busy));
    }
    let installed = pack(my_generation, e1.slot);
    let e2 = match ring.lookup_sc(ccb, target_seq) {
        Ok(entry) => entry,
        Err(err) => {
            rec.hazard.compare_exchange(installed, empty);
            return Err(AcquireErr::Lookup(err));
        }
    };
    if e1 != e2 {
        rec.hazard.compare_exchange(installed, empty);
        return Err(AcquireErr::Retry);
    }
    let valid = rec.state().is_ok_and(|s| s == RegistrationState::Active)
        && rec.generation.load(Ordering::Acquire) == my_generation;
    if !valid {
        rec.hazard.compare_exchange(installed, empty);
        return Err(AcquireErr::Status(Status::Busy));
    }
    Ok(Borrow::install(e2, &rec.hazard, installed))
}
