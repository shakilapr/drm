//! C ABI exports for the DRM Spatial ↔ ROS 2 tf2 adapter
//! (`docs/algorithms/spatial/tf2-adapter.md`, `ros2-integration-plan.md` Phase 6).
//!
//! One opaque `drm_spatial_adapter` wraps `drm_spatial::tf2::TfAdapter` over a
//! real `QueryEngine`: declare permitted static/dynamic frames, apply
//! `tf2_msgs/TFMessage` CDR payloads received from ROS, query the latest
//! transform, and encode `/tf` / `/tf_static` CDR payloads for DRM → ROS.
//!
//! REQ: REQ-CORE-107, REQ-SPATIAL-010, REQ-SPATIAL-030, REQ-SPATIAL-035.

use core::ffi::{CStr, c_char};
use core::ptr;

use drm_spatial::clock::{ClockDomain, ClockIdentity, GlobalSource};
use drm_spatial::tf2::{TfAdapter, TfError, encode_tf_message, new_engine};
use drm_spatial::types::Transform3;
use drm_types::Status;

use crate::drm_status;

/// Opaque spatial TF adapter handle (opaque by design).
pub enum drm_spatial_adapter {}

/// One exported transform sample (`drm_tf_sample` in `drm.h`).
/// REQ: REQ-SPATIAL-035.
#[repr(C)]
pub struct drm_tf_sample {
    /// Translation `[x, y, z]` meters.
    pub translation: [f64; 3],
    /// Unit quaternion `[x, y, z, w]`.
    pub rotation: [f64; 4],
    /// Sample timestamp on the configured stamp clock, nanoseconds.
    pub stamp_ns: u64,
}

struct SpatialBox {
    adapter: TfAdapter,
}

/// Maps a C string pointer to UTF-8.
///
/// # Safety
/// `s` is null or NUL-terminated.
unsafe fn c_str(s: *const c_char) -> Result<&'static str, Status> {
    if s.is_null() {
        return Err(Status::InvalidArg);
    }
    // SAFETY: caller guarantees NUL termination.
    let bytes = unsafe { CStr::from_ptr(s) }.to_bytes();
    core::str::from_utf8(bytes).map_err(|_| Status::InvalidArg)
}

fn clock_identity(domain: u32, device: u16, epoch: u32) -> Result<ClockIdentity, Status> {
    let domain = match domain {
        0 => ClockDomain::HostMonotonic,
        1 => ClockDomain::Device(device),
        2 => ClockDomain::Global(GlobalSource::Ptp),
        3 => ClockDomain::Global(GlobalSource::Gnss),
        4 => ClockDomain::SimReplay,
        _ => return Err(Status::InvalidArg),
    };
    Ok(ClockIdentity { domain, epoch })
}

fn tf_status(err: &TfError) -> Status {
    match err {
        TfError::Cdr(_) => Status::InvalidData,
        TfError::Spatial(e) => e.status(),
        TfError::UnauthorizedFrame(_) => Status::Permission,
        TfError::ConflictingParent { .. } | TfError::StaticConflict(_) => Status::InvalidConfig,
        TfError::InvalidStamp => Status::InvalidArg,
        TfError::Unresolved(_) => Status::NotFound,
    }
}

/// Opens a spatial TF adapter with `edge_count` dynamic edge slots and explicit
/// stamp/receive clock identities (domain code: 0 host, 1 device, 2 PTP,
/// 3 GNSS, 4 sim/replay).
/// REQ: REQ-SPATIAL-010, REQ-SPATIAL-004.
///
/// # Safety
/// `out` is writable.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_spatial_open(
    edge_count: u32,
    stamp_domain: u32,
    stamp_device: u16,
    stamp_epoch: u32,
    receive_domain: u32,
    receive_device: u16,
    receive_epoch: u32,
    out: *mut *mut drm_spatial_adapter,
) -> drm_status {
    if out.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable out-param.
    unsafe { ptr::write(out, ptr::null_mut()) };
    let stamp = match clock_identity(stamp_domain, stamp_device, stamp_epoch) {
        Ok(c) => c,
        Err(s) => return s.code(),
    };
    let receive = match clock_identity(receive_domain, receive_device, receive_epoch) {
        Ok(c) => c,
        Err(s) => return s.code(),
    };
    let edge_count = usize::try_from(edge_count).unwrap_or(usize::MAX);
    let boxed = Box::new(SpatialBox {
        adapter: TfAdapter::new(new_engine(edge_count), stamp, receive),
    });
    // SAFETY: `out` non-null.
    unsafe { ptr::write(out, Box::into_raw(boxed).cast::<drm_spatial_adapter>()) };
    Status::Ok.code()
}

