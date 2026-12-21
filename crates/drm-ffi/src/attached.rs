//! Cross-process attached-channel endpoints over the C ABI
//! ([attached-data-path.md](../../../docs/algorithms/runtime/attached-data-path.md),
//! ADR [0007](../../../docs/adr/0007-cross-process-channel-data-operations.md)).
//!
//! These are the first C ABI exports backed by a *real shared segment* rather
//! than an in-process channel: `drm_attached_open` acquires publisher authority or
//! attaches read-only, and the publish/read exports operate over the segment's
//! reserved regions through [`AttachedChannel`]. Append-only addition to the
//! frozen v1.0 surface (`REQ-CORE-107`): no existing symbol changes shape.
//!
//! Slot alignment is fixed at 8 for these exports (the value `drm build` lays
//! segments out with by default), so a C-side attach agrees with a Rust-side
//! publisher on the same layout without extra negotiation.
//!
//! REQ: REQ-CORE-107, REQ-CORE-102, REQ-CORE-103.

use core::ffi::c_char;
use core::ptr;
use std::time::Duration;

use drm_core::channel::attached::{AttachedChannel, BorrowOutcome};
use drm_core::channel::ccb::Expectation;
use drm_core::channel::lifecycle::{
    Consumer, LayoutSpec, Publisher, consumer_open_registered, publisher_open,
};
use drm_core::channel::{ReadOutcome, ReaderState};
use drm_core::hazard::{HazardWord, release_word};
use drm_core::shm::{FlockBackend, LockPaths, PosixShm, SegmentName, current_identity};
use drm_types::Status;

use crate::{drm_borrow_view, drm_status, zero_out};

/// Slot alignment these exports lay out and expect.
const SLOT_ALIGN: u64 = 8;
/// `mode` value: attach read-only as a consumer.
pub const MODE_CONSUMER: u8 = 0;
/// `mode` value: acquire publisher authority (single writer).
pub const MODE_PUBLISHER: u8 = 1;

/// Opaque attached-endpoint handle (opaque by design — REQ-BIND-004).
pub enum drm_attached {}

/// One outstanding token-held borrow on an attached consumer handle.
/// REQ: REQ-CORE-107, REQ-CORE-103.
struct OutstandingBorrow {
    token: u32,
    installed: u64,
    hazard: *const HazardWord,
    sequence: u64,
    ack: bool,
}

/// Live endpoint behind a `drm_attached` handle.
enum Endpoint {
    /// Holds segment authority for its lifetime.
    Publisher(Publisher),
    /// Read-only attachment plus the caller's cursor.
    Consumer {
        /// The validated attachment (may hold a claimed consumer record).
        consumer: Consumer,
        /// Copy-form cursor state for `drm_attached_read_next`, created on first
        /// use from the attachment's epoch.
        state: Option<ReaderState>,
        /// Claimed record index (`u32::MAX` when unregistered).
        record_index: u32,
        /// Outstanding zero-copy borrow, if any (one per consumer endpoint).
        borrow: Option<OutstandingBorrow>,
    },
}

struct AttachedBox {
    endpoint: Endpoint,
}

impl Drop for AttachedBox {
    fn drop(&mut self) {
        release_outstanding_borrow(&mut self.endpoint);
    }
}

/// Releases any outstanding token-held borrow (clears the exact hazard word and
/// applies a pending required-sequential acknowledgement).
/// REQ: REQ-CORE-107, REQ-CORE-103.
fn release_outstanding_borrow(endpoint: &mut Endpoint) {
    if let Endpoint::Consumer {
        consumer,
        record_index,
        borrow,
        ..
    } = endpoint
        && let Some(b) = borrow.take()
    {
        // SAFETY: hazard pointer has segment lifetime.
        release_word(unsafe { &*b.hazard }, b.installed);
        if b.ack
            && let Ok(channel) = AttachedChannel::derive(consumer.mapping(), &consumer.view)
        {
            let _ = channel.ack_record(*record_index, b.sequence);
        }
    }
}

