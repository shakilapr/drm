# 0011 — ROS 2 RMW backend over DRM attached topics

Status: accepted
REQ: REQ-BIND-029, REQ-BIND-030, REQ-BIND-031

## Context

`docs/architecture.md` reaches third-party middleware through an explicit bridge
process. That satisfies DDS interop, but every package-specific deployment
still needs bridge mappings. ROS 2 defines a stable middleware boundary: `rmw`.
A ROS 2 RMW implementation can carry unmodified `rclcpp`/`rclpy`/`rcl` nodes
over DRM without forking packages, while the bridge remains the inter-domain
path for real DDS peers.

## Alternatives considered

1. **Per-package source adapter** — patch each package to call DRM directly.
   Rejected: upstream drift, transitive plugins still use rclcpp, and every
   package reimplements transport, type conversion, and graph state.
2. **Bridge-only** — keep only `drm_bridge_ros2`. Correct for DDS interop, but
   requires per-deployment mappings and per-package compatibility work; action
   cancel/feedback stay bridge-specific.
3. **Declared-only RMW backend (`rmw_drm_cpp`)** — a ROS 2 middleware backend
   that maps ROS topics to declared DRM attached topics and uses ROS typesupport
   CDR at the boundary. Selected: one adapter covers all unmodified ROS 2
   packages and keeps `drm-core` protocol-free; unsupported middleware features
   are refused explicitly.

## Decision

Add `rmw_drm_cpp` as an optional ROS 2 RMW backend. It is a binding adapter, not
a broker: each process opens DRM attached endpoints directly. The deployment
manifest is authoritative; only declared topics are accepted. A second
publisher on the same DRM topic is refused (single-writer), unless a separate
explicit multiplexer owns the topic. CDR encoding/decoding stays in the adapter
through ROS typesupport; DRM carries bounded serialized samples. A ROS service
maps to two declared DRM topics (request and response; one writer per
direction). ROS actions stay the ROS action protocol (`rcl_action`) over these
RMW services and topics, which carries goal, result, feedback, and cancel
without bridge-specific action mappings. ROS graph queries are synthesized from
local entities and the deployment manifest; dynamic discovery beyond the
manifest is explicitly unsupported. Unsupported RMW operations return
`RMW_RET_UNSUPPORTED`.

`drm_bridge_ros2` remains the bridge process for mixed DDS/DRM deployments and
for external ROS 2 tools/peers.

## Consequences

- ROS 2 packages build unchanged; selecting the backend is per process.
- ROS callback ownership still requires a copy/deserialization at the ROS
  boundary; DRM's local zero-copy path is unchanged.
- The RMW API surface is large; the adapter ships a declared subset first
  (topics, wait sets, graph cache, basic QoS mapping) and reports unsupported
  features instead of faking them.
- Normative architecture now has two integration modes: RMW backend for local
  ROS 2 nodes, and bridge process for foreign middleware.