/// Closes a spatial TF adapter.
/// REQ: REQ-SPATIAL-010.
///
/// # Safety
/// `handle` is null or a handle from [`drm_spatial_open`].
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_close(handle: *mut drm_spatial_adapter) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — handle from drm_spatial_open.
    drop(unsafe { Box::from_raw(handle.cast::<SpatialBox>()) });
    Status::Ok.code()
}

/// Declares a permitted static frame (`/tf_static`) with parent/child ids and
/// translation/rotation arrays (`translation` 3 `f64`, `rotation` 4 `f64`).
/// REQ: REQ-SPATIAL-010, REQ-SPATIAL-048.
///
/// # Safety
/// `handle` is live; strings are NUL-terminated; arrays have 3/4 readable `f64`.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_register_static(
    handle: *mut drm_spatial_adapter,
    parent: *const c_char,
    child: *const c_char,
    translation: *const f64,
    rotation: *const f64,
) -> drm_status {
    if handle.is_null() || translation.is_null() || rotation.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract on strings/arrays.
    let parent = match unsafe { c_str(parent) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: caller contract on strings.
    let child = match unsafe { c_str(child) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: caller contract — 3/4 readable f64.
    let t = unsafe { [*translation, *translation.add(1), *translation.add(2)] };
    // SAFETY: caller contract — 4 readable f64.
    let q = unsafe {
        [
            *rotation,
            *rotation.add(1),
            *rotation.add(2),
            *rotation.add(3),
        ]
    };
    let transform = match Transform3::new(t, q) {
        Ok(t) => t,
        Err(e) => return e.status().code(),
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<SpatialBox>() };
    match boxed.adapter.register_static(parent, child, transform) {
        Ok(()) => Status::Ok.code(),
        Err(e) => tf_status(&e).code(),
    }
}

/// Declares a permitted dynamic frame mapped to edge `edge`. When `lock_dir`
/// is non-null the adapter acquires single-writer authority under it.
/// REQ: REQ-SPATIAL-030.
///
/// # Safety
/// `handle` is live; strings are NUL-terminated.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_register_dynamic(
    handle: *mut drm_spatial_adapter,
    parent: *const c_char,
    child: *const c_char,
    edge: u32,
    lock_dir: *const c_char,
    node_id: u64,
) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract on strings.
    let parent = match unsafe { c_str(parent) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: caller contract on strings.
    let child = match unsafe { c_str(child) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    let lock = if lock_dir.is_null() {
        None
    } else {
        // SAFETY: caller contract on strings.
        match unsafe { c_str(lock_dir) } {
            Ok(s) => Some(std::path::PathBuf::from(s)),
            Err(s) => return s.code(),
        }
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<SpatialBox>() };
    match boxed
        .adapter
        .register_dynamic(parent, child, edge, lock.as_deref(), node_id)
    {
        Ok(()) => Status::Ok.code(),
        Err(e) => tf_status(&e).code(),
    }
}

/// Applies a `tf2_msgs/TFMessage` CDR payload received at `receive_ns`.
/// `out_accepted` is optional and receives the number of accepted transforms.
/// REQ: REQ-SPATIAL-010, REQ-SPATIAL-035.
///
/// # Safety
/// `handle` is live; `payload` is readable for `len`; `out_accepted` is null or
/// writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_apply_tf_message(
    handle: *mut drm_spatial_adapter,
    payload: *const u8,
    len: usize,
    receive_ns: u64,
    out_accepted: *mut u32,
) -> drm_status {
    if handle.is_null() || (payload.is_null() && len != 0) {
        return Status::InvalidArg.code();
    }
    if !out_accepted.is_null() {
        // SAFETY: caller contract — writable.
        unsafe { ptr::write(out_accepted, 0) };
    }
    // SAFETY: caller contract — readable for len.
    let bytes: &[u8] = if len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(payload, len) }
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<SpatialBox>() };
    match boxed.adapter.apply_tf_message(bytes, receive_ns) {
        Ok(accepted) => {
            if !out_accepted.is_null() {
                // SAFETY: caller contract — writable.
                unsafe {
                    ptr::write(
                        out_accepted,
                        u32::try_from(accepted.len()).unwrap_or(u32::MAX),
                    );
                }
            }
            Status::Ok.code()
        }
        Err(e) => tf_status(&e).code(),
    }
}

