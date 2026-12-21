/*
 * DRM C ABI — handwritten, single source of truth (ADR 0002).
 * REQ: REQ-BIND-007 (one status taxonomy mirrored 1:1 to C codes),
 * REQ-BIND-017 (fixed int32_t, explicit values, unknown codes safe),
 * REQ-BIND-004 (opaque handles; no raw cross-process pointers),
 * REQ-BIND-021 (opaque drm_context with explicit open/close lifecycle),
 * REQ-BIND-008 (access validation once at endpoint open).
 */
#ifndef DRM_DRM_H
#define DRM_DRM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ABI version: bump on layout change only; additions do not bump.
 * The status vocabulary below is complete for month 1 (work-plan M01W3-E4-T5);
 * new codes are appended with explicit values only (docs/spec/abi-policy.md). */
#define DRM_ABI_VERSION 0

typedef struct drm_context drm_context;     /* opaque deployment context */
typedef struct drm_publisher drm_publisher; /* opaque publisher endpoint */
typedef struct drm_consumer drm_consumer;   /* opaque consumer endpoint */
typedef struct drm_attached drm_attached;   /* opaque attached (SHM) endpoint */

/* Handle validity (REQ-BIND-004, ABI policy):
 * - Handles are opaque; a client never dereferences, copies semantics of, or
 *   synthesizes a handle value. Invalid (freed/foreign/NULL) handle input is a
 *   caller contract violation; only NULL is checked (non-null dangling stays
 *   caller UB and is never claimed detectable).
 * - A handle is valid from a successful open until its matching close call.
 *   Close is never concurrent with other calls on the same handle. A second
 *   close of an already-closed handle (double close) is caller UB — only NULL
 *   is checked; there is no handle-generation table and it is never claimed
 *   detectable.
 * - drm_context must be closed only after all endpoints derived from it.
 * - Views (drm_borrow_view / drm_write_view) are caller-owned structs whose
 *   data pointer validity is bounded by the matching release/commit/abort.
 */

/* Status: fixed int32_t — no C enum, so -fshort-enums cannot alter the ABI.
 * Append-only: explicit values forever; never renumbered, never reused.
 * No DRM_ERR_INTERNAL — fail-stop; OS/environment failures map to precise codes. */
enum {
    DRM_OK = 0,
    DRM_ERR_INVALID_ARG = -1,
    DRM_ERR_NOT_FOUND = -2,
    DRM_ERR_ALREADY_EXISTS = -3,
    DRM_ERR_PERMISSION = -4,
    DRM_ERR_QUEUE_FULL = -5,
    DRM_ERR_GAP = -6,
    DRM_ERR_STALE = -7,
    DRM_ERR_WRONG_ABI = -8,
    DRM_ERR_POOL_EXHAUSTED = -9,
    DRM_ERR_RETRY = -10,
    DRM_ERR_BUSY = -11,
    DRM_ERR_NO_SAMPLE = -12,
    DRM_ERR_INVALID_BORROW = -13,
    DRM_ERR_GENERATION_EXHAUSTED = -14,
    DRM_ERR_INVALID_DATA = -15,
    DRM_ERR_INVALID_CONFIG = -16,
    DRM_ERR_NOT_READY = -17,
    DRM_ERR_LOCK_FAILED = -18,
    DRM_ERR_SEQUENCE_EXHAUSTED = -19,
    DRM_ERR_EPOCH_EXHAUSTED = -20,
    DRM_ERR_RING_STAMP_EXHAUSTED = -21,
    DRM_ERR_NOT_IMPLEMENTED = -22
};

typedef int32_t drm_status; /* DRM_OK on success, one DRM_ERR_* otherwise */

/* Caller-owned borrow view; valid until drm_borrow_release(token). */
typedef struct drm_borrow_view {
    const void *data; /* points into the consumer's LOCAL mapping */
    size_t len;       /* committed canonical sample length (canon-codec) */
    uint64_t sequence;
    uint32_t token; /* opaque; 0 = invalid */
} drm_borrow_view;

/* Publisher loan view; valid until drm_write_commit / drm_write_abort. */
typedef struct drm_write_view {
    void *data;      /* slot start in the publisher's LOCAL mapping */
    size_t capacity; /* fixed topic size, else acquired request size */
    uint64_t sequence;
    uint32_t token; /* opaque; 0 = invalid */
} drm_write_view;

