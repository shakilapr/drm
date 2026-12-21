//! C ABI exports for request/response services and actions (ADR-0009).
//!
//! One opaque client/server wraps `drm_rpc` over owning attached topics
//! (`OwnedAttachedTopic`), so a C/C++ bridge or binding gets the same
//! correlation, deadline, cancellation, admission, and outbox invariants as the
//! in-process Rust API. Handles own their segments and close symmetrically.
//!
//! REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-012, REQ-OPS-022, REQ-OPS-024,
//! REQ-CORE-107.

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_void};
use core::ptr;

use drm_core::channel::ccb::Expectation;
use drm_core::channel::lifecycle::{LayoutSpec, consumer_open, publisher_open};
use drm_core::channel::owned::OwnedAttachedTopic;
use drm_core::shm::{FlockBackend, LockPaths, PosixShm, SegmentName};
use drm_rpc::action::{ActionContext, ActionState, Phase};
use drm_rpc::client::{CallConfig, RpcClient};
use drm_rpc::server::{ClientLink, RpcServer, UnaryService};
use drm_rpc::{RpcError, RpcTopic};
use drm_types::Status;

use crate::drm_status;

/// Declared attached topic used by one RPC endpoint.
/// REQ: REQ-CORE-107.
#[repr(C)]
pub struct drm_rpc_topic_config {
    /// Shared-memory segment name.
    pub segment_name: *const c_char,
    /// Topic name (expected by both sides).
    pub topic_name: *const c_char,
    /// Lock directory for publisher/consumer authority.
    pub lock_dir: *const c_char,
    /// 16-byte schema hash.
    pub schema_hash: *const u8,
    /// 16-byte layout hash.
    pub layout_hash: *const u8,
    /// Synthetic topic handle.
    pub topic_handle: u32,
    /// Payload capacity in bytes.
    pub sample_max: u64,
    /// History depth.
    pub depth: u64,
    /// Payload pool size.
    pub pool: u64,
    /// Overflow policy (0 overwrite, 1 reject).
    pub overflow_policy: u8,
    /// Consumer attach timeout in milliseconds.
    pub timeout_ms: u64,
    /// Payload-slot alignment (0 = fixed 8).
    pub slot_align: u64,
}

/// Opaque RPC client handle. REQ: REQ-OPS-012.
pub enum drm_rpc_client {}

/// Opaque RPC server handle. REQ: REQ-OPS-010.
pub enum drm_rpc_server {}

/// C unary-service callback: read request bytes, write response bytes into
/// `resp` (capacity `resp_cap`), set `out_len`, return a `drm_status` code.
/// REQ: REQ-OPS-010.
pub type drm_rpc_handler_fn = Option<
    unsafe extern "C" fn(
        user: *mut c_void,
        req: *const u8,
        req_len: usize,
        resp: *mut u8,
        resp_cap: usize,
        out_len: *mut usize,
    ) -> drm_status,
>;

/// C progress callback: advisory `Progress` payload bytes; valid only for the
/// duration of the call. REQ: REQ-OPS-010, REQ-OPS-022.
pub type drm_rpc_progress_fn =
    Option<unsafe extern "C" fn(user: *mut c_void, payload: *const u8, len: usize)>;

/// C action phase callback: advances the owned action state in place
/// (`state_len` in/out, capacity `state_cap`), returns a `drm_status` code.
/// REQ: REQ-OPS-010, REQ-OPS-011.
pub type drm_rpc_action_phase_fn = Option<
    unsafe extern "C" fn(
        user: *mut c_void,
        phase_index: u32,
        state: *mut u8,
        state_len: *mut usize,
        state_cap: usize,
        cancel_requested: u8,
    ) -> drm_status,
>;

struct ClientBox {
    client: RpcClient<'static>,
}

struct ServerBox {
    server: RpcServer<'static, CService>,
    action_ctx: Option<Box<ActionCallback>>,
}

struct ActionCallback {
    phase: unsafe extern "C" fn(*mut c_void, u32, *mut u8, *mut usize, usize, u8) -> i32,
    user: *mut c_void,
}

thread_local! {
    static ACTIVE_ACTION: Cell<*mut ActionCallback> = const { Cell::new(core::ptr::null_mut()) };
}

