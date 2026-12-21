# ROS 2 RMW Backend (`rmw_drm_cpp`)

Contract for the declared-only ROS 2 middleware backend (ADR 0011).
REQ: REQ-BIND-029, REQ-BIND-030, REQ-BIND-031.

## Mapping

- Environment: `DRM_RMW_DEPLOYMENT` selects the deployment JSON;
  `DRM_RMW_LOCK_DIR` selects the lock directory. Default lock dir:
  `/tmp/drm-rmw-locks`.
- ROS topic `/name` maps to deployment topic `ros/name` (leading slash
  stripped). Undeclared topics are refused at create time; a publisher whose
  declared topic already has a live publisher in this context is refused.
- Each endpoint opens the attached segment derived from the deployment slot:
  `/drm.<deployment_id>.<slot16>`, using `drm_attached_open_aligned` with the
  deployment's hashes, capacity, depth, pool, overflow, and `slot_align`.
- A subscription without an existing segment opens lazily on poll.

## Serialization

ROS typesupport `rosidl_typesupport_fastrtps_cpp` callbacks serialize/deserialize
CDR into bounded byte buffers. The adapter checks the declared payload bound
before publish; oversized messages return `RMW_RET_INVALID_ARGUMENT` and are
never truncated. DRM carries the bytes opaquely; `drm-core` stays free of ROS
and CDR dependencies.

## Entities

- `/rosout` and `/parameter_events` are local non-DRM diagnostic sinks: ROS
  logging and parameter-event fan-out are observability traffic and every node
  creates them, so they are accepted without a DRM writer and publish is a
  no-op. Other undeclared topics are refused.
- `rmw_init` / `rmw_shutdown` / `rmw_context_fini` own a deployment snapshot,
  local graph registry, and guard conditions.
- Publishers/subscriptions own attached handles; wait sets poll subscription
  queues and guard conditions (bounded sleep, no daemon).
- Services/clients allocate entity shells for node parameter services and
  report unavailable/unsupported rather than opening undeclared RPC topics.
  RPC service transport over DRM is the next slice; goal/result topics are the
  first verified slice.
- Graph queries list local publishers/subscriptions/nodes plus the manifest's
  declared topic names; dynamic discovery is out of scope.
- `rmw_feature_supported` returns true only for features implemented; other
  QoS/security/content-filter requests are refused explicitly.

## Test matrix

| Test | Covers |
|---|---|
| `tests/ros2_bridge/rmw_probe.sh` | real `demo_nodes_cpp talker` and `listener` under `RMW_IMPLEMENTATION=rmw_drm_cpp` over a declared deployment topic |
| `rmw_init`/refusal unit probe | undeclared topic and second publisher refusal |
