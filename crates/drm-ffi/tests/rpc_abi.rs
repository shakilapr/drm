//! C ABI RPC service/action tests (ADR-0009).
//! REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-012, REQ-OPS-022, REQ-CORE-107.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::similar_names
)]

use core::ffi::{c_char, c_void};

use drm_ffi::rpc::{
    drm_rpc_call, drm_rpc_client, drm_rpc_client_close, drm_rpc_client_open, drm_rpc_handler_fn,
    drm_rpc_server, drm_rpc_server_close, drm_rpc_server_open, drm_rpc_server_step,
    drm_rpc_topic_config,
};
use drm_types::Status;

fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).expect("cstr")
}

unsafe extern "C" fn echo_handler(
    _user: *mut c_void,
    req: *const u8,
    req_len: usize,
    resp: *mut u8,
    resp_cap: usize,
    out_len: *mut usize,
) -> i32 {
    if req_len + 1 > resp_cap {
        return Status::InvalidArg.code();
    }
    // Echo the request with a trailing byte so the response differs in length.
    // SAFETY: caller guarantees req/resp/out_len validity.
    unsafe {
        std::ptr::copy_nonoverlapping(req, resp, req_len);
        *resp.add(req_len) = 0x7F;
        *out_len = req_len + 1;
    }
    Status::Ok.code()
}