enum ServiceImpl {
    Unary {
        handler:
            unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut u8, usize, *mut usize) -> i32,
        user: *mut c_void,
        resp_cap: usize,
    },
    Action {
        phase_count: usize,
    },
}

struct CService {
    imp: ServiceImpl,
}

impl CService {
    fn unary(
        handler: unsafe extern "C" fn(
            *mut c_void,
            *const u8,
            usize,
            *mut u8,
            usize,
            *mut usize,
        ) -> i32,
        user: *mut c_void,
        resp_cap: usize,
    ) -> Self {
        Self {
            imp: ServiceImpl::Unary {
                handler,
                user,
                resp_cap,
            },
        }
    }
}

impl UnaryService for CService {
    fn handle(&mut self, request: &[u8]) -> (Status, Vec<u8>) {
        let ServiceImpl::Unary {
            handler,
            user,
            resp_cap,
        } = &self.imp
        else {
            return (Status::Ok, Vec::new());
        };
        let mut resp = vec![0_u8; *resp_cap];
        let mut out_len = 0_usize;
        // SAFETY: `handler` is a caller-supplied C function pointer; buffers are
        // valid for their lengths; `user` is the caller's opaque context.
        let code = unsafe {
            (*handler)(
                *user,
                request.as_ptr(),
                request.len(),
                resp.as_mut_ptr(),
                resp.len(),
                &raw mut out_len,
            )
        };
        let status = Status::from_code(code).unwrap_or(Status::InvalidData);
        if status != Status::Ok {
            return (status, Vec::new());
        }
        let used = out_len.min(resp.len());
        resp.truncate(used);
        (Status::Ok, resp)
    }

    fn action(&self, _request: &[u8]) -> Option<&'static [Phase]> {
        match self.imp {
            ServiceImpl::Action { phase_count } => Some(&ACTION_PHASES[..phase_count]),
            ServiceImpl::Unary { .. } => None,
        }
    }

    fn progress(&self, state: &ActionState) -> Vec<u8> {
        state.scratch().to_vec()
    }

    fn finish(&self, state: &ActionState) -> Vec<u8> {
        state.scratch().to_vec()
    }
}

const ACTION_STATE_CAP: usize = 65_536;

fn run_action_phase(idx: usize, state: &mut ActionState, ctx: &ActionContext) -> Status {
    let ptr = ACTIVE_ACTION.with(Cell::get);
    if ptr.is_null() {
        return Status::InvalidData;
    }
    // SAFETY: the pointer is set by `advance_server` for the duration of the
    // worker step on this thread and points to a live ActionCallback.
    let cb = unsafe { &*ptr };
    let mut buf = vec![0_u8; ACTION_STATE_CAP];
    let mut len = state.scratch().len().min(ACTION_STATE_CAP);
    buf[..len].copy_from_slice(&state.scratch()[..len]);
    let cancel = u8::from(ctx.cancelled());
    // SAFETY: callback pointer/user supplied by caller; buffers valid.
    let code = unsafe {
        (cb.phase)(
            cb.user,
            u32::try_from(idx).unwrap_or(u32::MAX),
            buf.as_mut_ptr(),
            &raw mut len,
            buf.len(),
            cancel,
        )
    };
    let status = Status::from_code(code).unwrap_or(Status::InvalidData);
    let used = len.min(ACTION_STATE_CAP);
    let scratch = state.scratch_mut();
    scratch.clear();
    scratch.extend_from_slice(&buf[..used]);
    status
}

fn ph0(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(0, s, c)
}
fn ph1(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(1, s, c)
}
fn ph2(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(2, s, c)
}
fn ph3(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(3, s, c)
}
fn ph4(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(4, s, c)
}
fn ph5(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(5, s, c)
}
fn ph6(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(6, s, c)
}
fn ph7(s: &mut ActionState, c: &ActionContext) -> Status {
    run_action_phase(7, s, c)
}

static ACTION_PHASES: [Phase; 8] = [
    Phase {
        expected_max_duration_ns: 0,
        execute: ph0,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph1,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph2,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph3,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph4,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph5,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph6,
    },
    Phase {
        expected_max_duration_ns: 0,
        execute: ph7,
    },
];

/// Reads a NUL-terminated C string as UTF-8.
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

