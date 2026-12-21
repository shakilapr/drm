//! Attached-channel safety: mapped consumer records, hazard-protected borrows,
//! release, required-acknowledgement floors, and reject gating.
//! REQ: REQ-CORE-103, REQ-CORE-006, REQ-CORE-005, REQ-CORE-040, REQ-CORE-001.

#![allow(clippy::drop_non_drop)]

use std::time::Duration;

use drm_core::channel::ReaderState;
use drm_core::channel::attached::{AttachedChannel, BorrowOutcome};
use drm_core::channel::ccb::Expectation;
use drm_core::channel::lifecycle::{LayoutSpec, consumer_open_registered, publisher_open};
use drm_core::shm::current_identity;
use drm_core::shm::{FlockBackend, LockPaths, PosixShm, SegmentName, ShmBackend, ShmError};
use drm_types::Status;

#[derive(Debug)]
struct TestErr(String);

impl std::fmt::Display for TestErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TestErr {}

impl From<Status> for TestErr {
    fn from(s: Status) -> Self {
        Self(format!("{s:?}"))
    }
}

impl From<String> for TestErr {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for TestErr {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<ShmError> for TestErr {
    fn from(e: ShmError) -> Self {
        Self(format!("{e:?}"))
    }
}

impl From<std::io::Error> for TestErr {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

const TOPIC: &str = "drm/attached/safety";
const HANDLE: u32 = 91;
const SAMPLE_MAX: u64 = 32;
const DEPTH: u64 = 4;
const POOL: u64 = 8;
const SLOT_ALIGN: u64 = 8;

fn expect(consumer_count: u32, required_count: u32, overflow_policy: u8) -> Expectation {
    Expectation {
        schema_hash: [3; 16],
        layout_hash: [5; 16],
        topic_handle: HANDLE,
        topic_name: TOPIC.to_string(),
        payload_capacity: SAMPLE_MAX,
        history_depth: DEPTH,
        pool_size: POOL,
        overflow_policy,
        consumer_count,
        required_count,
        diagnostic_count: 0,
    }
}

fn spec() -> LayoutSpec {
    LayoutSpec {
        flags: 0,
        slot_align: SLOT_ALIGN,
    }
}

fn payload_for(n: u64) -> Vec<u8> {
    let mut buf = vec![0xA5_u8; usize::try_from(SAMPLE_MAX).unwrap_or(0)];
    if let Some(head) = buf.get_mut(..8) {
        head.copy_from_slice(&n.to_le_bytes());
    }
    buf
}

fn seq_of(buf: &[u8]) -> u64 {
    let mut head = [0_u8; 8];
    head.copy_from_slice(&buf[..8]);
    u64::from_le_bytes(head)
}

/// REQ: REQ-CORE-103, REQ-CORE-005, REQ-CORE-006 — a claimed attached consumer
/// borrows with a hazard word; a borrowed slot is never overwritten; release
/// clears the hazard; close is refused while a borrow is outstanding.
#[test]
#[allow(clippy::too_many_lines)]
fn attached_borrow_hazard_and_claim_lifecycle() -> Result<(), TestErr> {
    let lock_dir = format!("target/attached-safety-locks-{}", std::process::id());
    std::fs::create_dir_all(&lock_dir)?;
    let locks = LockPaths::new(&lock_dir);
    let name = format!("/drm.attached.safety.borrow.{}", std::process::id());
    let segment = SegmentName::new(&name)?;
    let _ = PosixShm.unlink(&segment);
    let expected = expect(2, 0, 0);
    let publisher = publisher_open(
        &PosixShm,
        &FlockBackend,
        &locks.publisher(HANDLE),
        &segment,
        TOPIC.as_bytes(),
        &expected,
        &spec(),
    )
    .map_err(|e| format!("publisher_open: {e:?}"))?;
    let publisher_channel = AttachedChannel::new(publisher.mapping(), &publisher.view, SLOT_ALIGN)
        .map_err(|e| format!("publisher view: {e:?}"))?;

    let mut consumer = consumer_open_registered(
        &PosixShm,
        &FlockBackend,
        &locks.consumer(HANDLE, 0),
        &segment,
        &expected,
        &spec(),
        Some(Duration::from_secs(5)),
        0,
        current_identity(),
    )
    .map_err(|e| format!("consumer_open_registered: {e:?}"))?;
    assert_eq!(consumer.claim().map(|c| c.generation), Some(1));
    assert_eq!(consumer.claim().map(|c| c.next_needed), Some(0));
    let consumer_channel = AttachedChannel::new(consumer.mapping(), &consumer.view, SLOT_ALIGN)
        .map_err(|e| format!("consumer view: {e:?}"))?;

    // Publish seq 0 and borrow it zero-copy.
    publisher_channel.publish(&payload_for(0))?;
    let mut state: ReaderState = consumer_channel.reader();
    let (mut borrow, borrowed_slot) = {
        let record = consumer.record(0).ok_or("record 0 missing")?;
        let borrow = consumer_channel
            .borrow_latest(record, &mut state)?
            .ok_or("no sample to borrow")?;
        let slot = record.hazard.load(std::sync::atomic::Ordering::SeqCst).1;
        (borrow, slot)
    };
    assert_eq!(borrow.sequence, 0);
    assert_eq!(seq_of(borrow.data), 0);
    let borrowed_ptr = borrow.data.as_ptr();
    assert_ne!(borrowed_slot, u32::MAX);

    // A second borrow on the same record is refused (single outstanding).
    {
        let record = consumer.record(0).ok_or("record 0 missing")?;
        assert_eq!(
            consumer_channel
                .borrow_latest(record, &mut state)
                .map(|_| ()),
            Err(Status::Busy)
        );
    }

    // Publishing past the pool must never reuse the borrowed slot.
    for n in 1..=50u64 {
        publisher_channel.publish(&payload_for(n))?;
    }
    assert_eq!(seq_of(borrow.data), 0, "borrowed slot was overwritten");
    assert_eq!(borrow.data.as_ptr(), borrowed_ptr);
    // The hazard word still names the borrowed slot and current generation.
    {
        let record = consumer.record(0).ok_or("record 0 missing")?;
        assert_eq!(
            record.hazard.load(std::sync::atomic::Ordering::SeqCst).1,
            borrowed_slot
        );
    }

    // Release clears the exact hazard word and allows a fresh borrow.
    borrow.release();
    drop(borrow);
    {
        let record = consumer.record(0).ok_or("record 0 missing")?;
        let after = record.hazard.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(after.1, u32::MAX, "hazard released");
        let borrow2 = consumer_channel
            .borrow_latest(record, &mut state)?
            .ok_or("no sample after release")?;
        assert_eq!(borrow2.sequence, 50);
        assert_eq!(seq_of(borrow2.data), 50);
    }
    drop(consumer_channel);

    // Close is refused while a hazard word still names a slot (simulated live
    // borrow at the record level), and succeeds once the word is empty.
    {
        let record = consumer.record(0).ok_or("record 0 missing")?;
        let generation = consumer.claim().map_or(0, |c| c.generation);
        record.set_hazard_word(drm_core::hazard::pack(generation, 0));
    }
    assert_eq!(consumer.close_claim(), Err(Status::Busy));
    {
        let record = consumer.record(0).ok_or("record 0 missing")?;
        let generation = consumer.claim().map_or(0, |c| c.generation);
        record.set_hazard_word(drm_core::hazard::pack(
            generation,
            drm_core::hazard::HAZARD_NONE,
        ));
    }

    // Clean close succeeds and a new consumer claims record 0 at generation 2.
    consumer.close_claim()?;
    assert_eq!(
        consumer.record(0).and_then(|r| r.state().ok()),
        Some(drm_core::channel::registration::RegistrationState::Vacant)
    );
    let consumer2 = consumer_open_registered(
        &PosixShm,
        &FlockBackend,
        &locks.consumer(HANDLE, 0),
        &segment,
        &expected,
        &spec(),
        Some(Duration::from_secs(5)),
        0,
        current_identity(),
    )
    .map_err(|e| format!("second consumer_open_registered: {e:?}"))?;
    assert_eq!(consumer2.claim().map(|c| c.generation), Some(2));

    drop(consumer2);
    drop(consumer);
    drop(publisher);
    let _ = PosixShm.unlink(&segment);
    Ok(())
}

/// REQ: REQ-CORE-040, REQ-CORE-001, REQ-CORE-103 — `reject` retirement is gated
/// by the mapped required record's acknowledgement floor; a borrow acknowledges
/// on release.
#[test]
#[allow(clippy::too_many_lines)]
fn attached_required_ack_gates_reject_publish() -> Result<(), TestErr> {
    let lock_dir = format!("target/attached-safety-ack-{}", std::process::id());
    std::fs::create_dir_all(&lock_dir)?;
    let locks = LockPaths::new(&lock_dir);
    let name = format!("/drm.attached.safety.ack.{}", std::process::id());
    let segment = SegmentName::new(&name)?;
    let _ = PosixShm.unlink(&segment);
    let expected = expect(1, 1, 1);
    let publisher = publisher_open(
        &PosixShm,
        &FlockBackend,
        &locks.publisher(HANDLE),
        &segment,
        TOPIC.as_bytes(),
        &expected,
        &spec(),
    )
    .map_err(|e| format!("publisher_open: {e:?}"))?;
    let publisher_channel = AttachedChannel::new(publisher.mapping(), &publisher.view, SLOT_ALIGN)
        .map_err(|e| format!("publisher view: {e:?}"))?;

    // Fill the retained window (4 samples).
    for n in 0..DEPTH {
        publisher_channel.publish(&payload_for(n))?;
    }
    // The fifth publish would retire sequence 0; no required consumer has
    // acknowledged it yet ⇒ QueueFull.
    assert_eq!(
        publisher_channel.publish(&payload_for(DEPTH)),
        Err(Status::QueueFull)
    );

    let consumer = consumer_open_registered(
        &PosixShm,
        &FlockBackend,
        &locks.consumer(HANDLE, 0),
        &segment,
        &expected,
        &spec(),
        Some(Duration::from_secs(5)),
        0,
        current_identity(),
    )
    .map_err(|e| format!("consumer_open_registered: {e:?}"))?;
    let record = consumer.record(0).ok_or("record 0 missing")?;
    let consumer_channel = AttachedChannel::new(consumer.mapping(), &consumer.view, SLOT_ALIGN)
        .map_err(|e| format!("consumer view: {e:?}"))?;
    assert_eq!(record.ack_floor(), 0, "fresh required consumer starts at 0");

    // Copy-form sequential read acknowledges sequence 0.
    let mut state: ReaderState = consumer_channel.reader();
    let mut buf = vec![0_u8; usize::try_from(SAMPLE_MAX).unwrap_or(0)];
    assert_eq!(
        consumer_channel.read_next_acked(&mut state, Some(0), &mut buf)?,
        drm_core::channel::ReadOutcome::Sample
    );
    assert_eq!(seq_of(&buf), 0);
    assert_eq!(record.ack_floor(), 1);
    // Publishing now retires 0 successfully; the next retirement (1) is gated.
    publisher_channel.publish(&payload_for(DEPTH))?;
    assert_eq!(
        publisher_channel.publish(&payload_for(DEPTH + 1)),
        Err(Status::QueueFull)
    );

    // Zero-copy sequential borrow acknowledges only after release.
    let mut state2: ReaderState = consumer_channel.reader();
    let borrow = match consumer_channel.borrow_next(record, 0, &mut state2)? {
        BorrowOutcome::Sample(b) => b,
        other => return Err(format!("expected Sample, got {}", borrow_name(&other)).into()),
    };
    assert_eq!(borrow.sequence, 1, "fresh borrow starts at oldest retained");
    assert_eq!(record.ack_floor(), 1, "borrow does not ack before release");
    drop(borrow);
    assert_eq!(
        record.ack_floor(),
        2,
        "release acknowledges the borrowed seq"
    );

    // Reject with no required record is InvalidConfig.
    drop(consumer_channel);
    drop(consumer);
    drop(publisher_channel);
    drop(publisher);
    let _ = PosixShm.unlink(&segment);

    let name2 = format!("/drm.attached.safety.badreject.{}", std::process::id());
    let segment2 = SegmentName::new(&name2)?;
    let _ = PosixShm.unlink(&segment2);
    let bad = expect(1, 0, 1);
    let pub2 = publisher_open(
        &PosixShm,
        &FlockBackend,
        &locks.publisher(HANDLE),
        &segment2,
        TOPIC.as_bytes(),
        &bad,
        &spec(),
    )
    .map_err(|e| format!("publisher_open bad: {e:?}"))?;
    let ch2 = AttachedChannel::new(pub2.mapping(), &pub2.view, SLOT_ALIGN)
        .map_err(|e| format!("view bad: {e:?}"))?;
    assert_eq!(
        ch2.publish(&payload_for(0)),
        Err(Status::InvalidConfig),
        "reject with zero required records refuses"
    );
    drop(ch2);
    drop(pub2);
    let _ = PosixShm.unlink(&segment2);
    Ok(())
}

fn borrow_name(o: &BorrowOutcome<'_>) -> &'static str {
    match o {
        BorrowOutcome::Sample(_) => "Sample",
        BorrowOutcome::Empty => "Empty",
        BorrowOutcome::Gap { .. } => "Gap",
        BorrowOutcome::WouldRetry => "WouldRetry",
    }
}
