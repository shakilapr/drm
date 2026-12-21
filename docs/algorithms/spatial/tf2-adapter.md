# Spatial ↔ ROS 2 tf2 adapter

Normative home of the Phase 6 tf2 adapter
([ros2-integration-plan.md](../../spec/ros2-integration-plan.md) Phase 6).
Scope: translate `tf2_msgs/TFMessage` (`geometry_msgs/TransformStamped[]`) CDR
payloads into DRM Spatial dynamic/static frame updates and export DRM Spatial
results as `/tf` and `/tf_static` payloads. Owner: E2
(`drm-spatial::tf2`, `drm-ffi::spatial`). REQ: REQ-SPATIAL-010,
REQ-SPATIAL-030, REQ-SPATIAL-035, REQ-SPATIAL-041, REQ-CORE-107.

The adapter is a thin layer around the existing `QueryEngine` — never a second
transform engine. Frame ownership is declared before updates are accepted:

- `register_static(parent, child, transform)` declares a `/tf_static` frame;
- `register_dynamic(parent, child, edge, lock_dir, node)` declares a dynamic
  frame, adds a dynamic forest edge, and optionally acquires the single-writer
  `EdgeAuthority` lock for `edge` (a second adapter on the same edge ⇒
  `WriterConflict`).

## Data Structures

```rust
pub struct TfTransform { parent: String, child: String, stamp: TimePoint, transform: Transform3 }
pub enum TfError { Cdr(CdrError), Spatial(SpatialError), UnauthorizedFrame(String),
                   ConflictingParent { child, declared, requested }, StaticConflict(String),
                   InvalidStamp, Unresolved(SpatialError) }
pub struct TfAdapter { /* QueryEngine + declared frame rules + edge authorities + clocks */ }
```

C ABI (`drm.h`): opaque `drm_spatial_adapter`, `drm_spatial_open/close`,
`drm_spatial_register_static/dynamic`, `drm_spatial_apply_tf_message`,
`drm_spatial_export_latest`, `drm_spatial_encode_tf_latest`,
`drm_spatial_encode_tf_static`; clock domain codes `0 host`, `1 device`,
`2 PTP`, `3 GNSS`, `4 sim/replay`.

## Protocols

1. **ROS → DRM (`/tf`, `/tf_static`).** Decode the CDR `TFMessage` with
   `drm-cdr`; convert each `builtin_interfaces/Time` stamp to nanoseconds on the
   configured stamp clock identity and attach the receive timestamp on the
   receive clock (`I-S6`, `I-S7`). Validate the whole message before applying
   anything: every child must be declared, every parent must match the
   declaration, and a changed static transform is refused. Dynamic updates
   publish `EdgeSample`s on their declared edges.
2. **DRM → ROS.** `export_latest(target, reference, now_ns)` queries the engine
   and returns one `TfTransform` with the result's coherent `sample_time`;
   `encode_tf_message` emits the CDR `TFMessage` for `/tf`.
   `static_transforms()` + `encode_tf_message` emits `/tf_static` (publish with
   `transient_local`).
3. **Frame ownership.** An undeclared child ⇒ `UnauthorizedFrame`; a parent
   mismatch or duplicate registration/edge ⇒ `ConflictingParent`; a changed
   static value ⇒ `StaticConflict`; a second live writer on an edge ⇒
   `WriterConflict` (`SpatialError`).

## Edge Cases & Errors

| Case | Result |
|---|---|
| Undeclared child frame update | `UnauthorizedFrame` (`DRM_ERR_PERMISSION`) |
| Parent differs from declaration | `ConflictingParent` (`DRM_ERR_INVALID_CONFIG`) |
| Static frame updated with different transform | `StaticConflict` |
| Duplicate edge / second writer | `ConflictingParent` / `WriterConflict` |
| Zero/non-finite quaternion | `SpatialError::NonUnitQuaternion` |
| Negative/overflowing stamp | `InvalidStamp` |
| Trailing CDR bytes | `CdrError::TrailingBytes` |
| Query with no common sample | `Unresolved(OutOfHistory)` / `PathNotFound` |

## Test Matrix

| Test | Evidence |
|---|---|
| `tf_message_updates_spatial_and_exports` (`crates/drm-spatial/tests/tf2_adapter.rs`) | compose chain, stamp/clock preservation, export → CDR → decode round-trip |
| `tf_adapter_rejects_unauthorized_and_conflicts` | unauthorized frame, conflicting parent/edge, static conflict |
| `tf_adapter_writer_authority_and_validation` | single-writer lock, zero quaternion, invalid stamps, trailing bytes |
| `spatial_abi_tf_round_trip` (`crates/drm-ffi/tests/spatial_abi.rs`) | C ABI open/register/apply/export/encode + status codes |

The generic ROS 2 bridge (`bindings/cpp/ros2-bridge/`) still carries `/tf`
payloads opaquely as declared bytes; the C ABI above lets a bridge or DRM node
ingest/export the same payloads into DRM Spatial without a second transform
engine.