fn hash_arg(p: *const u8) -> [u8; 16] {
    let mut out = [0_u8; 16];
    if !p.is_null() {
        // SAFETY: caller contract — 16 readable bytes.
        let src = unsafe { core::slice::from_raw_parts(p, 16) };
        out.copy_from_slice(src);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn expectation(
    cfg: &drm_rpc_topic_config,
    topic: &str,
    schema_hash: [u8; 16],
    layout_hash: [u8; 16],
) -> Expectation {
    Expectation {
        schema_hash,
        layout_hash,
        topic_handle: cfg.topic_handle,
        topic_name: topic.to_string(),
        payload_capacity: cfg.sample_max,
        history_depth: cfg.depth,
        pool_size: cfg.pool,
        overflow_policy: cfg.overflow_policy,
        consumer_count: 1,
        required_count: 0,
        diagnostic_count: 0,
    }
}

/// Opens one attached publisher topic (client request/cancel, server event).
///
/// # Safety
/// `cfg` and its pointers follow the C ABI contract.
unsafe fn open_publisher(cfg: &drm_rpc_topic_config) -> Result<OwnedAttachedTopic, Status> {
    // SAFETY: caller contract on strings/hashes.
    let segment = unsafe { c_str(cfg.segment_name) }?;
    // SAFETY: caller contract on strings.
    let topic = unsafe { c_str(cfg.topic_name) }?;
    // SAFETY: caller contract on strings.
    let lock_dir = unsafe { c_str(cfg.lock_dir) }?;
    let segment = SegmentName::new(segment).map_err(|_| Status::InvalidArg)?;
    let align = if cfg.slot_align == 0 {
        8
    } else {
        cfg.slot_align
    };
    let expected = expectation(
        cfg,
        topic,
        hash_arg(cfg.schema_hash),
        hash_arg(cfg.layout_hash),
    );
    let spec = LayoutSpec {
        flags: 0,
        slot_align: align,
    };
    let locks = LockPaths::new(lock_dir);
    let publisher = publisher_open(
        &PosixShm,
        &FlockBackend,
        &locks.publisher(cfg.topic_handle),
        &segment,
        topic.as_bytes(),
        &expected,
        &spec,
    )?;
    Ok(OwnedAttachedTopic::publisher(publisher, align))
}

/// Opens one attached consumer topic (server request/cancel, client event).
///
/// # Safety
/// `cfg` and its pointers follow the C ABI contract.
unsafe fn open_consumer(cfg: &drm_rpc_topic_config) -> Result<OwnedAttachedTopic, Status> {
    // SAFETY: caller contract on strings/hashes.
    let segment = unsafe { c_str(cfg.segment_name) }?;
    // SAFETY: caller contract on strings.
    let topic = unsafe { c_str(cfg.topic_name) }?;
    let segment = SegmentName::new(segment).map_err(|_| Status::InvalidArg)?;
    let align = if cfg.slot_align == 0 {
        8
    } else {
        cfg.slot_align
    };
    let expected = expectation(
        cfg,
        topic,
        hash_arg(cfg.schema_hash),
        hash_arg(cfg.layout_hash),
    );
    let spec = LayoutSpec {
        flags: 0,
        slot_align: align,
    };
    let wait = if cfg.timeout_ms == 0 {
        None
    } else {
        Some(std::time::Duration::from_millis(cfg.timeout_ms))
    };
    let consumer = consumer_open(&PosixShm, &segment, &expected, &spec, wait)?;
    Ok(OwnedAttachedTopic::consumer(consumer, align))
}

fn rpc_status(err: &RpcError) -> Status {
    match err {
        RpcError::Status(s) => *s,
        RpcError::Timeout | RpcError::Busy => Status::Busy,
        RpcError::PeerRestarted => Status::Stale,
        RpcError::SequenceExhausted => Status::SequenceExhausted,
        RpcError::InvalidOrder => Status::InvalidData,
        RpcError::Remote { status, .. } => *status,
    }
}

/// Opens an RPC client over three attached topics: `request` and `cancel` are
/// publishers (client → server), `event` is a consumer (server → client).
/// REQ: REQ-OPS-012, REQ-OPS-013.
///
/// # Safety
/// Config pointers are valid; `out` is writable.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_rpc_client_open(
    request: *const drm_rpc_topic_config,
    cancel: *const drm_rpc_topic_config,
    event: *const drm_rpc_topic_config,
    client_id: u32,
    session_nonce: u64,
    max_in_flight: u32,
    out: *mut *mut drm_rpc_client,
) -> drm_status {
    if request.is_null() || cancel.is_null() || event.is_null() || out.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable out-param.
    unsafe { ptr::write(out, ptr::null_mut()) };
    // SAFETY: caller contract — config structs readable for one call.
    let (request, cancel, event) = unsafe { (&*request, &*cancel, &*event) };
    let req_topic = match unsafe { open_publisher(request) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let cancel_topic = match unsafe { open_publisher(cancel) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let event_topic = match unsafe { open_consumer(event) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let max_in_flight = usize::try_from(max_in_flight).unwrap_or(0);
    let client = match RpcClient::new(
        client_id,
        session_nonce,
        req_topic,
        cancel_topic,
        event_topic,
        max_in_flight,
    ) {
        Ok(c) => c,
        Err(e) => return rpc_status(&e).code(),
    };
    let boxed = Box::new(ClientBox { client });
    // SAFETY: `out` non-null.
    unsafe { ptr::write(out, Box::into_raw(boxed).cast::<drm_rpc_client>()) };
    Status::Ok.code()
}

/// Closes an RPC client handle. Null ⇒ `InvalidArg`.
/// REQ: REQ-OPS-012.
///
/// # Safety
/// `handle` is null or from [`drm_rpc_client_open`].
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_rpc_client_close(handle: *mut drm_rpc_client) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — handle from open.
    drop(unsafe { Box::from_raw(handle.cast::<ClientBox>()) });
    Status::Ok.code()
}

/// Performs one synchronous call. `server` is optional: when non-null, a
/// co-located server is advanced during the call (single-process tests/bridge);
/// remote servers pass null. Response bytes are copied into `resp`; if `cap` is
/// too small the needed length is written to `out_len` and `InvalidArg` is
/// returned. `timeout_ns == 0` means no deadline.
/// REQ: REQ-OPS-012, REQ-OPS-023.
///
/// # Safety
/// `handle` is live; `req` readable for `req_len`; `resp` writable for `cap`;
/// `out_len` writable; `server` null or live.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_rpc_call(
    handle: *mut drm_rpc_client,
    server: *mut drm_rpc_server,
    req: *const u8,
    req_len: usize,
    resp: *mut u8,
    cap: usize,
    out_len: *mut usize,
    timeout_ns: u64,
    now_ns: u64,
    max_iterations: u32,
) -> drm_status {
    if handle.is_null()
        || out_len.is_null()
        || (req.is_null() && req_len != 0)
        || (resp.is_null() && cap != 0)
    {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe { ptr::write(out_len, 0) };
    // SAFETY: caller contract — readable for req_len.
    let request: &[u8] = if req_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(req, req_len) }
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<ClientBox>() };
    let cfg = CallConfig {
        timeout_ns: (timeout_ns != 0).then_some(timeout_ns),
        now_ns,
        max_iterations,
    };
    let mut pump_server = || -> Result<(), RpcError> {
        if server.is_null() {
            return Ok(());
        }
        // SAFETY: caller contract — live server handle when non-null.
        let sb = unsafe { &mut *server.cast::<ServerBox>() };
        let _ = advance_server(sb, now_ns)?;
        Ok(())
    };
    match boxed.client.call(request, cfg, &mut pump_server) {
        Ok(bytes) => {
            if bytes.len() > cap {
                // SAFETY: caller contract — writable.
                unsafe { ptr::write(out_len, bytes.len()) };
                return Status::InvalidArg.code();
            }
            if !bytes.is_empty() {
                // SAFETY: caller contract — cap >= bytes.len().
                unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), resp, bytes.len()) };
            }
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out_len, bytes.len()) };
            Status::Ok.code()
        }
        Err(e) => rpc_status(&e).code(),
    }
}