/// Reads a NUL-terminated C string as UTF-8.
///
/// # Safety
/// `s` is null or NUL-terminated.
unsafe fn c_str(s: *const c_char) -> Result<&'static str, Status> {
    if s.is_null() {
        return Err(Status::InvalidArg);
    }
    // SAFETY: caller guarantees NUL termination.
    let bytes = unsafe { core::ffi::CStr::from_ptr(s) }.to_bytes();
    core::str::from_utf8(bytes).map_err(|_| Status::InvalidArg)
}

/// Copies a caller-provided 16-byte hash, or zeros when the pointer is null.
fn hash_arg(p: *const u8) -> [u8; 16] {
    let mut out = [0_u8; 16];
    if !p.is_null() {
        // SAFETY: contract — `p` addresses at least 16 readable bytes.
        let src = unsafe { core::slice::from_raw_parts(p, 16) };
        out.copy_from_slice(src);
    }
    out
}

/// The expectation both sides must agree on for a segment.
#[allow(clippy::too_many_arguments)]
fn expectation(
    topic: &str,
    schema_hash: [u8; 16],
    layout_hash: [u8; 16],
    topic_handle: u32,
    sample_max: u64,
    depth: u64,
    pool: u64,
    overflow_policy: u8,
    consumer_count: u32,
    required_count: u32,
    diagnostic_count: u32,
) -> Expectation {
    Expectation {
        schema_hash,
        layout_hash,
        topic_handle,
        topic_name: topic.to_string(),
        payload_capacity: sample_max,
        history_depth: depth,
        pool_size: pool,
        overflow_policy,
        consumer_count,
        required_count,
        diagnostic_count,
    }
}

/// Opens a segment as its publisher or as a read-only consumer.
///
/// `mode` selects `MODE_PUBLISHER` (acquires the segment's single-writer
/// authority; a second live publisher is refused with `DRM_ERR_PERMISSION`) or
/// `MODE_CONSUMER` (never creates; `timeout_ms` bounds the wait for the segment).
/// Both sides must pass the same `segment_name`, `topic_name`, hashes, handle, and
/// sizes, and the same `lock_dir` the publisher uses.
///
/// This entry point lays the payload pool out with `slot_align = 8`. A deployment
/// whose generated `slot_align` is smaller must use
/// [`drm_attached_open_aligned`] instead: the stride is part of the segment's
/// layout, so a publisher that assumes 8 creates a segment whose size no
/// deployment-configured consumer will accept.
/// REQ: REQ-CORE-107, REQ-CORE-102, REQ-CORE-104.
///
/// # Safety
/// Every pointer is null or valid for its documented length; `out` is writable.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_attached_open(
    segment_name: *const c_char,
    topic_name: *const c_char,
    lock_dir: *const c_char,
    schema_hash: *const u8,
    layout_hash: *const u8,
    topic_handle: u32,
    sample_max: u64,
    depth: u64,
    pool: u64,
    overflow_policy: u8,
    mode: u8,
    timeout_ms: u64,
    out: *mut *mut drm_attached,
) -> drm_status {
    // SAFETY: the caller contract is identical to this function's own.
    unsafe {
        open_impl(
            segment_name,
            topic_name,
            lock_dir,
            schema_hash,
            layout_hash,
            topic_handle,
            sample_max,
            depth,
            pool,
            overflow_policy,
            mode,
            timeout_ms,
            SLOT_ALIGN,
            1,
            0,
            0,
            0,
            out,
        )
    }
}

/// Opens a segment laid out with an explicit payload-slot alignment.
///
/// Identical to [`drm_attached_open`] except that the caller supplies the
/// deployment's `slot_align` (from the generated connection data) instead of the
/// fixed 8. A consumer passes it to validate the publisher's layout; a publisher
/// passes it to create the segment with the size its deployment declares. An
/// alignment of 0 means "use the fixed 8", so a caller that has no deployment
/// value behaves exactly like [`drm_attached_open`].
/// REQ: REQ-CORE-107, REQ-CORE-102, REQ-CORE-104.
///
/// # Safety
/// Every pointer is null or valid for its documented length; `out` is writable.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_attached_open_aligned(
    segment_name: *const c_char,
    topic_name: *const c_char,
    lock_dir: *const c_char,
    schema_hash: *const u8,
    layout_hash: *const u8,
    topic_handle: u32,
    sample_max: u64,
    depth: u64,
    pool: u64,
    overflow_policy: u8,
    mode: u8,
    timeout_ms: u64,
    slot_align: u64,
    out: *mut *mut drm_attached,
) -> drm_status {
    let align = if slot_align == 0 {
        SLOT_ALIGN
    } else {
        slot_align
    };
    // SAFETY: the caller contract is identical to this function's own.
    unsafe {
        open_impl(
            segment_name,
            topic_name,
            lock_dir,
            schema_hash,
            layout_hash,
            topic_handle,
            sample_max,
            depth,
            pool,
            overflow_policy,
            mode,
            timeout_ms,
            align,
            1,
            0,
            0,
            0,
            out,
        )
    }
}

