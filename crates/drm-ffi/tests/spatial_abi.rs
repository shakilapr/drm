//! Spatial ↔ tf2 C ABI tests (Phase 6).
//! REQ: REQ-CORE-107, REQ-SPATIAL-010, REQ-SPATIAL-035.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use core::ffi::c_char;
use core::ptr;

use drm_ffi::spatial::{
    drm_spatial_adapter, drm_spatial_apply_tf_message, drm_spatial_close,
    drm_spatial_encode_tf_latest, drm_spatial_encode_tf_static, drm_spatial_export_latest,
    drm_spatial_open, drm_spatial_register_dynamic, drm_spatial_register_static, drm_tf_sample,
};
use drm_spatial::clock::{ClockDomain, ClockIdentity};
use drm_spatial::tf2::decode_tf_message;
use drm_types::Status;

fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).expect("cstr")
}

type TfEntry<'a> = (i32, u32, &'a str, &'a str, [f64; 3], [f64; 4]);

fn tf_message(entries: &[TfEntry<'_>]) -> Vec<u8> {
    let mut b = vec![0u8, 1, 0, 0];
    let align = |b: &mut Vec<u8>, a: usize| {
        while !(b.len() - 4).is_multiple_of(a) {
            b.push(0);
        }
    };
    let u32v = |b: &mut Vec<u8>, v: u32| {
        align(b, 4);
        b.extend_from_slice(&v.to_le_bytes());
    };
    let f64v = |b: &mut Vec<u8>, v: f64| {
        align(b, 8);
        b.extend_from_slice(&v.to_le_bytes());
    };
    let strv = |b: &mut Vec<u8>, s: &str| {
        u32v(b, u32::try_from(s.len() + 1).unwrap());
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    u32v(&mut b, u32::try_from(entries.len()).unwrap());
    for (sec, nanosec, parent, child, t, q) in entries {
        u32v(&mut b, u32::try_from(*sec).unwrap());
        u32v(&mut b, *nanosec);
        strv(&mut b, parent);
        strv(&mut b, child);
        for v in t {
            f64v(&mut b, *v);
        }
        for v in q {
            f64v(&mut b, *v);
        }
    }
    b
}

#[test]
#[allow(clippy::too_many_lines)]
fn spatial_abi_tf_round_trip() {
    let mut handle: *mut drm_spatial_adapter = ptr::null_mut();
    // SAFETY: valid out-param.
    let rc = unsafe { drm_spatial_open(2, 0, 0, 0, 0, 0, 0, &raw mut handle) };
    assert_eq!(rc, Status::Ok.code());
    assert!(!handle.is_null());

    let map = cstr("map");
    let odom = cstr("odom");
    let base = cstr("base_link");
    let lidar = cstr("lidar");
    // SAFETY: live handle and valid strings.
    unsafe {
        assert_eq!(
            drm_spatial_register_dynamic(handle, map.as_ptr(), odom.as_ptr(), 0, ptr::null(), 1),
            Status::Ok.code()
        );
        assert_eq!(
            drm_spatial_register_dynamic(handle, odom.as_ptr(), base.as_ptr(), 1, ptr::null(), 1),
            Status::Ok.code()
        );
        let t = [0.0_f64, 1.0, 0.0];
        let q = [0.0_f64, 0.0, 0.0, 1.0];
        assert_eq!(
            drm_spatial_register_static(
                handle,
                base.as_ptr(),
                lidar.as_ptr(),
                t.as_ptr(),
                q.as_ptr()
            ),
            Status::Ok.code()
        );
    }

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
    let mut accepted = 0u32;
    // SAFETY: live handle, readable payload, writable count.
    let rc = unsafe {
        drm_spatial_apply_tf_message(
            handle,
            payload.as_ptr(),
            payload.len(),
            20_000,
            &raw mut accepted,
        )
    };
    assert_eq!(rc, Status::Ok.code());
    assert_eq!(accepted, 2);

    let mut sample = drm_tf_sample {
        translation: [0.0; 3],
        rotation: [0.0; 4],
        stamp_ns: 0,
    };
    // SAFETY: live handle, valid strings, writable sample.
    let rc = unsafe {
        drm_spatial_export_latest(handle, base.as_ptr(), map.as_ptr(), 30, &raw mut sample)
    };
    assert_eq!(rc, Status::Ok.code());
    assert!((sample.translation[0] - 15.0).abs() < 1e-9);
    assert_eq!(sample.stamp_ns, 10_000_000_005);

    let clock = ClockIdentity::new(ClockDomain::HostMonotonic);
    let mut buf = [0u8; 512];
    let mut out_len = 0usize;
    // SAFETY: live handle, valid strings, writable buffer.
    let rc = unsafe {
        drm_spatial_encode_tf_latest(
            handle,
            base.as_ptr(),
            map.as_ptr(),
            30,
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut out_len,
        )
    };
    assert_eq!(rc, Status::Ok.code());
    let decoded = decode_tf_message(&buf[..out_len], clock).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].parent, "map");
    assert_eq!(decoded[0].child, "base_link");
    assert!((decoded[0].transform.translation[0] - 15.0).abs() < 1e-9);

    let mut static_len = 0usize;
    // SAFETY: live handle, writable buffer.
    let rc = unsafe {
        drm_spatial_encode_tf_static(handle, buf.as_mut_ptr(), buf.len(), &raw mut static_len)
    };
    assert_eq!(rc, Status::Ok.code());
    let statics = decode_tf_message(&buf[..static_len], clock).unwrap();
    assert_eq!(statics.len(), 1);
    assert_eq!(statics[0].child, "lidar");
    assert_eq!(statics[0].parent, "base_link");

    // Too-small buffer is refused, nothing written.
    let mut tiny = [0u8; 4];
    // SAFETY: live handle, valid strings, writable tiny buffer.
    let rc = unsafe {
        drm_spatial_encode_tf_latest(
            handle,
            base.as_ptr(),
            map.as_ptr(),
            30,
            tiny.as_mut_ptr(),
            tiny.len(),
            &raw mut out_len,
        )
    };
    assert_eq!(rc, Status::InvalidArg.code());

    // Unauthorized frame and conflicting parent statuses.
    let bad = tf_message(&[(0, 0, "map", "intruder", [0.0; 3], [0.0, 0.0, 0.0, 1.0])]);
    // SAFETY: live handle, readable payload.
    let rc = unsafe {
        drm_spatial_apply_tf_message(handle, bad.as_ptr(), bad.len(), 1, ptr::null_mut())
    };
    assert_eq!(rc, Status::Permission.code());
    let conflict = tf_message(&[(0, 0, "world", "odom", [0.0; 3], [0.0, 0.0, 0.0, 1.0])]);
    // SAFETY: live handle, readable payload.
    let rc = unsafe {
        drm_spatial_apply_tf_message(
            handle,
            conflict.as_ptr(),
            conflict.len(),
            1,
            ptr::null_mut(),
        )
    };
    assert_eq!(rc, Status::InvalidConfig.code());

    // SAFETY: live handle.
    assert_eq!(unsafe { drm_spatial_close(handle) }, Status::Ok.code());
    // SAFETY: null is rejected.
    assert_eq!(
        unsafe { drm_spatial_close(ptr::null_mut()) },
        Status::InvalidArg.code()
    );
    let _ = ptr::null::<c_char>();
}