/// Blocking RPC call that additionally invokes `progress` for each advisory
/// `Progress` payload observed while waiting for `Terminal`. `progress` is
/// null-or-valid; null discards progress. Same status/capacity rules as
/// `drm_rpc_call`. REQ: REQ-OPS-010, REQ-OPS-012, REQ-OPS-022.
///
/// # Safety
/// Pointers are valid; `progress` is null or a valid callback.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_rpc_call_progress(
    handle: *mut drm_rpc_client,
    server: *mut drm_rpc_server,
    req: *const u8,
    req_len: usize,
    resp: *mut u8,
    cap: usize,
    out_len: *mut usize,
    timeout_ns: u64,
    now_ns: u64,
    max_iterations: u32,
    progress: drm_rpc_progress_fn,
    progress_user: *mut c_void,
) -> drm_status {
    if handle.is_null()
        || out_len.is_null()
        || (req.is_null() && req_len != 0)
        || (resp.is_null() && cap != 0)
    {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe { ptr::write(out_len, 0) };
    // SAFETY: caller contract — readable for req_len.
    let request: &[u8] = if req_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(req, req_len) }
    };
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<ClientBox>() };
    let cfg = CallConfig {
        timeout_ns: (timeout_ns != 0).then_some(timeout_ns),
        now_ns,
        max_iterations,
    };
    let mut pump_server = || -> Result<(), RpcError> {
        if server.is_null() {
            return Ok(());
        }
        // SAFETY: caller contract — live server handle when non-null.
        let sb = unsafe { &mut *server.cast::<ServerBox>() };
        let _ = advance_server(sb, now_ns)?;
        Ok(())
    };
    let mut on_progress = |bytes: &[u8]| {
        if let Some(cb) = progress {
            // SAFETY: callback contract from caller; bytes live for the call.
            unsafe { cb(progress_user, bytes.as_ptr(), bytes.len()) };
        }
    };
    match boxed
        .client
        .call_with_progress(request, cfg, &mut pump_server, &mut on_progress)
    {
        Ok(bytes) => {
            if bytes.len() > cap {
                // SAFETY: caller contract — writable.
                unsafe { ptr::write(out_len, bytes.len()) };
                return Status::InvalidArg.code();
            }
            if !bytes.is_empty() {
                // SAFETY: caller contract — cap >= bytes.len().
                unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), resp, bytes.len()) };
            }
            // SAFETY: caller contract — writable.
            unsafe { ptr::write(out_len, bytes.len()) };
            Status::Ok.code()
        }
        Err(e) => rpc_status(&e).code(),
    }
}

