//! ROS 2 tf2 ↔ DRM Spatial adapter tests (Phase 6).
//! REQ: REQ-SPATIAL-010, REQ-SPATIAL-030, REQ-SPATIAL-035, REQ-SPATIAL-041.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use drm_spatial::clock::{ClockDomain, ClockIdentity};
use drm_spatial::tf2::{TfAdapter, TfError, decode_tf_message, encode_tf_message, new_engine};
use drm_spatial::types::{SpatialError, Transform3};

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "drm-tf2-{}-{tag}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    dir
}

struct CdrWriter {
    bytes: Vec<u8>,
}

impl CdrWriter {
    fn new() -> Self {
        Self {
            bytes: vec![0, 1, 0, 0],
        }
    }
    fn align(&mut self, a: usize) {
        while !(self.bytes.len() - 4).is_multiple_of(a) {
            self.bytes.push(0);
        }
    }
    fn u32(&mut self, v: u32) {
        self.align(4);
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.u32(v.cast_unsigned());
    }
    fn f64(&mut self, v: f64) {
        self.align(8);
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    fn string(&mut self, s: &str) {
        self.u32(u32::try_from(s.len() + 1).unwrap());
        self.bytes.extend_from_slice(s.as_bytes());
        self.bytes.push(0);
    }
}

type TfEntry<'a> = (i32, u32, &'a str, &'a str, [f64; 3], [f64; 4]);

fn tf_message(entries: &[TfEntry<'_>]) -> Vec<u8> {
    let mut w = CdrWriter::new();
    w.u32(u32::try_from(entries.len()).unwrap());
    for (sec, nanosec, parent, child, t, q) in entries {
        w.i32(*sec);
        w.u32(*nanosec);
        w.string(parent);
        w.string(child);
        for v in t {
            w.f64(*v);
        }
        for v in q {
            w.f64(*v);
        }
    }
    w.bytes
}

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} vs {b}");
}

/// Dynamic TF updates compose through the engine and export back as `/tf`.
/// REQ: REQ-SPATIAL-024, REQ-SPATIAL-035.
#[test]
fn tf_message_updates_spatial_and_exports() {
    let clock = ClockIdentity::new(ClockDomain::HostMonotonic);
    let mut adapter = TfAdapter::new(new_engine(2), clock, clock);
    adapter.register_dynamic("map", "odom", 0, None, 1).unwrap();
    adapter
        .register_dynamic("odom", "base_link", 1, None, 1)
        .unwrap();

    let payload = tf_message(&[
        (10, 5, "map", "odom", [10.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]),
        (
            10,
            5,
            "odom",
            "base_link",
            [5.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ),
    ]);
    let accepted = adapter.apply_tf_message(&payload, 20_000).unwrap();
    assert_eq!(accepted, vec!["odom", "base_link"]);

    let exported = adapter.export_latest("base_link", "map", 30).unwrap();
    approx(exported.transform.translation[0], 15.0);
    assert_eq!(exported.stamp.value_ns, 10_000_000_005);
    assert_eq!(exported.stamp.clock, clock);

    // Export → CDR → decode round-trip preserves the transform and stamp.
    let encoded = encode_tf_message(std::slice::from_ref(&exported)).unwrap();
    let decoded = decode_tf_message(&encoded, clock).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].parent, "map");
    assert_eq!(decoded[0].child, "base_link");
    assert_eq!(decoded[0].stamp, exported.stamp);
    approx(decoded[0].transform.translation[0], 15.0);
}