/// Opens a segment with explicit registration/expectation counts and a consumer
/// record index (Phase 2 attached safety): publishers declare
/// `consumer_count`/`required_count`/`diagnostic_count`; consumers pass the same
/// counts and `record_index` (`< consumer_count`) to claim one mapped consumer
/// record. The claim's OS lock, hazard word, and acknowledgement floor are then
/// active for borrows, required-ack reads, and `reject` publish gating.
/// REQ: REQ-CORE-107, REQ-CORE-103, REQ-CORE-006.
///
/// # Safety
/// As [`drm_attached_open_aligned`]; `out` is writable.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_attached_open_configured(
    segment_name: *const c_char,
    topic_name: *const c_char,
    lock_dir: *const c_char,
    schema_hash: *const u8,
    layout_hash: *const u8,
    topic_handle: u32,
    sample_max: u64,
    depth: u64,
    pool: u64,
    overflow_policy: u8,
    mode: u8,
    timeout_ms: u64,
    slot_align: u64,
    consumer_count: u32,
    required_count: u32,
    diagnostic_count: u32,
    record_index: u32,
    out: *mut *mut drm_attached,
) -> drm_status {
    let align = if slot_align == 0 {
        SLOT_ALIGN
    } else {
        slot_align
    };
    // SAFETY: caller contract identical to this function's own.
    unsafe {
        open_impl(
            segment_name,
            topic_name,
            lock_dir,
            schema_hash,
            layout_hash,
            topic_handle,
            sample_max,
            depth,
            pool,
            overflow_policy,
            mode,
            timeout_ms,
            align,
            consumer_count,
            required_count,
            diagnostic_count,
            record_index,
            out,
        )
    }
}

/// Shared body of the two open entry points.
///
/// # Safety
/// As [`drm_attached_open`].
#[allow(clippy::too_many_arguments)]
unsafe fn open_impl(
    segment_name: *const c_char,
    topic_name: *const c_char,
    lock_dir: *const c_char,
    schema_hash: *const u8,
    layout_hash: *const u8,
    topic_handle: u32,
    sample_max: u64,
    depth: u64,
    pool: u64,
    overflow_policy: u8,
    mode: u8,
    timeout_ms: u64,
    slot_align: u64,
    consumer_count: u32,
    required_count: u32,
    diagnostic_count: u32,
    record_index: u32,
    out: *mut *mut drm_attached,
) -> drm_status {
    if let Err(status) = unsafe { zero_out(out) } {
        return status.code();
    }
    let opened = (|| -> Result<AttachedBox, Status> {
        // SAFETY: caller contract on the C strings.
        let segment = unsafe { c_str(segment_name) }?;
        let topic = unsafe { c_str(topic_name) }?;
        let lock_dir = unsafe { c_str(lock_dir) }?;
        let segment = SegmentName::new(segment).map_err(|_| Status::InvalidArg)?;
        let expected = expectation(
            topic,
            hash_arg(schema_hash),
            hash_arg(layout_hash),
            topic_handle,
            sample_max,
            depth,
            pool,
            overflow_policy,
            consumer_count,
            required_count,
            diagnostic_count,
        );
        let spec = LayoutSpec {
            flags: 0,
            slot_align,
        };
        match mode {
            MODE_PUBLISHER => {
                let locks = LockPaths::new(lock_dir);
                let publisher = publisher_open(
                    &PosixShm,
                    &FlockBackend,
                    &locks.publisher(topic_handle),
                    &segment,
                    topic.as_bytes(),
                    &expected,
                    &spec,
                )?;
                Ok(AttachedBox {
                    endpoint: Endpoint::Publisher(publisher),
                })
            }
            MODE_CONSUMER => {
                let wait = if timeout_ms == 0 {
                    None
                } else {
                    Some(Duration::from_millis(timeout_ms))
                };
                let locks = LockPaths::new(lock_dir);
                let consumer = consumer_open_registered(
                    &PosixShm,
                    &FlockBackend,
                    &locks.consumer(topic_handle, record_index),
                    &segment,
                    &expected,
                    &spec,
                    wait,
                    record_index,
                    current_identity(),
                )?;
                Ok(AttachedBox {
                    endpoint: Endpoint::Consumer {
                        consumer,
                        state: None,
                        record_index,
                        borrow: None,
                    },
                })
            }
            _ => Err(Status::InvalidArg),
        }
    })();
    match opened {
        Ok(handle) => {
            // SAFETY: `out` is non-null (checked by `zero_out`).
            unsafe { *out = Box::into_raw(Box::new(handle)).cast::<drm_attached>() };
            Status::Ok.code()
        }
        Err(status) => status.code(),
    }
}

