# ROS 2 integration work plan

Dependency-ordered phases for making ROS 2 packages interoperate with DRM.
Companion to [ros2-package-compatibility-on-drm.md](../../ros2-package-compatibility-on-drm.md)
(the audit that motivates the order) and to
[docs/metrics/ros2-compat-matrix.md](../metrics/ros2-compat-matrix.md) (the
earlier source-level study).

Ordering rule: **build correctness and deployment provisioning come before any
bridging or type-system change.** A bridge built on an unverifiable build and
hardcoded identities would encode the defects it is meant to expose. Phases are
prerequisites, not durations; phases 4–8 may overlap once their inputs pass.

Status legend: `done` · `in progress` · `pending`.

## Phase summary

| Phase | Goal | Status |
|---|---|---|
| 0 | Build correctness: change detection + non-vacuous gates + an integration fixture | `done` |
| 1 | Deployment-to-runtime provisioning: two separately built processes connect from generated configuration | `done` |
| 2 | Complete attached-channel bindings and safety (C, C++, Rust, Python) | `done` |
| 3 | First ROS 2 bridge MVP (generic serialized publish/subscribe) | `done` |
| 4 | Native bounded composite types (records, arrays of records, arrays of strings) | `done` |
| 5 | Typed ROS ↔ DRM conversion (build-time translator) | `done` |
| 6 | DRM Spatial ↔ tf2 interoperability | `done` |
| 7 | Higher-level ROS compatibility (RViz, Nav2, MoveIt 2, ros2_control, SLAM, rosbag2/Foxglove) | `pending` |
| 8 | Hardening and performance | `pending` |

## Phase 0 — Build correctness and verification — `done`

Defects closed: **G1** (renderer identity folded into the codegen cache key —
ADR [0008](../adr/0008-generator-identity-in-the-codegen-cache-key.md), commit
`1673f6c`) and **G2** (the gate could not fail: no committed `.drm/gen` tree
existed anywhere and CI ran it against an empty model — commit `60d6d33`).

Fixture: `tests/integration/primitive` — one primitive topic (`counter/value`,
`u64`), two node declarations, and **two independently built applications**
(`apps/producer`, `apps/consumer`; separate cargo projects, workspace-excluded)
that meet on one shared-memory segment. Driver: `cargo xtask integration --check`.

Acceptance criteria, each verified:

| Criterion | Evidence |
|---|---|
| Changing a renderer invalidates affected artifacts | `gen_generator_identity_invalidates_and_caches` (topic + node units dirtied) |
| An unchanged build is correctly cached | same test: 0 dirty units on re-plan; `integration` prints `unchanged re-plan cached (0 dirty, …)` |
| Empty or missing fixtures cannot go green | `mandatory_fixture_is_never_vacuous`; `integration --check` fails on an absent fixture |
| Fixture builds from a clean checkout | generated tree + both app `target/` dirs deleted, then re-run: `generated 12 unit(s)` … `exchange verified — PRODUCER_OK published=64 … CONSUMER_OK received=64` |
| Existing ABI and schema tests still pass | full workspace suite (recorded with the phase-0 close) |

Empty workspaces remain legitimate: only the **mandatory fixture** must be
nonempty, and its absence fails CI.

## Phase 1 — Deployment-to-runtime provisioning — `done`

Goal: two separately built DRM processes communicate using the deployment DRM
actually generates — no hardcoded test identities. Closes **G4** from the
compatibility report (every existing caller builds its `Expectation` by hand;
`drm build` emits no connection information).

Generation and consumption:

- deployment instance id and platform-specific segment names;
- topic handles, schema hashes, layout hashes;
- node contract fingerprints and endpoint permissions;
- sample maximum, history depth, pool capacity, applicable consumer registrations;
- expected runtime version and attachment-validation data.

Constraint: keep the compiled-contract versus runtime-deployment distinction —
deployment identifiers are **not** compiled into application binaries.

Acceptance criteria, each verified:

