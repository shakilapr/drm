# ROS 2 integration hardening evidence (Phase 8)

Scope: local hardening and performance evidence for the ROS 2 integration
phases ([ros2-integration-plan.md](../../spec/ros2-integration-plan.md) Phase 8).
REQ: REQ-CORE-103, REQ-CORE-105, REQ-CORE-106, REQ-CORE-107, REQ-TOOL-087,
REQ-SPATIAL-030, REQ-SPATIAL-035.

## Evidence map

| Phase 8 requirement | Evidence (existing or added) | Status |
|---|---|---|
| Deterministic memory budgets | `crates/drm-workspace/tests/budget.rs`, `pool_defaults.rs`, `drm build --verify` V-MEM checks; fixed pool slots in `drm-core` | covered |
| Allocation behaviour | `crates/drm-core/tests/alloc_counter.rs` (0/0 steady-state publish/consume); generated CDR→canonical mapping writes into caller buffer and `drm-cdr::read_string` borrows `&str` (only `wstring` allocates for UTF-16→UTF-8) | covered |
| Cross-language layout agreement | `crates/drm-workspace/tests/golden_composites.rs`, `types_layout.rs`, `codegen_all::gen_{c,cpp,rust,python}_*` round-trips | covered |
| Startup mismatches | `deployment_config` / `deployment_identity` tests, `attached_slot_align_mismatch_refused`, `attached_channel` alignment tests | covered |
| Crash recovery | `crates/drm-core/tests/shm_kill.rs`, attached consumer claim abandon/reuse in `attached_hardening::attached_concurrent_borrows_and_record_reuse`, `attached_safety` close/Busy semantics | covered |
| Consumer stalls | `attached_safety::attached_borrow_hazard_and_claim_lifecycle` (borrowed slot never overwritten across 50 publishes), `attached_hardening` (two concurrent borrowers across 2,000 publishes) | covered |
| History gaps | `crates/drm-core/tests/cursor_property.rs`, `attached_channel` window replay; `BorrowOutcome::Gap` exact missed count | covered |
| Publisher restarts | `crates/drm-core/tests/counters.rs` (`restart_run` bumps `publisher_epoch`), attached epoch observation in `AttachedChannel::epoch` | covered |
| Explicit failure handling | `attached_safety`, `attached_hardening`, `tf2_adapter`, `spatial_abi`, `ros2_translate` negative cases (no panics, explicit `Status`/`TfError`/`CdrError`) | covered |
| ROS boundary overhead measured separately | structural overhead documented below; measured on ROS 2 Jazzy: `throughput.sh` (ROS→DRM 1,000 samples in 6.7 s ≈ 148 msg/s; DRM→ROS 200 samples observed ≈ 12 msg/s including `ros2 topic echo` overhead) | covered |

## Measured ROS 2 boundary (Jazzy, this host)

- `tests/ros2_bridge/throughput.sh`: ROS→DRM 1,000 `std_msgs/String` samples at
  200 Hz completed in 6,714 ms (≈148 msg/s end-to-end); DRM→ROS 200 samples at
  the peer's fixed 20 Hz produced 222 `ros2 topic echo` lines in 18.4 s
  (observer-dominated; the bridge path is not the bottleneck).
- `tests/ros2_bridge/package_matrix.sh`: PASS for `std_msgs`, `geometry_msgs`,
  `sensor_msgs`, `nav_msgs`, `tf2_msgs`, `rosgraph_msgs`, `diagnostic_msgs`,
  `visualization_msgs`, `nav2_msgs`, `image_pipeline` (including
  `sensor_msgs/Image`); `std_srvs` refused as a non-message type (I-BR5).
- `tests/ros2_bridge/real_packages.sh`: PASS for `tf2_ros`
  (`static_transform_publisher` → DRM), `robot_state_publisher`, `teleop_twist_keyboard`,
  `rosbag2`, and headless `rviz2`.
- `drm ros2 import /opt/ros/jazzy/share <all package wildcards>`: 777 interface
  parts translated with 0 failures across the installed 40-package Jazzy tree.

## Structural boundary overhead

The ROS boundary is **not** zero-copy even though DRM's local path is:

- ROS → DRM bridge: one copy of the serialized CDR payload into a DRM slot
  (`drm_attached_publish` copy form; bounded by the declared `payload_capacity`).
- Typed conversion (Phase 5): one CDR decode into the canonical DRM buffer
  (`cdr_to_drm`), with `SAMPLE_MAX` fixed at build time; no per-message heap
  allocation for `string`/arrays/nested records, one allocation only for
  `wstring` UTF-16→UTF-8 decoding.
- DRM → ROS bridge: one copy out of the DRM slot (`drm_attached_read_next`) into
  the serialized ROS message; zero-copy DRM borrows never cross the ROS
  boundary (AGENTS.md #5).
- tf2 adapter: CDR decode + one `EdgeSample` publish per `TransformStamped`;
  export encodes a `TFMessage` into caller memory.

Wall-clock measurements of DDS transport and ROS executor overhead are deferred
to a host with ROS 2 Jazzy installed; the reproducible local suites above are
the current gate.
