# ADR-0009: RPC services/actions in the C ABI over the attached transport

## Status

`accepted`
Date: 2026-12-21 · Deciders: E1 (runtime core), E2 (toolchain), E4 (bindings)

## Context and Problem Statement

`docs/spec/ros2-integration-plan.md` Phase 7 requires services and actions for
Nav2, MoveIt 2, `ros2_control`, and similar packages. `compatibility-issues.md`
item 3 records the structural gap: "No services or actions in the C ABI
(279 + 41 unreachable)". The ROS 2 bridge is C++ and can only call the canonical
C ABI in `drm-ffi`; the service/action engine (`drm-rpc`) is a Rust library over
in-process `drm_core::channel::Channel`.

Two properties block the existing layout:

1. `drm-rpc` is classified `ops`, and `xtask check-layering` forbids
   runtime→ops dependencies, so `drm-ffi` cannot expose it.
2. `drm-rpc` accepts `&Channel` only; a cross-process bridge needs the attached
   segment data path (`AttachedChannel`).

The 777 translated `.srv`/`.action` interface parts are unusable at runtime until
this is resolved. Topic transport is not service/action compatibility.

## Decision Drivers

- Architecture statement: services are correlated topics; one publisher per
  topic; no new core ring semantics (`I-RPC4`, `I-RPC5`).
- AGENTS.md #4 (single writer) and #5 (borrowed samples never retained by I/O).
- Append-only C ABI and a single `drm.h`; the bridge must not link a second
  ad-hoc protocol library.
- Layering must stay mechanical and non-circular.
- Testability: the decision must be provable by a two-process or bridge test,
  not review.

## Considered Options

- **A. Reclassify `drm-rpc` as Runtime, generalize its transport, expose it
  through `drm-ffi`** — chosen. `drm-rpc` is a runtime capability (it composes
  channels and adds no toolchain/ops responsibility). Introduce a small
  `RpcTopic` trait implemented by `Channel` and `AttachedChannel`; `drm-ffi`
  gains append-only `drm_rpc_*` exports. One C ABI, one service engine, no
  protocol duplication.
- **B. New facade cdylib `drm-rpc-ffi` depending on ops** — rejected: creates a
  second C ABI/header and forces every bridge/binding to link two libraries;
  `drm.h` would no longer be the single source of truth.
- **C. Duplicate request/response logic inside `drm-ffi`** — rejected: two RPC
  state machines drift, and cancellation/admission/outbox invariants would be
  reimplemented untested.
- **D. Topic-pair passthrough without `drm-rpc`** — rejected: it is not service
  compatibility (no correlation, deadlines, cancellation, admission, or
  server-session semantics) and contradicts architecture §drm-rpc.

## Decision Outcome

Chosen: **Option A**.

- Move `drm-rpc` from `ops` to `runtime` in `codebase.md` §2.1 and
  `xtask/src/layering.rs`. Its dependencies remain `drm-types` + `drm-core`, so
  the move only removes the artificial runtime→ops barrier.
- Add `drm-rpc::RpcTopic` (`sample_max`, `epoch`, `publish`, `read_next`) and
  implement it for `drm_core::channel::Channel` and
  `drm_core::channel::attached::AttachedChannel`. Existing `Channel` tests stay
  unchanged; an attached transport test proves the same client/server state
  machine over a segment.
- Add append-only `drm_rpc_*` exports to `drm-ffi`/`drm.h` for a client and a
  server over three attached endpoints (request, cancel, event), reusing the
  existing correlation, deadline, cancellation, admission, and outbox
  invariants. Actions use the same engine's phase machine; C callbacks are
  bounded and non-blocking.
- The ROS 2 bridge maps ROS services/actions to those DRM RPC topics; topic-only
  mappings remain unchanged (I-BR5 still refuses a service/action *type* as a
  message mapping).

### Positive Consequences

- Services/actions become reachable from C/C++/Python and from the ROS 2 bridge
  without a second protocol.
- The layering gate stays mechanical; `drm-rpc` gains one transport abstraction
  instead of a duplicate implementation.
- The service engine's invariants (`I-RPC1`–`I-RPC11`) apply to attached
  segments unchanged.

### Negative Consequences

- `drm-rpc`'s public constructors gain a transport parameter (source-compatible
  for `&Channel` callers through a trait object/coercion where possible).
- C ABI handles own their attached segments, so `drm_rpc_client_open` /
  `drm_rpc_server_open` create or attach the request/cancel/event topics and the
  `*_close` calls release them; a bridge must close in reverse dependency order.
- Action callbacks in C cannot capture state; per-server state must be passed
  explicitly or held by the caller.

### Status

- Implemented: transport-generic engine (`RpcTopic` over `Channel`,
  `AttachedChannel`, `OwnedAttachedTopic`), unary C ABI
  (`drm_rpc_client_open`/`_call`/`_close`, `drm_rpc_server_open`/`_step`/`_close`
  in `drm.h`), action server (`drm_rpc_server_open_action` + phase callback),
  and attached-transport proof (`attached_transport`,
  `rpc_abi_service_round_trip`, `rpc_abi_action_phases_round_trip`), bridge
  service mapping in both directions (`rpc_service_probe.sh`,
  `rpc_ros_to_drm_probe.sh`).
  Bridge action mappings pass in both directions against real ROS 2
  `Fibonacci` actions: DRM → ROS (`rpc_action_probe.sh`, two-phase
  `rclcpp_action::GenericClient`) and ROS → DRM (`ros_rpc_action_probe.sh`,
  `rcl_action_server_t` + DRM RPC action server). DRM action progress payloads
  carry action state bytes.
- DRM action progress payloads now forward to ROS action feedback on the
  ROS→DRM path via `drm_rpc_call_progress` (`ros_rpc_action_probe.sh`).
- Action feedback forwards in both directions: ROS feedback → DRM progress on
  `act:` (via `Status::Retry`, ADR 0010) and DRM progress → ROS feedback on
  `ract:` (via `drm_rpc_call_progress`).
- Open: action cancel forwarding in both directions.

## Confirmation

- `cargo test -p drm-rpc` (existing in-process suite) plus a new
  attached-transport round trip in `drm-rpc`/`drm-ffi`.
- `xtask check-layering` passes with `drm-rpc` runtime.
- A C ABI test drives a request/response and a cancellable action over attached
  segments.
- `tests/ros2_bridge/` gains a service/action case against a real ROS 2 Jazzy
  service/action server.

## More Information

- Accepted ADRs are immutable; supersession creates a new record (codebase.md 6.3).
- ADRs record rationale only — the architecture docs remain normative and win conflicts.
- Format: MADR 4.0.0 (docs/standards.md).