/* ABI probe; the canonical export is drm-ffi drm_abi_version. */
int32_t drm_abi_version(void);

/* Endpoint lifecycle (opaque handles only — REQ-BIND-004/021). Signatures are
 * fixed here; the drm-ffi bodies for open/close/publish/read/borrow are backed
 * in-process by a drm-core channel (cross-process SHM endpoints are a later
 * phase; see c-abi-surface.md §Functions). An export with no live hook yet
 * validates arguments and returns DRM_ERR_NOT_IMPLEMENTED, never a fabricated
 * handle. */
drm_status drm_context_open(const char *path, drm_context **out);
drm_status drm_context_close(drm_context *ctx);
drm_status drm_publisher_open(drm_context *ctx, uint32_t topic_id, drm_publisher **out);
drm_status drm_publisher_close(drm_publisher *publisher);
drm_status drm_consumer_open(drm_context *ctx, uint32_t topic_id, drm_consumer **out);
drm_status drm_consumer_close(drm_consumer *consumer);

/* Copy publish (REQ-BIND-006): the caller owns `data` for `len` bytes; `len`
 * must not exceed the topic sample size. */
drm_status drm_publish_copy(drm_publisher *publisher, const uint8_t *data, size_t len);

/* Copy reads (REQ-BIND-009): deliver into the caller-owned `buf`;
 * `*out_len` receives the written length (or the required size on a too-small
 * buffer). `drm_read_next` additionally reports a Gap count via `*out_missed`
 * (REQ-BIND-019). */
drm_status drm_read_latest(drm_consumer *consumer, uint8_t *buf, size_t cap, size_t *out_len);
drm_status drm_read_next(drm_consumer *consumer, uint8_t *buf, size_t cap, size_t *out_len,
                         uint64_t *out_missed);

/* Zero-copy borrow (REQ-BIND-003): at most one outstanding borrow per consumer;
 * release is explicit (no RAII in C) — double-release returns
 * DRM_ERR_INVALID_ARG. */
drm_status drm_borrow_latest(drm_consumer *consumer, drm_borrow_view *out);
drm_status drm_borrow_release(drm_consumer *consumer, uint32_t token);

/* --- Attached (cross-process shared-memory) data path --------------------- *
 * Append-only addition (REQ-CORE-107, ADR 0007, attached-data-path.md). Unlike
 * the endpoint group above these DO create/attach a real POSIX shared-memory
 * segment, so a second process can exchange topic samples with the first.
 *
 * Both sides must agree on segment_name, topic_name, lock_dir, the two hashes,
 * topic_handle, sample_max, depth, pool, and overflow_policy. The payload-slot
 * alignment is part of the segment layout: drm_attached_open fixes it at 8, and
 * drm_attached_open_aligned takes the deployment's `slot_align` (a topic of
 * `u8[<=N]` reports 4, so a bridge serving it must use the aligned form). `mode`
 * is DRM_ATTACHED_CONSUMER (read-only, never creates; timeout_ms bounds the
 * wait) or DRM_ATTACHED_PUBLISHER (acquires the single-writer authority; a
 * second live publisher returns DRM_ERR_PERMISSION, I-AT2). */
#define DRM_ATTACHED_CONSUMER ((uint8_t)0)
#define DRM_ATTACHED_PUBLISHER ((uint8_t)1)

drm_status drm_attached_open(const char *segment_name, const char *topic_name, const char *lock_dir,
                             const uint8_t *schema_hash, const uint8_t *layout_hash,
                             uint32_t topic_handle, uint64_t sample_max, uint64_t depth,
                             uint64_t pool, uint8_t overflow_policy, uint8_t mode,
                             uint64_t timeout_ms, drm_attached **out);

/* Same as drm_attached_open, but the payload-slot alignment is the deployment's
 * `slot_align` instead of the fixed 8. The stride is part of the segment layout,
 * so a publisher that assumes 8 creates a segment whose size a deployment-
 * configured consumer must refuse. `slot_align` 0 means "use the fixed 8".
 * Append-only addition (REQ-CORE-107); drm_attached_open keeps its shape. */