/// Exports the latest transform between `target` and `reference` at `now_ns`.
/// REQ: REQ-SPATIAL-024.
///
/// # Safety
/// `handle` is live; strings NUL-terminated; `out` writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_export_latest(
    handle: *mut drm_spatial_adapter,
    target: *const c_char,
    reference: *const c_char,
    now_ns: u64,
    out: *mut drm_tf_sample,
) -> drm_status {
    if handle.is_null() || out.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract on strings.
    let target = match unsafe { c_str(target) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: caller contract on strings.
    let reference = match unsafe { c_str(reference) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<SpatialBox>() };
    match boxed.adapter.export_latest(target, reference, now_ns) {
        Ok(tf) => {
            let sample = drm_tf_sample {
                translation: tf.transform.translation,
                rotation: tf.transform.rotation,
                stamp_ns: tf.stamp.value_ns,
            };
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out, sample) };
            Status::Ok.code()
        }
        Err(e) => tf_status(&e).code(),
    }
}

/// Encodes one latest transform (`target` ← `reference`) as a
/// `tf2_msgs/TFMessage` `CDR_LE` payload for `/tf`. `out_len` receives the byte
/// count; `InvalidArg` when `cap` is too small (nothing written).
/// REQ: REQ-SPATIAL-035.
///
/// # Safety
/// `handle` is live; strings NUL-terminated; `buf` writable for `cap`;
/// `out_len` writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_encode_tf_latest(
    handle: *mut drm_spatial_adapter,
    target: *const c_char,
    reference: *const c_char,
    now_ns: u64,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> drm_status {
    if handle.is_null() || out_len.is_null() || (buf.is_null() && cap != 0) {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe { ptr::write(out_len, 0) };
    // SAFETY: caller contract on strings.
    let target = match unsafe { c_str(target) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: caller contract on strings.
    let reference = match unsafe { c_str(reference) } {
        Ok(s) => s,
        Err(s) => return s.code(),
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<SpatialBox>() };
    let tf = match boxed.adapter.export_latest(target, reference, now_ns) {
        Ok(tf) => tf,
        Err(e) => return tf_status(&e).code(),
    };
    let encoded = match encode_tf_message(&[tf]) {
        Ok(b) => b,
        Err(e) => return tf_status(&e).code(),
    };
    copy_out(&encoded, buf, cap, out_len)
}

/// Encodes all declared static transforms as a `tf2_msgs/TFMessage` `CDR_LE`
/// payload for `/tf_static` (use `transient_local` `QoS` policy). REQ: REQ-SPATIAL-048.
///
/// # Safety
/// `handle` is live; `buf` writable for `cap`; `out_len` writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_spatial_encode_tf_static(
    handle: *mut drm_spatial_adapter,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> drm_status {
    if handle.is_null() || out_len.is_null() || (buf.is_null() && cap != 0) {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe { ptr::write(out_len, 0) };
    // SAFETY: live handle.
    let boxed = unsafe { &*handle.cast::<SpatialBox>() };
    let statics = boxed.adapter.static_transforms();
    let encoded = match encode_tf_message(&statics) {
        Ok(b) => b,
        Err(e) => return tf_status(&e).code(),
    };
    copy_out(&encoded, buf, cap, out_len)
}

fn copy_out(bytes: &[u8], buf: *mut u8, cap: usize, out_len: *mut usize) -> drm_status {
    if bytes.len() > cap {
        return Status::InvalidArg.code();
    }
    if !bytes.is_empty() {
        // SAFETY: caller contract — buf writable for cap >= bytes.len().
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len()) };
    }
    // SAFETY: caller contract — out_len writable.
    unsafe { ptr::write(out_len, bytes.len()) };
    Status::Ok.code()
}