/// Closes an attached endpoint. A double close is caller UB (I-A2).
/// REQ: REQ-CORE-107.
///
/// # Safety
/// `handle` is null or a handle from [`drm_attached_open`].
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_close(handle: *mut drm_attached) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — handle from `drm_attached_open`.
    let mut boxed = unsafe { Box::from_raw(handle.cast::<AttachedBox>()) };
    release_outstanding_borrow(&mut boxed.endpoint);
    if let Endpoint::Consumer { consumer, .. } = &mut boxed.endpoint {
        let _ = consumer.close_claim();
    }
    drop(boxed);
    Status::Ok.code()
}

/// Publishes through an attached publisher (copy form).
/// REQ: REQ-CORE-107, REQ-CORE-102.
///
/// `out_seq` is optional and receives the sequence the sample took.
///
/// # Safety
/// `handle` is live; `data` is null or points to `len` readable bytes.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_publish(
    handle: *mut drm_attached,
    data: *const u8,
    len: usize,
    out_seq: *mut u64,
) -> drm_status {
    if data.is_null() && len != 0 {
        return Status::InvalidArg.code();
    }
    if !out_seq.is_null() {
        // SAFETY: caller contract — writable.
        unsafe { ptr::write(out_seq, 0) };
    }
    // SAFETY: caller contract — `data` readable for `len`.
    let payload: &[u8] = if len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(data, len) }
    };
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — live handle.
    let boxed = unsafe { &*handle.cast::<AttachedBox>() };
    let Endpoint::Publisher(publisher) = &boxed.endpoint else {
        return Status::Permission.code();
    };
    let Ok(channel) = AttachedChannel::derive(publisher.mapping(), &publisher.view) else {
        return Status::InvalidData.code();
    };
    match channel.publish(payload) {
        Ok(seq) => {
            if !out_seq.is_null() {
                // SAFETY: caller contract — writable.
                unsafe { ptr::write(out_seq, seq) };
            }
            Status::Ok.code()
        }
        Err(status) => status.code(),
    }
}

/// Reads the newest committed sample into `buf` (copy form).
/// REQ: REQ-CORE-107, REQ-CORE-103.
///
/// # Safety
/// `handle` is live; `buf` is null or writable for `cap`; `out_len` is writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_read_latest(
    handle: *mut drm_attached,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> drm_status {
    if let Err(status) = unsafe { zero_out(out_len) } {
        return status.code();
    }
    if handle.is_null() || (buf.is_null() && cap != 0) {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable for `cap`.
    let dst: &mut [u8] = if cap == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(buf, cap) }
    };
    // SAFETY: caller contract — live handle.
    let boxed = unsafe { &mut *handle.cast::<AttachedBox>() };
    let Endpoint::Consumer {
        consumer,
        state,
        record_index,
        ..
    } = &mut boxed.endpoint
    else {
        return Status::Permission.code();
    };
    let Ok(channel) = AttachedChannel::derive(consumer.mapping(), &consumer.view) else {
        return Status::InvalidData.code();
    };
    let state = state.get_or_insert_with(|| channel.reader());
    match channel.read_latest_acked(state, Some(*record_index), dst) {
        Ok(ReadOutcome::Sample) => {
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out_len, dst.len()) };
            Status::Ok.code()
        }
        Ok(ReadOutcome::Empty) => Status::NoSample.code(),
        Ok(ReadOutcome::Gap { .. }) => Status::Gap.code(),
        Ok(ReadOutcome::WouldRetry) => Status::Retry.code(),
        Err(status) => status.code(),
    }
}

