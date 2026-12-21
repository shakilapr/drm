//! Attached-channel hardening (Phase 8): concurrent borrows across two mapped
//! consumer records while a publisher churns the pool, plus record reuse.
//! REQ: REQ-CORE-103, REQ-CORE-006, REQ-CORE-030.

#![allow(
    clippy::drop_non_drop,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::match_same_arms
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use drm_core::channel::attached::AttachedChannel;
use drm_core::channel::ccb::Expectation;
use drm_core::channel::lifecycle::{LayoutSpec, consumer_open_registered, publisher_open};
use drm_core::shm::{FlockBackend, LockPaths, PosixShm, SegmentName, ShmBackend, current_identity};
use drm_types::Status;

const TOPIC: &str = "drm/attached/hardening";
const HANDLE: u32 = 113;
const SAMPLE_MAX: u64 = 16;
const DEPTH: u64 = 4;
const POOL: u64 = 16;
const SLOT_ALIGN: u64 = 8;

fn expected() -> Expectation {
    Expectation {
        schema_hash: [11; 16],
        layout_hash: [13; 16],
        topic_handle: HANDLE,
        topic_name: TOPIC.to_string(),
        payload_capacity: SAMPLE_MAX,
        history_depth: DEPTH,
        pool_size: POOL,
        overflow_policy: 0,
        consumer_count: 2,
        required_count: 0,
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
    let mut buf = vec![0_u8; usize::try_from(SAMPLE_MAX).unwrap_or(0)];
    buf[..8].copy_from_slice(&n.to_le_bytes());
    buf[8..].copy_from_slice(&(n ^ 0xAA).to_le_bytes());
    buf
}

fn decode(buf: &[u8]) -> (u64, u64) {
    let a = u64::from_le_bytes(buf[..8].try_into().unwrap_or([0; 8]));
    let b = u64::from_le_bytes(buf[8..16].try_into().unwrap_or([0; 8]));
    (a, b)
}

/// Two consumer threads borrow different records while the publisher churns
/// far past the pool size; a borrowed payload must remain intact until release,
/// and the publisher must never observe a torn slot. A consumer record is
/// reusable after drop (abandoned claim) at the next generation.
/// REQ: REQ-CORE-103, REQ-CORE-006.
#[test]
fn attached_concurrent_borrows_and_record_reuse() {
    let lock_dir = format!("target/attached-hardening-locks-{}", std::process::id());
    std::fs::create_dir_all(&lock_dir).expect("lock dir");
    let locks = LockPaths::new(&lock_dir);
    let name = format!("/drm.attached.hardening.{}", std::process::id());
    let segment = SegmentName::new(&name).expect("segment name");
    let _ = PosixShm.unlink(&segment);
    let exp = expected();
    let publisher = publisher_open(
        &PosixShm,
        &FlockBackend,
        &locks.publisher(HANDLE),
        &segment,
        TOPIC.as_bytes(),
        &exp,
        &spec(),
    )
    .expect("publisher_open");
    let pub_channel = AttachedChannel::new(publisher.mapping(), &publisher.view, SLOT_ALIGN)
        .expect("publisher channel");

    let stop = Arc::new(AtomicBool::new(false));
    let seg_name = name.clone();
    let lock_dir_shared = lock_dir.clone();
    let mut workers = Vec::new();
    for record_index in 0..2u32 {
        let stop = Arc::clone(&stop);
        let seg_name = seg_name.clone();
        let lock_dir_shared = lock_dir_shared.clone();
        let exp = exp.clone();
        workers.push(thread::spawn(move || -> Result<u64, String> {
            let locks = LockPaths::new(&lock_dir_shared);
            let seg = SegmentName::new(&seg_name).map_err(|e| format!("segment: {e:?}"))?;
            let consumer = consumer_open_registered(
                &PosixShm,
                &FlockBackend,
                &locks.consumer(HANDLE, record_index),
                &seg,
                &exp,
                &spec(),
                Some(Duration::from_secs(5)),
                record_index,
                current_identity(),
            )
            .map_err(|e| format!("consumer {record_index} open: {e:?}"))?;
            let channel = AttachedChannel::new(consumer.mapping(), &consumer.view, SLOT_ALIGN)
                .map_err(|e| format!("channel: {e:?}"))?;
            let record = consumer
                .record(record_index)
                .ok_or_else(|| "missing record".to_string())?;
            let mut state = channel.reader();
            let mut checked = 0u64;
            while !stop.load(Ordering::Relaxed) {
                match channel.borrow_latest(record, &mut state) {
                    Ok(Some(borrow)) => {
                        let (a, b) = decode(borrow.data);
                        if b != (a ^ 0xAA) {
                            return Err(format!("torn borrowed payload seq {a}: {b}"));
                        }
                        // Hold the borrow across publisher churn.
                        thread::sleep(Duration::from_micros(200));
                        let (a2, b2) = decode(borrow.data);
                        if (a2, b2) != (a, b) {
                            return Err(format!("borrowed slot overwritten: {a}->{a2}"));
                        }
                        drop(borrow);
                        checked += 1;
                    }
                    Ok(None) => thread::yield_now(),
                    Err(Status::Busy | Status::Retry) => thread::yield_now(),
                    Err(e) => return Err(format!("borrow error: {e:?}")),
                }
            }
            let generation = consumer.claim().map_or(0, |c| c.generation);
            drop(channel);
            drop(consumer);
            Ok(checked * 1000 + u64::from(generation))
        }));
    }

    for n in 0..2000u64 {
        loop {
            match pub_channel.publish(&payload_for(n)) {
                Ok(seq) => {
                    assert_eq!(seq, n);
                    break;
                }
                Err(Status::PoolExhausted) => thread::yield_now(),
                Err(e) => panic!("publish failed at {n}: {e:?}"),
            }
        }
        if n % 64 == 0 {
            thread::sleep(Duration::from_micros(50));
        }
    }
    stop.store(true, Ordering::Relaxed);
    let mut borrows = 0u64;
    for worker in workers {
        let packed = worker
            .join()
            .expect("consumer thread panicked")
            .expect("consumer error");
        borrows += packed / 1000;
        assert_eq!(packed % 1000, 1, "generation");
    }
    assert!(borrows > 0, "consumers must have borrowed samples");

    // Reuse record 0 after the worker dropped it: generation advances to 2.
    let reuse = consumer_open_registered(
        &PosixShm,
        &FlockBackend,
        &locks.consumer(HANDLE, 0),
        &segment,
        &exp,
        &spec(),
        Some(Duration::from_secs(5)),
        0,
        current_identity(),
    )
    .expect("reuse consumer record 0");
    assert_eq!(reuse.claim().map(|c| c.generation), Some(2));

    drop(reuse);
    drop(pub_channel);
    drop(publisher);
    let _ = PosixShm.unlink(&segment);
}
