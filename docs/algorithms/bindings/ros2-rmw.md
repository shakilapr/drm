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
- Deployment entries may carry an optional `ros_type` string; graph queries use
  it for the ROS type name, otherwise `ros2/msg` or `ros2/srv`. Graph queries
  list declared topics/services as well as local entities, so `ros2 topic list`
  and `ros2 service list` work with `--no-daemon`.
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
- A ROS service `/name` maps to two declared topics
  `ros/svc/<trimmed-name>/request` and `ros/svc/<trimmed-name>/response`. A
  service server consumes requests and publishes responses; a client publishes
  requests and consumes responses. Each direction has one writer (single
  server and single client per declared service instance); lazy consumers open
  when the peer segment appears.
- `rmw_take_request`/`rmw_take_response` deserialize the paired request/response
  message typesupport; `rmw_send_request`/`rmw_send_response` serialize and
  publish within the declared payload bound. Response headers echo the request
  sequence id so `rcl` correlates replies.
- ROS actions use `rcl_action` over these services and topics: `/action/_action/
  send_goal`, `get_result`, `cancel_goal` services and `feedback`/`status`
  topics. Goal, result, feedback, and cancellation therefore work over the RMW
  boundary with no `act:`/`ract:` bridge mapping.
- Node parameter services (`get_parameters`, `set_parameters`,
  `list_parameters`, `describe_parameters`, type-description services) are
  local entity shells; they report unavailable/unsupported rather than opening
  undeclared service topics. `rmw_service_server_is_available` reports declared
  non-shell services available; cross-process graph discovery remains static.
- `rmw_subscription_count_matched_publishers` /
  `rmw_publisher_count_matched_subscriptions` report one peer for a declared
  non-sink endpoint so `rcl_action` server-availability checks succeed.
- Graph queries list local publishers/subscriptions/nodes plus the manifest's
  declared topic names; dynamic discovery is out of scope.
- `rmw_feature_supported` returns true only for features implemented; other
  QoS/security/content-filter requests are refused explicitly.

## Test matrix

| Test | Covers |
|---|---|
| `tests/ros2_bridge/rmw_probe.sh` | real `demo_nodes_cpp talker` and `listener` under `RMW_IMPLEMENTATION=rmw_drm_cpp` over a declared deployment topic |
| `tests/ros2_bridge/rmw_probe.sh` | talker/listener exchange + undeclared topic / duplicate publisher refusal |
| `tests/ros2_bridge/rmw_service_probe.sh` | `demo_nodes_cpp` `add_two_ints` service over declared request/response topics |
| `tests/ros2_bridge/rmw_action_probe.sh` | ROS `Fibonacci` action goal/result/feedback and cancel (`STATUS 5`) over RMW services/topics |
| `tests/ros2_bridge/rmw_tf_probe.sh` | real `tf2_ros static_transform_publisher` → `/tf_static` → `tf2_echo` lookup |