#[test]
#[allow(clippy::too_many_lines)]
fn rpc_abi_service_round_trip() {
    let lock_dir = std::env::temp_dir().join(format!("drm-rpc-abi-{}", std::process::id()));
    std::fs::create_dir_all(&lock_dir).expect("lock dir");
    let base_id = (u64::from(std::process::id()) % 1000) + 500;
    let names: Vec<String> = (0..3)
        .map(|i| format!("/drm.rpc.abi.{}.{i}", std::process::id()))
        .collect();
    let topics = ["bridge/req", "bridge/cancel", "bridge/event"];
    let handles = [base_id, base_id + 1, base_id + 2];
    let hashes = [7_u8; 16];

    // Pre-create all three segments so server/client opens never deadlock on
    // wait-for-publisher; each is immediately closed (segment persists).
    {
        use drm_core::channel::ccb::Expectation;
        use drm_core::channel::lifecycle::{LayoutSpec, publisher_open};
        use drm_core::shm::{FlockBackend, LockPaths, PosixShm, SegmentName, ShmBackend};
        let locks = LockPaths::new(lock_dir.to_str().expect("utf8"));
        for i in 0..3 {
            let seg = SegmentName::new(&names[i]).expect("segment");
            let _ = PosixShm.unlink(&seg);
            let exp = Expectation {
                schema_hash: hashes,
                layout_hash: hashes,
                topic_handle: u32::try_from(handles[i]).unwrap(),
                topic_name: topics[i].to_string(),
                payload_capacity: 256,
                history_depth: 8,
                pool_size: 16,
                overflow_policy: 0,
                consumer_count: 1,
                required_count: 0,
                diagnostic_count: 0,
            };
            let spec = LayoutSpec {
                flags: 0,
                slot_align: 8,
            };
            let p = publisher_open(
                &PosixShm,
                &FlockBackend,
                &locks.publisher(u32::try_from(handles[i]).unwrap()),
                &seg,
                topics[i].as_bytes(),
                &exp,
                &spec,
            )
            .expect("precreate publisher");
            drop(p);
        }
    }

    let seg_c = [cstr(&names[0]), cstr(&names[1]), cstr(&names[2])];
    let top_c = [cstr(topics[0]), cstr(topics[1]), cstr(topics[2])];
    let lock_c = cstr(lock_dir.to_str().expect("utf8"));
    let make_cfg = |i: usize| drm_rpc_topic_config {
        segment_name: seg_c[i].as_ptr(),
        topic_name: top_c[i].as_ptr(),
        lock_dir: lock_c.as_ptr(),
        schema_hash: hashes.as_ptr(),
        layout_hash: hashes.as_ptr(),
        topic_handle: u32::try_from(handles[i]).unwrap(),
        sample_max: 256,
        depth: 8,
        pool: 16,
        overflow_policy: 0,
        timeout_ms: 500,
        slot_align: 8,
    };
    let cfg = [make_cfg(0), make_cfg(1), make_cfg(2)];

    let mut server: *mut drm_rpc_server = std::ptr::null_mut();
    let handler: drm_rpc_handler_fn = Some(echo_handler);
    // SAFETY: valid configs and handler.
    let rc = unsafe {
        drm_rpc_server_open(
            &raw const cfg[0],
            &raw const cfg[1],
            &raw const cfg[2],
            9,
            4,
            handler,
            std::ptr::null_mut(),
            &raw mut server,
        )
    };
    assert_eq!(rc, Status::Ok.code(), "server_open");
    assert!(!server.is_null());

    let mut client: *mut drm_rpc_client = std::ptr::null_mut();
    // SAFETY: valid configs.
    let rc = unsafe {
        drm_rpc_client_open(
            &raw const cfg[0],
            &raw const cfg[1],
            &raw const cfg[2],
            9,
            1234,
            4,
            &raw mut client,
        )
    };
    assert_eq!(rc, Status::Ok.code(), "client_open");
    assert!(!client.is_null());

    let req = b"hello-rpc";
    let mut resp = [0u8; 256];
    let mut out_len = 0usize;
    // SAFETY: live handles and valid buffers; co-located server is advanced.
    let rc = unsafe {
        drm_rpc_call(
            client,
            server,
            req.as_ptr(),
            req.len(),
            resp.as_mut_ptr(),
            resp.len(),
            &raw mut out_len,
            5_000_000,
            1_000,
            64,
        )
    };
    assert_eq!(rc, Status::Ok.code(), "call");
    assert_eq!(out_len, req.len() + 1);
    assert_eq!(&resp[..req.len()], req);
    assert_eq!(resp[req.len()], 0x7F);

    // Small response buffer is refused with the needed length reported.
    let mut small = [0u8; 2];
    // SAFETY: live handles; intentionally small buffer.
    let rc = unsafe {
        drm_rpc_call(
            client,
            server,
            req.as_ptr(),
            req.len(),
            small.as_mut_ptr(),
            small.len(),
            &raw mut out_len,
            5_000_000,
            1_000,
            64,
        )
    };
    assert_eq!(rc, Status::InvalidArg.code());
    assert_eq!(out_len, req.len() + 1);

    // A second call reuses the client session and correlation counter.
    let mut out2 = 0usize;
    // SAFETY: live handles.
    let rc = unsafe {
        drm_rpc_call(
            client,
            server,
            b"second".as_ptr(),
            6,
            resp.as_mut_ptr(),
            resp.len(),
            &raw mut out2,
            5_000_000,
            2_000,
            64,
        )
    };
    assert_eq!(rc, Status::Ok.code(), "second call");
    assert_eq!(out2, 7);
    assert_eq!(&resp[..6], b"second");

    // Manual server step is a no-op once the queue is drained.
    let mut ran = 0u32;
    // SAFETY: live handle.
    let rc = unsafe { drm_rpc_server_step(server, 3_000, &raw mut ran) };
    assert_eq!(rc, Status::Ok.code());
    assert_eq!(ran, 0);

    // SAFETY: live handles; null is rejected.
    assert_eq!(unsafe { drm_rpc_client_close(client) }, Status::Ok.code());
    assert_eq!(unsafe { drm_rpc_server_close(server) }, Status::Ok.code());
    // SAFETY: null close.
    assert_eq!(
        unsafe { drm_rpc_server_close(std::ptr::null_mut()) },
        Status::InvalidArg.code()
    );
    let _ = core::ptr::null::<c_char>();

    let _ = std::fs::remove_dir_all(&lock_dir);
    {
        use drm_core::shm::{PosixShm, SegmentName, ShmBackend};
        for name in &names {
            if let Ok(seg) = SegmentName::new(name) {
                let _ = PosixShm.unlink(&seg);
            }
        }
    }
}