/// Reads the next sample after the consumer's cursor (copy form).
/// REQ: REQ-CORE-107, REQ-CORE-103.
///
/// `out_missed` is optional and receives the `Gap` count when the reader fell
/// behind the retained window.
///
/// # Safety
/// As [`drm_attached_read_latest`]; `out_missed` is null or writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_read_next(
    handle: *mut drm_attached,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
    out_missed: *mut u64,
) -> drm_status {
    if let Err(status) = unsafe { zero_out(out_len) } {
        return status.code();
    }
    if !out_missed.is_null() {
        // SAFETY: caller contract — writable.
        unsafe { ptr::write(out_missed, 0) };
    }
    if handle.is_null() || (buf.is_null() && cap != 0) {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable for `cap`.
    let dst: &mut [u8] = if cap == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(buf, cap) }
    };
    // SAFETY: caller contract — live handle.
    let boxed = unsafe { &mut *handle.cast::<AttachedBox>() };
    let Endpoint::Consumer {
        consumer,
        state,
        record_index,
        ..
    } = &mut boxed.endpoint
    else {
        return Status::Permission.code();
    };
    let Ok(channel) = AttachedChannel::derive(consumer.mapping(), &consumer.view) else {
        return Status::InvalidData.code();
    };
    let state = state.get_or_insert_with(|| channel.reader());
    match channel.read_next_acked(state, Some(*record_index), dst) {
        Ok(ReadOutcome::Sample) => {
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out_len, dst.len()) };
            Status::Ok.code()
        }
        Ok(ReadOutcome::Empty) => Status::NoSample.code(),
        Ok(ReadOutcome::Gap { missed }) => {
            if !out_missed.is_null() {
                // SAFETY: caller contract — writable.
                unsafe { ptr::write(out_missed, missed) };
            }
            Status::Gap.code()
        }
        Ok(ReadOutcome::WouldRetry) => Status::Retry.code(),
        Err(status) => status.code(),
    }
}

/// Zero-copy borrow of the newest committed sample through an attached consumer
/// handle (Phase 2 scoped borrow). `out` receives a [`drm_borrow_view`] whose
/// `data` is valid until [`drm_attached_borrow_release`] with the returned
/// `token` (or until the handle closes, which releases it).
/// REQ: REQ-CORE-107, REQ-CORE-103.
///
/// # Safety
/// `handle` is live; `out` is writable for one `drm_borrow_view`.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_borrow_latest(
    handle: *mut drm_attached,
    out: *mut drm_borrow_view,
) -> drm_status {
    if out.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe {
        ptr::write(
            out,
            drm_borrow_view {
                data: ptr::null(),
                len: 0,
                sequence: 0,
                token: 0,
            },
        );
    }
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — live handle.
    let boxed = unsafe { &mut *handle.cast::<AttachedBox>() };
    let Endpoint::Consumer {
        consumer,
        state,
        record_index,
        borrow,
    } = &mut boxed.endpoint
    else {
        return Status::Permission.code();
    };
    if borrow.is_some() {
        return Status::Busy.code();
    }
    let Ok(channel) = AttachedChannel::derive(consumer.mapping(), &consumer.view) else {
        return Status::InvalidData.code();
    };
    let Some(record) = consumer.record(*record_index) else {
        return Status::InvalidData.code();
    };
    let state = state.get_or_insert_with(|| channel.reader());
    match channel.borrow_latest(record, state) {
        Ok(Some(b)) => {
            let view = drm_borrow_view {
                data: b.data.as_ptr().cast::<core::ffi::c_void>(),
                len: b.data.len(),
                sequence: b.sequence,
                token: 1,
            };
            let sequence = b.sequence;
            let (installed, hazard) = b.into_raw();
            *borrow = Some(OutstandingBorrow {
                token: 1,
                installed,
                hazard,
                sequence,
                ack: false,
            });
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out, view) };
            Status::Ok.code()
        }
        Ok(None) => Status::NoSample.code(),
        Err(status) => status.code(),
    }
}