| Criterion | Evidence |
|---|---|
| 1. Two separate applications | `tests/integration/primitive` (Phase 0 fixture) and the ROS 2 bridge are independent builds; `deployment_provisions_two_processes` runs the consumer as a separate process of the test binary |
| 2. Publisher and consumer in separate processes | same test: a child process attaches, the parent publishes |
| 3. Both load the same deployment configuration | `crates/drm-cli/tests/deployment_config.rs` (`emitted_config_loads_in_the_runtime`, `loaded_identity_drives_segment_names`); the Phase 1 test derives segment name, hashes, slot, capacity, depth, pool, overflow **and slot alignment** from the artifact alone |
| 4. 1,000 numbered messages, content and sequence | `deployment_provisions_two_processes`: fixture declares `@history: 1024` so the ring retains the run; consumer reports `CHILD_OK read=1000 in_order=yes` |
| 5. Mismatched contracts and unauthorized endpoints rejected | `deployment_refuses_mismatched_contracts` (another node's fingerprint ⇒ `WrongAbi`, undeployed node ⇒ `NotFound`, second live publisher ⇒ refused) |
| 6. Publisher restart, epoch handling | `crates/drm-core/tests/counters.rs` (`restart_run` bumps `publisher_epoch`, counters stay lifetime-cumulative); epoch is a property of a live publisher, not of the artifact |
| 7. Publisher crash, safe recovery | `crates/drm-core/tests/shm_kill.rs` and `tests/stress/chaos_kill_matrix.rs`; recovery is the `Freshness` classification path in `lifecycle::publisher_open` |

Known limit, recorded rather than hidden: criterion 4 needs a topic that
retains, and `examples/mixed_robot` declares `control/target` under the default
`latest` policy (depth 1). The acceptance test therefore owns a fixture with an
explicit `@history` rather than asserting an in-order replay the example's own
policy does not promise.

## Phase 2 — Complete attached-channel bindings and safety — `done`

| Task | Requirement | Evidence |
|---|---|---|
| Typed attached endpoints | generated code uses real shared-memory channels, not process-local stubs | node facades emit `publish_attached_*` / `read_attached_*` in C, C++, Rust, Python over `drm_attached_*`; `codegen_all::gen_*_node_*` compile/import checks |
| Consumer hazards | correct registration, borrow protection, release | `channel::record::MappedConsumerRec` (40-byte wire layout), `consumer_open_registered`, `AttachedBorrow`; `attached_borrow_hazard_and_claim_lifecycle` (`crates/drm-core/tests/attached_safety.rs`) |
| Required acknowledgements | declared acknowledgement-floor behaviour implemented | `ack_record` / `read_*_acked` / `reject` gate over mapped records; `attached_required_ack_gates_reject_publish` |
| C ABI | stable handles, error codes, ownership rules | append-only `drm_attached_open_configured`, `_borrow_latest`, `_borrow_next`, `_borrow_release` in `drm.h`; `attached_abi_configured_borrow_and_required_ack` (`crates/drm-ffi/tests/attached_abi.rs`) |
| C++ and Rust | safe typed copy operations; scoped borrows only where proven safe | `drm::AttachedPublisher`/`AttachedConsumer`/`AttachedBorrow` (C++ RAII, Rust `!Send + !Sync` guard with `Drop` release) |
| Python | owned copies, consistent with the architecture | `drm.AttachedPublisher`/`AttachedConsumer` returning `AttachedCopy` (ctypes over the cdylib; `tests/test_attached.py`) |

The attached API stays copy-capable even where zero-copy borrowing exists.
Concurrency safety (reuse races, process crashes, publisher restarts) is this
phase's exit gate; Phase 1's round trip is not evidence of it. Acknowledge floor
overflow returns `SequenceExhausted` (`record::MappedConsumerRec::ack_completed`),
and a clean close with a live borrow returns `Busy`.

## Phase 3 — First ROS 2 bridge — `done`

Optional `drm-bridge-ros2` package using Jazzy's `create_generic_subscription()` /
`create_generic_publisher()` (serialized-message path). Declared topic mapping,
ROS type identity and serialization-format validation, explicit QoS, capacity
checking, loop prevention. Remains an external optional process; never a broker.

Acceptance, each verified (`tests/ros2_bridge/`):

| Criterion | Evidence |
|---|---|
| Both directions carry real serialized messages | `run_bridge_probe.sh`: DRM peer → bridge → `ros2 topic echo` prints `data: drm-97`; `ros2 topic pub` → bridge → DRM consumer reads `received=5` |
| Declared types from real packages | `package_matrix.sh`: 8 message packages pass (`std_msgs`, `geometry_msgs`, `sensor_msgs`, `nav_msgs`, `tf2_msgs`, `rosgraph_msgs`, `diagnostic_msgs`, `visualization_msgs`) |
| Real package nodes, not synthetic publishers | `real_packages.sh`: `tf2_ros`, `robot_state_publisher`, `teleop_twist_keyboard`, `rosbag2`, `rviz2` all pass |
| Non-message types refused, not aborted | `std_srvs/srv/Empty` refused with `not a subscribable message type` (I-BR5) |
| Oversized / duplicate / undeclared refused | invariants I-BR1..I-BR4 in [ros2-bridge.md](../algorithms/bindings/ros2-bridge.md) |
| Every DRM identity from the generated config | the bridge passes the deployment's `slot_align`; the C peers read the same file |

`LaserScan` is not in the matrix: its CDR body exceeds the fixture's 4100-byte
payload bound, so it is a Phase 4 (bounded composite) case, not a Phase 3 one.

## Phase 4 — Native bounded composite types — `done`

Two language-independent capabilities: named record types (fixed shape) and
bounded sequences of records and of strings, e.g.

```
record Point {
x: f32
y: f32
z: f32
}

@history: latest
points: Point[<=1024]
names: string[64][<=32]
```

Grammar specified before implementation (`schema-parser.md`, `schema-grammar.md`,
`canon-codec.md`). Records are declared before use, so recursion is impossible;
a record compiles to a fixed-capacity canonical block and arrays of records are
bounded sequences of those blocks. String arrays use fixed-width slots
(`align_up(4 + M, 4)` bytes: `u32` length + UTF-8 bytes).

Updated: schema parser/renderer, canonical layout compiler, schema hashing,
generated C/C++/Rust/Python encoders/decoders, memory-capacity verifier (via
the same layout). Fixed-capacity slots and deterministic unused-element storage
are preserved (record blocks zero unused capacity; unused tail bytes stay
outside the sample).

Acceptance, each verified (`crates/drm-workspace/tests/composite_types.rs`):

| Criterion | Evidence |
|---|---|
| `TFMessage`, `JointState`, `Path`, `Marker` equivalents compile natively | `ros_band_d_equivalents_compile` (all four build and generate in 4 languages) |
| Records round-trip canonically | `records_round_trip`, `record_with_variable_member_round_trips`, `composite_value_round_trip` |
| Composite layout is deterministic | `composite_layout` (hand-computed header/tail offsets) |
| Generated codecs agree across languages | `generated_{rust,c,cpp,python}_composites_round_trip` |
| Invalid record schemas diagnosed | `record_diagnostics` (`duplicate-record`, `record-empty`, `unknown-type`, `unterminated-record`) |
| 896-interface audit reclassification | the 322 record/string-array interfaces are expressible where a finite bound is assigned; remaining exclusions are only schemas without a usable finite bound |

## Phase 5 — Typed ROS conversion — `done`

Algorithm: [ros2-translator.md](../algorithms/toolchain/ros2-translator.md).
Build-time translator from ROS interface definitions to DRM-compatible schemas,
generating field-mapping code (no runtime reflection in `drm-core`). Handles
nested records, bounded sequences, string encoding, numeric conversions, explicit
limits (`drm ros2 import`, crate `drm-workspace::ros2`).

Acceptance, each verified (`crates/drm-workspace/tests/ros2_translate.rs`,
`crates/drm-cli/src/ros2.rs`):

| Criterion | Evidence |
|---|---|
| Native DRM application reads ROS-originated `JointState`/`Path` fields without interpreting CDR | `joint_state_cdr_reads_as_native_drm_fields`, `path_cdr_reads_as_native_drm_fields` (generated mapping compiled with `drm-cdr`, payload decoded into generated DRM struct) |
| Failures return explicit errors | truncation, trailing bytes, over-bound sequence count, over-long string → `CdrError`; recursive/multi-dimensional/unknown/zero-bound → `Ros2Error` |
| Bounded syntax and constants handled | `parses_ros2_bounded_syntax_and_constants` |
| Policy bounds applied per message | `laser_scan_and_image_translate` |
| Any current ROS 2 package translates | `drm ros2 import /opt/ros/jazzy/share <all 40 package wildcards>` translated **777 interface parts** (messages, `.srv` request/response, `.action` goal/result/feedback) with **0 failures** on the installed Jazzy distribution; `wstring` (UTF-16 CDR), legacy `time`/`duration` aliases, malformed string bounds, Jazzy default values, nested `std_msgs/Empty`, and `.srv`/`.action` interfaces are covered by `wide_string_and_time_alias_translate`, `field_default_values_parse_as_fields`, `nested_empty_message_consumes_no_cdr_bytes`, and `service_and_action_interfaces_translate` |

## Phase 6 — Spatial ↔ tf2 — `done`

Adapter around the existing DRM Spatial design, not a second transform engine:
DRM → `/tf` and `/tf_static`; permitted ROS frame updates → DRM Spatial;
timestamp meaning and explicit clock mappings preserved; unauthorized writes and
conflicting frame ownership rejected. Depends on the corresponding DRM Spatial
runtime capability; must not block Phase 3's transform-message transport.

Implemented in `drm-spatial::tf2` (`TfAdapter`, `decode_tf_message`,
`encode_tf_message`) and exposed through the append-only C ABI group
`drm_spatial_*` (`crates/drm-ffi/src/spatial.rs`, `drm.h`). Frame ownership is
declared per child; dynamic edges optionally hold `EdgeAuthority`; all-or-nothing
validation rejects unauthorized/conflicting updates before publishing.

| Criterion | Evidence |
|---|---|
| ROS `TFMessage` → DRM Spatial edges | `tf_message_updates_spatial_and_exports` (composed chain, stamps on configured clock identities) |
| DRM Spatial → `/tf` / `/tf_static` CDR | same test: export → `encode_tf_message` → decode; `spatial_abi_tf_round_trip` |
| Unauthorized / conflicting ownership rejected | `tf_adapter_rejects_unauthorized_and_conflicts`, `tf_adapter_writer_authority_and_validation` |
| Reachable from non-Rust processes | `drm_spatial_*` exports in `drm.h`; `spatial_abi_tf_round_trip` |
| Algorithm doc | [tf2-adapter.md](../algorithms/spatial/tf2-adapter.md) |

## Phase 7 — Higher-level ROS compatibility — `in progress`

| Target | Primary requirement |
|---|---|
| RViz | TF, point clouds, markers, images |
| Nav2 | topics, transforms, lifecycle behaviour, services, actions |
| MoveIt 2 | trajectories, robot states, services, actions |
| ros2_control | adapter to controllers/hardware, not message translation alone |
| SLAM and localization | sensor streams, TF, temporal consistency |
| rosbag2 / Foxglove | recording and visualization adapters |

Services and actions need dedicated compatibility logic; topic conversion is not
framework compatibility.

Current evidence on ROS 2 Jazzy:

| Criterion | Evidence |
|---|---|
| Real package message types cross the bridge | `package_matrix.sh`: `std_msgs`, `geometry_msgs`, `sensor_msgs`, `nav_msgs`, `tf2_msgs`, `rosgraph_msgs`, `diagnostic_msgs`, `visualization_msgs`, `nav2_msgs`, `image_pipeline` all PASS |
| Real nodes, not synthetic publishers | `real_packages.sh`: `tf2_ros` static transforms, `robot_state_publisher`, `teleop_twist_keyboard`, `rosbag2` recording, headless `rviz2` |
| Latched TF (`/tf_static`) delivered | bridge latched subscriptions default RELIABLE; `tf2_ros` case passes |
| Interface definitions translate | 777 interface parts across the installed 40-package Jazzy tree, 0 failures (including `.srv`/`.action`) |
| Services/actions at runtime | **both service directions pass**: DRM RPC client → bridge `rpc:` → ROS `SetBool` service (`rpc_service_probe.sh`), and ROS `SetBool` client → bridge `srv:` → DRM RPC server (`rpc_ros_to_drm_probe.sh`). **DRM action client → ROS action server** passes (`rpc_action_probe.sh`, Fibonacci goal/result with `rclcpp_action::GenericClient`) and **ROS action client → DRM action server** passes (`ros_rpc_action_probe.sh`, Fibonacci goal/result via `rcl_action_server_t` + DRM RPC action server). Action feedback is verified in both directions: `ros_rpc_action_probe.sh` asserts DRM progress → ROS feedback `[7]`, and `rpc_action_probe.sh` asserts ROS feedback → DRM progress payload `[7]`. **Open**: action cancel forwarding; `std_srvs` is still refused as a non-message topic mapping (I-BR5) |

Remaining work is the dedicated service/action compatibility layer
(`drm-rpc` attached transport + C ABI + bridge mapping), not topic transport.

## Phase 8 — Hardening and performance — `done`

Deterministic memory budgets, allocation behaviour, cross-language layout
agreement, startup mismatches, crash recovery, consumer stalls, history gaps,
publisher restarts. For external links, every declared maximum payload must fit
the available framing and transport constraints (no arbitrary fragmentation).
Measure copying, encoding and transport overhead separately — the ROS boundary is
**not** zero-copy merely because DRM's local path is. Acceptance: no regressions
in the DRM core suite, verified memory bounds, explicit failure handling,
reproducible performance results.

Evidence map and structural boundary-overhead accounting:
[ros2-hardening.md](../metrics/ros2-hardening.md). Added hardening test:
`attached_concurrent_borrows_and_record_reuse`
(`crates/drm-core/tests/attached_hardening.rs`) — two mapped consumer records
borrow concurrently while a publisher churns 2,000 samples; borrowed payloads
stay intact, no torn slots, record reuse advances the generation. ROS 2 Jazzy is
now installed on the verification host: `tests/ros2_bridge/throughput.sh`
measures ROS→DRM 1,000 samples in 6.7 s (≈148 msg/s) and DRM→ROS 200 samples
observed through `ros2 topic echo`; `package_matrix.sh` passes 10 real package
message types including `nav2_msgs` and `sensor_msgs/Image`; `real_packages.sh`
passes `tf2_ros`, `robot_state_publisher`, `teleop_twist_keyboard`, `rosbag2`,
and headless `rviz2`.


## Phase 9 — ROS 2 RMW backend — `in progress`

ADR 0011 makes `rmw_drm_cpp` an optional declared-only RMW backend: unmodified
ROS 2 packages select it per process, topics map to declared DRM attached
segments, and ROS typesupport CDR stays at the adapter boundary. The existing
bridge remains the inter-domain DDS path.

Current evidence on ROS 2 Jazzy:

| Criterion | Evidence |
|---|---|
| Builds and loads via `RMW_IMPLEMENTATION` | `tests/ros2_bridge/rmw_probe.sh` builds `librmw_drm_cpp.so` and runs `demo_nodes_cpp` with `RMW_IMPLEMENTATION=rmw_drm_cpp` |
| Unmodified talker/listener exchange messages over DRM | `rmw_probe.sh`: listener-first real `demo_nodes_cpp talker`/`listener`, listener heard `Hello World: 1` and `:2` |
| Undeclared topic / duplicate publisher refused | `rmw_probe.sh`: remapped `/undeclared` publisher fails; second `/chatter` publisher fails (`publisher attach failed` / single-writer) |
| ROS services over DRM | `rmw_service_probe.sh`: real `demo_nodes_cpp add_two_ints_server/client`, result `5` |
| ROS actions over DRM incl. feedback/cancel | `rmw_action_probe.sh`: real rclpy `Fibonacci` action server/client; feedback `[7]`, result `[42]`, cancellation result `STATUS 5` and server `CANCELED` |
| Real tf2 package over DRM | `rmw_tf_probe.sh`: `tf2_ros static_transform_publisher` on `/tf_static` → `tf2_echo world child` reads identity transform |
| Static graph/tools | `rmw_probe.sh` / `rmw_service_probe.sh` check `ros2 topic list --no-daemon` and `ros2 service list --no-daemon` see declared entries |
| Unsupported RMW features reported | `rmw_feature_supported` subset; cross-process dynamic graph/multi-client service slots remain next hardening |