/// Unauthorized frames, conflicting parents, and conflicting static updates
/// are rejected without applying any part of the message.
/// REQ: REQ-SPATIAL-010, REQ-SPATIAL-030.
#[test]
fn tf_adapter_rejects_unauthorized_and_conflicts() {
    let clock = ClockIdentity::new(ClockDomain::HostMonotonic);
    let mut adapter = TfAdapter::new(new_engine(1), clock, clock);
    adapter.register_dynamic("map", "odom", 0, None, 1).unwrap();

    let unauthorized = tf_message(&[(
        0,
        0,
        "map",
        "intruder",
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    )]);
    assert_eq!(
        adapter.apply_tf_message(&unauthorized, 1),
        Err(TfError::UnauthorizedFrame("intruder".to_string()))
    );

    let wrong_parent =
        tf_message(&[(0, 0, "world", "odom", [1.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0])]);
    assert_eq!(
        adapter.apply_tf_message(&wrong_parent, 1),
        Err(TfError::ConflictingParent {
            child: "odom".to_string(),
            declared: "map".to_string(),
            requested: "world".to_string(),
        })
    );

    // A duplicate registration for a different parent conflicts.
    assert!(matches!(
        adapter.register_dynamic("world", "odom", 1, None, 1),
        Err(TfError::ConflictingParent { .. })
    ));
    // Reusing an edge for another child conflicts.
    assert!(matches!(
        adapter.register_dynamic("map", "base_link", 0, None, 1),
        Err(TfError::ConflictingParent { .. })
    ));

    let static_t = Transform3::new([0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]).unwrap();
    adapter
        .register_static("base_link", "lidar", static_t)
        .unwrap();
    let statics = adapter.static_transforms();
    assert_eq!(statics.len(), 1);
    assert_eq!(statics[0].child, "lidar");

    // Identical static republish is accepted; a different transform is refused.
    let same = tf_message(&[(
        0,
        0,
        "base_link",
        "lidar",
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    )]);
    assert_eq!(adapter.apply_tf_message(&same, 1).unwrap(), vec!["lidar"]);
    let changed = tf_message(&[(
        0,
        0,
        "base_link",
        "lidar",
        [0.0, 2.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    )]);
    assert_eq!(
        adapter.apply_tf_message(&changed, 1),
        Err(TfError::StaticConflict("lidar".to_string()))
    );
}

/// Single-writer authority is enforced per dynamic edge when a lock directory
/// is configured; invalid transforms and timestamps are explicit errors.
/// REQ: REQ-SPATIAL-030, REQ-SPATIAL-035.
#[test]
fn tf_adapter_writer_authority_and_validation() {
    let dir = tmpdir("auth");
    let clock = ClockIdentity::new(ClockDomain::HostMonotonic);
    let mut first = TfAdapter::new(new_engine(1), clock, clock);
    first
        .register_dynamic("map", "odom", 0, Some(&dir), 1)
        .unwrap();
    let mut second = TfAdapter::new(new_engine(1), clock, clock);
    assert_eq!(
        second.register_dynamic("map", "odom", 0, Some(&dir), 2),
        Err(TfError::Spatial(SpatialError::WriterConflict))
    );
    drop(first);
    second
        .register_dynamic("map", "odom", 0, Some(&dir), 2)
        .unwrap();

    let zero_quat = tf_message(&[(0, 0, "map", "odom", [0.0; 3], [0.0; 4])]);
    assert_eq!(
        second.apply_tf_message(&zero_quat, 1),
        Err(TfError::Spatial(SpatialError::NonUnitQuaternion))
    );
    let negative_stamp = tf_message(&[(-1, 0, "map", "odom", [0.0; 3], [0.0, 0.0, 0.0, 1.0])]);
    assert_eq!(
        second.apply_tf_message(&negative_stamp, 1),
        Err(TfError::InvalidStamp)
    );
    let bad_nano = tf_message(&[(
        0,
        1_500_000_000,
        "map",
        "odom",
        [0.0; 3],
        [0.0, 0.0, 0.0, 1.0],
    )]);
    assert_eq!(
        second.apply_tf_message(&bad_nano, 1),
        Err(TfError::InvalidStamp)
    );
    let mut trailing = tf_message(&[(0, 0, "map", "odom", [0.0; 3], [0.0, 0.0, 0.0, 1.0])]);
    trailing.push(0);
    assert_eq!(
        second.apply_tf_message(&trailing, 1),
        Err(TfError::Cdr(drm_cdr::CdrError::TrailingBytes))
    );
    let _ = std::fs::remove_dir_all(&dir);
}