/// Zero-copy sequential borrow after the consumer's cursor. On `DRM_OK`, `out`
/// receives a [`drm_borrow_view`] valid until [`drm_attached_borrow_release`];
/// `out_missed` is optional and receives a gap count on `DRM_ERR_GAP`.
/// REQ: REQ-CORE-107, REQ-CORE-103, REQ-CORE-001.
///
/// # Safety
/// As [`drm_attached_borrow_latest`]; `out_missed` is null or writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_borrow_next(
    handle: *mut drm_attached,
    out: *mut drm_borrow_view,
    out_missed: *mut u64,
) -> drm_status {
    if out.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe {
        ptr::write(
            out,
            drm_borrow_view {
                data: ptr::null(),
                len: 0,
                sequence: 0,
                token: 0,
            },
        );
    }
    if !out_missed.is_null() {
        // SAFETY: caller contract — writable.
        unsafe { ptr::write(out_missed, 0) };
    }
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — live handle.
    let boxed = unsafe { &mut *handle.cast::<AttachedBox>() };
    let Endpoint::Consumer {
        consumer,
        state,
        record_index,
        borrow,
    } = &mut boxed.endpoint
    else {
        return Status::Permission.code();
    };
    if borrow.is_some() {
        return Status::Busy.code();
    }
    let Ok(channel) = AttachedChannel::derive(consumer.mapping(), &consumer.view) else {
        return Status::InvalidData.code();
    };
    let Some(record) = consumer.record(*record_index) else {
        return Status::InvalidData.code();
    };
    let state = state.get_or_insert_with(|| channel.reader());
    match channel.borrow_next(record, *record_index, state) {
        Ok(BorrowOutcome::Sample(b)) => {
            let view = drm_borrow_view {
                data: b.data.as_ptr().cast::<core::ffi::c_void>(),
                len: b.data.len(),
                sequence: b.sequence,
                token: 1,
            };
            let sequence = b.sequence;
            let (installed, hazard) = b.into_raw();
            *borrow = Some(OutstandingBorrow {
                token: 1,
                installed,
                hazard,
                sequence,
                ack: true,
            });
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out, view) };
            Status::Ok.code()
        }
        Ok(BorrowOutcome::Empty) => Status::NoSample.code(),
        Ok(BorrowOutcome::Gap { missed }) => {
            if !out_missed.is_null() {
                // SAFETY: caller contract — writable.
                unsafe { ptr::write(out_missed, missed) };
            }
            Status::Gap.code()
        }
        Ok(BorrowOutcome::WouldRetry) => Status::Retry.code(),
        Err(status) => status.code(),
    }
}

/// Releases a token-held attached borrow (clears the exact hazard word and
/// applies a pending required-sequential acknowledgement).
/// REQ: REQ-CORE-107, REQ-CORE-103.
///
/// # Safety
/// `handle` is live; `token` must be the token from the matching borrow call.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_attached_borrow_release(
    handle: *mut drm_attached,
    token: u32,
) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — live handle.
    let boxed = unsafe { &mut *handle.cast::<AttachedBox>() };
    let Endpoint::Consumer {
        consumer,
        record_index,
        borrow,
        ..
    } = &mut boxed.endpoint
    else {
        return Status::Permission.code();
    };
    let Some(b) = borrow.as_ref() else {
        return Status::InvalidBorrow.code();
    };
    if b.token != token {
        return Status::InvalidBorrow.code();
    }
    let Some(b) = borrow.take() else {
        return Status::InvalidBorrow.code();
    };
    // SAFETY: hazard pointer has segment lifetime.
    release_word(unsafe { &*b.hazard }, b.installed);
    if b.ack
        && let Ok(channel) = AttachedChannel::derive(consumer.mapping(), &consumer.view)
    {
        let _ = channel.ack_record(*record_index, b.sequence);
    }
    Status::Ok.code()
}
