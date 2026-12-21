//! Attached-segment transport for `drm-rpc` (ADR-0009): the same `RpcTopic`
//! trait used by the in-process client/server works over an attached channel.
//! REQ: REQ-OPS-012, REQ-CORE-103.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::drop_non_drop
)]

use std::time::Duration;

use drm_core::channel::attached::AttachedChannel;
use drm_core::channel::ccb::Expectation;
use drm_core::channel::lifecycle::{LayoutSpec, consumer_open, publisher_open};
use drm_core::channel::{ReadOutcome, ReaderState};
use drm_core::shm::{FlockBackend, LockPaths, PosixShm, SegmentName, ShmBackend};
use drm_rpc::RpcTopic;

const TOPIC: &str = "drm/rpc/attached";
const HANDLE: u32 = 141;
const CAP: u64 = 64;

fn expected() -> Expectation {
    Expectation {
        schema_hash: [21; 16],
        layout_hash: [23; 16],
        topic_handle: HANDLE,
        topic_name: TOPIC.to_string(),
        payload_capacity: CAP,
        history_depth: 4,
        pool_size: 8,
        overflow_policy: 0,
        consumer_count: 1,
        required_count: 0,
        diagnostic_count: 0,
    }
}

#[test]
fn attached_channel_is_an_rpc_topic() {
    let lock_dir = format!("target/rpc-attached-locks-{}", std::process::id());
    std::fs::create_dir_all(&lock_dir).expect("lock dir");
    let locks = LockPaths::new(&lock_dir);
    let name = format!("/drm.rpc.attached.{}", std::process::id());
    let segment = SegmentName::new(&name).expect("segment name");
    let _ = PosixShm.unlink(&segment);
    let exp = expected();
    let spec = LayoutSpec {
        flags: 0,
        slot_align: 8,
    };
    let publisher = publisher_open(
        &PosixShm,
        &FlockBackend,
        &locks.publisher(HANDLE),
        &segment,
        TOPIC.as_bytes(),
        &exp,
        &spec,
    )
    .expect("publisher_open");
    let consumer = consumer_open(
        &PosixShm,
        &segment,
        &exp,
        &spec,
        Some(Duration::from_secs(5)),
    )
    .expect("consumer_open");
    let pub_channel =
        AttachedChannel::new(publisher.mapping(), &publisher.view, 8).expect("publisher channel");
    let con_channel =
        AttachedChannel::new(consumer.mapping(), &consumer.view, 8).expect("consumer channel");

    // Exercise through the trait object, not the concrete type.
    let tx: &dyn RpcTopic = &pub_channel;
    let rx: &dyn RpcTopic = &con_channel;
    assert_eq!(tx.sample_max(), CAP);
    assert_eq!(rx.sample_max(), CAP);
    let frame = [0x11_u8; 12];
    tx.publish(&frame).expect("publish frame");
    let mut state: ReaderState = rx.reader();
    let mut buf = [0_u8; 64];
    assert_eq!(
        rx.read_next(&mut state, &mut buf).expect("read frame"),
        ReadOutcome::Sample
    );
    assert_eq!(&buf[..frame.len()], &frame);

    drop(con_channel);
    drop(pub_channel);
    drop(consumer);
    drop(publisher);
    let _ = PosixShm.unlink(&segment);
}