/// Opens an RPC server for one client's `request`/`cancel` consumers and
/// `event` publisher. `handler` receives each admitted request; its returned
/// status becomes the terminal outcome. Null handler ⇒ `InvalidArg`.
/// REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-012.
///
/// # Safety
/// Config pointers are valid; `handler` is null or a valid callback; `out`
/// writable.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_rpc_server_open(
    request: *const drm_rpc_topic_config,
    cancel: *const drm_rpc_topic_config,
    event: *const drm_rpc_topic_config,
    client_id: u32,
    max_operations: u32,
    handler: drm_rpc_handler_fn,
    user: *mut c_void,
    out: *mut *mut drm_rpc_server,
) -> drm_status {
    if request.is_null()
        || cancel.is_null()
        || event.is_null()
        || out.is_null()
        || handler.is_none()
    {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe { ptr::write(out, ptr::null_mut()) };
    // SAFETY: caller contract — readable config structs.
    let (request, cancel, event) = unsafe { (&*request, &*cancel, &*event) };
    let req_topic = match unsafe { open_consumer(request) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let cancel_topic = match unsafe { open_consumer(cancel) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let event_topic = match unsafe { open_publisher(event) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let resp_cap = usize::try_from(event.sample_max).unwrap_or(0);
    let link = match ClientLink::new(client_id, req_topic, cancel_topic, event_topic) {
        Ok(l) => l,
        Err(s) => return s.code(),
    };
    let Some(handler) = handler else {
        return Status::InvalidArg.code();
    };
    let service = CService::unary(handler, user, resp_cap);
    let max_operations = usize::try_from(max_operations).unwrap_or(0);
    let server = match RpcServer::with_random_session(service, vec![link], max_operations) {
        Ok(s) => s,
        Err(e) => return rpc_status(&e).code(),
    };
    let boxed = Box::new(ServerBox {
        server,
        action_ctx: None,
    });
    // SAFETY: `out` non-null.
    unsafe { ptr::write(out, Box::into_raw(boxed).cast::<drm_rpc_server>()) };
    Status::Ok.code()
}

/// Opens an RPC action server for one client: same topics as
/// [`drm_rpc_server_open`], but each request runs `phase_count` declared phases
/// (`1..=8`), one per worker step; cancellation is observed at phase
/// boundaries. The phase callback advances the owned action state, and the
/// final state bytes become the terminal payload.
/// REQ: REQ-OPS-010, REQ-OPS-011.
///
/// # Safety
/// As [`drm_rpc_server_open`]; `phase` is null or a valid callback.
#[must_use]
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn drm_rpc_server_open_action(
    request: *const drm_rpc_topic_config,
    cancel: *const drm_rpc_topic_config,
    event: *const drm_rpc_topic_config,
    client_id: u32,
    max_operations: u32,
    phase_count: u32,
    phase: drm_rpc_action_phase_fn,
    user: *mut c_void,
    out: *mut *mut drm_rpc_server,
) -> drm_status {
    if request.is_null()
        || cancel.is_null()
        || event.is_null()
        || out.is_null()
        || phase.is_none()
        || !(1..=8).contains(&phase_count)
    {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — writable.
    unsafe { ptr::write(out, ptr::null_mut()) };
    // SAFETY: caller contract — readable config structs.
    let (request, cancel, event) = unsafe { (&*request, &*cancel, &*event) };
    let req_topic = match unsafe { open_consumer(request) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let cancel_topic = match unsafe { open_consumer(cancel) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let event_topic = match unsafe { open_publisher(event) } {
        Ok(t) => Box::new(t) as Box<dyn RpcTopic>,
        Err(s) => return s.code(),
    };
    let link = match ClientLink::new(client_id, req_topic, cancel_topic, event_topic) {
        Ok(l) => l,
        Err(s) => return s.code(),
    };
    let Some(phase) = phase else {
        return Status::InvalidArg.code();
    };
    let service = CService {
        imp: ServiceImpl::Action {
            phase_count: usize::try_from(phase_count).unwrap_or(0),
        },
    };
    let max_operations = usize::try_from(max_operations).unwrap_or(0);
    let server = match RpcServer::with_random_session(service, vec![link], max_operations) {
        Ok(s) => s,
        Err(e) => return rpc_status(&e).code(),
    };
    let boxed = Box::new(ServerBox {
        server,
        action_ctx: Some(Box::new(ActionCallback { phase, user })),
    });
    // SAFETY: `out` non-null.
    unsafe { ptr::write(out, Box::into_raw(boxed).cast::<drm_rpc_server>()) };
    Status::Ok.code()
}

fn advance_server(boxed: &mut ServerBox, now_ns: u64) -> Result<u32, RpcError> {
    let previous = ACTIVE_ACTION.with(|c| {
        let prev = c.get();
        c.set(
            boxed
                .action_ctx
                .as_deref()
                .map_or(core::ptr::null_mut(), |ctx| {
                    std::ptr::from_ref::<ActionCallback>(ctx).cast_mut()
                }),
        );
        prev
    });
    let result = boxed.server.serve_step(now_ns).map(|()| {
        let ran = boxed.server.run_workers();
        u32::try_from(ran).unwrap_or(u32::MAX)
    });
    ACTIVE_ACTION.with(|c| c.set(previous));
    result
}

/// Advances the server by one reactor/worker step; `out_ran` (optional)
/// receives the number of handlers executed.
/// REQ: REQ-OPS-010, REQ-OPS-022.
///
/// # Safety
/// `handle` is live; `out_ran` is null or writable.
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_rpc_server_step(
    handle: *mut drm_rpc_server,
    now_ns: u64,
    out_ran: *mut u32,
) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: live handle.
    let boxed = unsafe { &mut *handle.cast::<ServerBox>() };
    match advance_server(boxed, now_ns) {
        Ok(ran) => {
            if !out_ran.is_null() {
                // SAFETY: caller contract — writable.
                unsafe { ptr::write(out_ran, ran) };
            }
            Status::Ok.code()
        }
        Err(e) => rpc_status(&e).code(),
    }
}

/// Closes an RPC server handle. Null ⇒ `InvalidArg`.
/// REQ: REQ-OPS-010.
///
/// # Safety
/// `handle` is null or from [`drm_rpc_server_open`].
#[must_use]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_rpc_server_close(handle: *mut drm_rpc_server) -> drm_status {
    if handle.is_null() {
        return Status::InvalidArg.code();
    }
    // SAFETY: caller contract — handle from open.
    drop(unsafe { Box::from_raw(handle.cast::<ServerBox>()) });
    Status::Ok.code()
}