drm_status drm_attached_open_aligned(const char *segment_name, const char *topic_name,
                                     const char *lock_dir, const uint8_t *schema_hash,
                                     const uint8_t *layout_hash, uint32_t topic_handle,
                                     uint64_t sample_max, uint64_t depth, uint64_t pool,
                                     uint8_t overflow_policy, uint8_t mode, uint64_t timeout_ms,
                                     uint64_t slot_align, drm_attached **out);
drm_status drm_attached_close(drm_attached *handle);

/* Copy publish; `out_seq` (optional) receives the sequence the sample took. */
drm_status drm_attached_publish(drm_attached *handle, const uint8_t *data, size_t len,
                                uint64_t *out_seq);

/* Copy reads over the attachment; `*out_len` receives the payload length. Both
 * return DRM_ERR_NO_SAMPLE when nothing is committed yet and DRM_ERR_RETRY when
 * the bounded attempt budget is exhausted; `drm_attached_read_next` additionally
 * returns DRM_ERR_GAP with the missed count in `*out_missed` when the reader
 * fell behind the retained window. */
drm_status drm_attached_read_latest(drm_attached *handle, uint8_t *buf, size_t cap,
                                    size_t *out_len);
drm_status drm_attached_read_next(drm_attached *handle, uint8_t *buf, size_t cap, size_t *out_len,
                                  uint64_t *out_missed);

/* Attached safety (Phase 2): declare consumer/required/diagnostic counts and
 * claim one mapped consumer record (`record_index < consumer_count`). Consumers
 * use `record_index` for hazard-protected borrows and required-ack floors. */
drm_status drm_attached_open_configured(const char *segment_name, const char *topic_name,
                                        const char *lock_dir, const uint8_t *schema_hash,
                                        const uint8_t *layout_hash, uint32_t topic_handle,
                                        uint64_t sample_max, uint64_t depth, uint64_t pool,
                                        uint8_t overflow_policy, uint8_t mode, uint64_t timeout_ms,
                                        uint64_t slot_align, uint32_t consumer_count,
                                        uint32_t required_count, uint32_t diagnostic_count,
                                        uint32_t record_index, drm_attached **out);

/* Zero-copy borrow of the newest committed sample; `out` is valid until
 * drm_attached_borrow_release with the returned token (or handle close). */
drm_status drm_attached_borrow_latest(drm_attached *handle, drm_borrow_view *out);

/* Zero-copy sequential borrow after the consumer's cursor; `out_missed` is
 * optional and receives the gap count on DRM_ERR_GAP. */
drm_status drm_attached_borrow_next(drm_attached *handle, drm_borrow_view *out,
                                    uint64_t *out_missed);

/* Release a token-held attached borrow (clears its hazard word and applies a
 * pending required-sequential acknowledgement). */
drm_status drm_attached_borrow_release(drm_attached *handle, uint32_t token);

/* Spatial ↔ ROS 2 tf2 adapter (Phase 6). Opaque adapter over DRM Spatial;
 * clock domain codes: 0 host monotonic, 1 device (with device id), 2 PTP,
 * 3 GNSS, 4 sim/replay. */
typedef struct drm_spatial_adapter drm_spatial_adapter;
typedef struct drm_tf_sample {
    double translation[3];
    double rotation[4];
    uint64_t stamp_ns;
} drm_tf_sample;

drm_status drm_spatial_open(uint32_t edge_count, uint32_t stamp_domain, uint16_t stamp_device,
                            uint32_t stamp_epoch, uint32_t receive_domain,
                            uint16_t receive_device, uint32_t receive_epoch,
                            drm_spatial_adapter **out);
drm_status drm_spatial_close(drm_spatial_adapter *handle);
drm_status drm_spatial_register_static(drm_spatial_adapter *handle, const char *parent,
                                       const char *child, const double *translation,
                                       const double *rotation);
drm_status drm_spatial_register_dynamic(drm_spatial_adapter *handle, const char *parent,
                                        const char *child, uint32_t edge, const char *lock_dir,
                                        uint64_t node_id);
drm_status drm_spatial_apply_tf_message(drm_spatial_adapter *handle, const uint8_t *payload,
                                        size_t len, uint64_t receive_ns, uint32_t *out_accepted);
drm_status drm_spatial_export_latest(drm_spatial_adapter *handle, const char *target,
                                     const char *reference, uint64_t now_ns,
                                     drm_tf_sample *out);
drm_status drm_spatial_encode_tf_latest(drm_spatial_adapter *handle, const char *target,
                                        const char *reference, uint64_t now_ns, uint8_t *buf,
                                        size_t cap, size_t *out_len);
drm_status drm_spatial_encode_tf_static(drm_spatial_adapter *handle, uint8_t *buf, size_t cap,
                                        size_t *out_len);

/* RPC services/actions over attached topics (ADR-0009). A client opens
 * request/cancel publishers and one event consumer; a server opens the same
 * request/cancel topics as consumers and the event topic as publisher. */
typedef struct drm_rpc_client drm_rpc_client;
typedef struct drm_rpc_server drm_rpc_server;

typedef struct drm_rpc_topic_config {
    const char *segment_name;
    const char *topic_name;
    const char *lock_dir;
    const uint8_t *schema_hash;
    const uint8_t *layout_hash;
    uint32_t topic_handle;
    uint64_t sample_max;
    uint64_t depth;
    uint64_t pool;
    uint8_t overflow_policy;
    uint64_t timeout_ms;
    uint64_t slot_align;
} drm_rpc_topic_config;

/* Callback for one admitted unary request; writes response bytes into `resp`
 * (capacity `resp_cap`), sets `out_len`, returns a drm_status code. */
typedef drm_status (*drm_rpc_handler_fn)(void *user, const uint8_t *req, size_t req_len,
                                         uint8_t *resp, size_t resp_cap, size_t *out_len);

/* Advisory Progress callback for `drm_rpc_call_progress`; payload bytes are
 * valid only during the callback. */
typedef void (*drm_rpc_progress_fn)(void *user, const uint8_t *payload, size_t len);

/* Action phase callback: advances owned action state in place (`state_len`
 * in/out, capacity `state_cap`), returns a drm_status code. */
typedef drm_status (*drm_rpc_action_phase_fn)(void *user, uint32_t phase_index, uint8_t *state,
                                              size_t *state_len, size_t state_cap,
                                              uint8_t cancel_requested);

drm_status drm_rpc_client_open(const drm_rpc_topic_config *request,
                               const drm_rpc_topic_config *cancel,
                               const drm_rpc_topic_config *event, uint32_t client_id,
                               uint64_t session_nonce, uint32_t max_in_flight,
                               drm_rpc_client **out);
drm_status drm_rpc_client_close(drm_rpc_client *handle);
/* `server` may be NULL for a remote server; when non-NULL a co-located server
 * is advanced during the call. `timeout_ns == 0` means no deadline. */
drm_status drm_rpc_call(drm_rpc_client *handle, drm_rpc_server *server, const uint8_t *req,
                        size_t req_len, uint8_t *resp, size_t cap, size_t *out_len,
                        uint64_t timeout_ns, uint64_t now_ns, uint32_t max_iterations);
drm_status drm_rpc_call_progress(drm_rpc_client *handle, drm_rpc_server *server,
                                 const uint8_t *req, size_t req_len, uint8_t *resp, size_t cap,
                                 size_t *out_len, uint64_t timeout_ns, uint64_t now_ns,
                                 uint32_t max_iterations, drm_rpc_progress_fn progress,
                                 void *progress_user);
drm_status drm_rpc_server_open(const drm_rpc_topic_config *request,
                               const drm_rpc_topic_config *cancel,
                               const drm_rpc_topic_config *event, uint32_t client_id,
                               uint32_t max_operations, drm_rpc_handler_fn handler, void *user,
                               drm_rpc_server **out);
drm_status drm_rpc_server_open_action(const drm_rpc_topic_config *request,
                                      const drm_rpc_topic_config *cancel,
                                      const drm_rpc_topic_config *event, uint32_t client_id,
                                      uint32_t max_operations, uint32_t phase_count,
                                      drm_rpc_action_phase_fn phase, void *user,
                                      drm_rpc_server **out);
drm_status drm_rpc_server_step(drm_rpc_server *handle, uint64_t now_ns, uint32_t *out_ran);
drm_status drm_rpc_server_close(drm_rpc_server *handle);

#ifdef __cplusplus
}
#endif

#endif /* DRM_DRM_H */
