# ROS 2 Message Translator Algorithms

Normative terminology follows [docs/standards.md](../../standards.md).
Scope: build-time translation of ROS 2 `.msg` definitions into DRM `.drm`
schemas and generated CDR-to-canonical mapping code (Phase 5 of
[ros2-integration-plan.md](../../spec/ros2-integration-plan.md)). Owner:
`drm-workspace::ros2` and the `drm ros2 import` CLI command. Implements the
typed conversion half of the ROS 2 bridge: a DRM application reads a
ROS-originated message as a native typed sample without interpreting CDR.

REQ: REQ-TOOL-087.

## Data Structures

```rust
struct RosMessage { package: String, name: String, fields: Vec<RosField> }
struct RosField { name: String, ty: RosType }
enum RosType {
  Prim(RosPrim),                                   // 13 ROS wire primitives
  Str { bound: Option<u32> },                      // string / wstring / string<=N
  Array { elem: Box<RosType>, len: RosArrayLen },  // T[N], T[<=N], T[]
  Message(String),                                 // nested message pkg/Name
}
enum RosArrayLen { Fixed(u32), Bounded(u32), Unbounded }
struct BoundsPolicy { string_bound, string_array_elem, string_array_count,
                      array_bound, record_array_bound, bytes_bound }
struct Ros2Store { raw: BTreeMap<String, String> }  // lazy `.msg` texts
struct Translation { topic, topic_stem, package, message, schema,
                     topic_file, layout, rust_mapping, record_idents }
```

## Grammar Mapping

| ROS 2 construct | DRM schema |
|---|---|
| `bool`/`int8`/`uint8`/`byte`/`char`/`int16`/`uint16`/`int32`/`uint32`/`int64`/`uint64`/`float32`/`float64` | matching primitive (`byte`/`char` → `u8`) |
| `string`, `wstring` | `string[P.string_bound]` (`wstring` CDR is UTF-16 decoded to UTF-8) |
| `string<=N` | `string[N]` |
| `time`, `duration` (legacy aliases) | `builtin_interfaces/Time`, `builtin_interfaces/Duration` records |
| nested message (`pkg/Msg`, `Msg`, `Header`, `Time`, `Duration`) | named record `record <Pkg><Msg> { ... }`, declared in dependency order |
| `T[N]` | `T[N]` (or `Rec[N]` / `string[M][N]`) |
| `T[<=N]` | `T[<=N]` (or `Rec[<=N]` / `string[M][<=N]`) |
| `T[]` | `T[P.array_bound]`; `uint8[]`/`byte[]` → `bytes[<=P.bytes_bound]`; `Msg[]` → `Rec[<=P.record_array_bound]`; `string[]` → `string[P.string_array_elem][<=P.string_array_count]` |
| constants (`TYPE NAME=VALUE`) | dropped (not wire fields) |
| field default values (`TYPE name VALUE`, Jazzy syntax) | field kept; default value ignored on the wire (`#`/`=` inside quoted defaults safe) |
| field-less message (`std_msgs/Empty`) | `@history: latest` (an attribute makes the topic legal) |
| nested field-less message (`std_msgs/Empty` field) | one-byte placeholder record `empty: u8`; consumes no CDR bytes |
| `.srv` (`request\n---\nresponse`) | two translations: `<name>_request`, `<name>_response` |
| `.action` (`goal\n---\nresult\n---\nfeedback`) | three translations: `<name>_goal`, `_result`, `_feedback` |

Defaults: `string_bound=64`, `string_array_elem=64`, `string_array_count=64`,
`array_bound=64`, `record_array_bound=16`, `bytes_bound=65536`. Every bound is
overridable on the CLI. Translation rejects (explicit error, never silent):
recursive message graphs (`Recursive`), multi-dimensional arrays and field-less
nested messages (`Unsupported`), zero bounds (`InvalidBound`), malformed string
bounds (`Parse`), unknown messages (`UnknownMessage`), and a generated schema
that fails parser validation (`InvalidSchema`).

## Functions

```rust
Ros2Store::load_dir(root) -> Result<Ros2Store, Ros2Error>   // scans */msg/*.msg, */srv/*.srv, */action/*.action
parse_msg(pkg, name, text) -> Result<RosMessage, Ros2Error>
translate(store, target, policy) -> Result<Translation, Ros2Error>
  // 1. resolve target, DFS nested messages post-order (cycle check)
  // 2. assign unique record identifiers <Pkg><Msg>
  // 3. map every field to a DRM Type (BoundsPolicy fills unbounded constructs)
  // 4. parse + canonicalise the generated .drm text (toolchain validation)
  // 5. compute layout with canon::layout_struct_with
  // 6. generate straight-line Rust mapping (CDR -> canonical DRM bytes)
translate_service(store, "pkg/srv/Name", policy) -> Result<ServiceTranslation, Ros2Error>
translate_action(store, "pkg/action/Name", policy) -> Result<ActionTranslation, Ros2Error>
  // split on `---` lines; translate each section with the same pipeline
```

Generated mapping module (`rust_mapping`):

```rust
pub const SAMPLE_MAX: usize;
pub fn cdr_to_drm(payload: &[u8], dst: &mut [u8]) -> Result<usize, CdrError>;
fn read_<Record>(r: &mut CdrReader<'_>, dst: &mut [u8]) -> Result<usize, CdrError>;
```

`cdr_to_drm` zeroes `dst[..SAMPLE_MAX]`, reads ROS CDR fields in declaration
order (strings NUL-terminated and length-prefixed, sequences count-prefixed,
nested messages inline, alignment relative to the post-encapsulation origin),
writes canonical DRM header fields and two-region tail bodies (count/offset
descriptors, element-aligned bodies), rejects over-bound strings/sequences with
`CdrError::BoundExceeded`, and rejects trailing bytes with
`CdrError::TrailingBytes`. The DRM generated `decode()` then reads the typed
struct; no runtime reflection exists in `drm-core`.

## CLI

```text
drm ros2 import <msg-root> <pkg/Msg|pkg/*>... [--out <dir>]
    [--string-bound N] [--array-bound N] [--bytes-bound N]
    [--string-array-elem N] [--string-array-count N] [--record-array-bound N]
```

Writes `<out>/packages/<pkg>/topics/<stem>.drm` and
`<out>/.drm/ros2/<pkg>/<stem>.rs`. `pkg/*` expands to every interface in the
package (messages, services, actions); services write `_request`/`_response`
and actions write `_goal`/`_result`/`_feedback`. Per-interface failures are
reported and the command exits non-zero if any failed. Explicit targets fail on
the first error.

## Test Matrix

| Case | Expected |
|---|---|
| `parses_ros2_bounded_syntax_and_constants` | `string<=N`, `uint8[<=N]`, fixed arrays, constants dropped |
| `translator_reports_explicit_errors` | recursive, multi-dimensional, unknown, zero bound |
| `joint_state_cdr_reads_as_native_drm_fields` | CDR→canonical→typed DRM decode; truncation/trailing/over-bound/over-long errors |
| `path_cdr_reads_as_native_drm_fields` | nested record array (`PoseStamped[]` → `Pose` → `Point`/`Quaternion`) |
| `laser_scan_and_image_translate` | policy bounds applied (`f32[<=N]`, `bytes[<=N]`) |
| `wide_string_and_time_alias_translate` | `wstring` UTF-16 CDR → canonical UTF-8, legacy `time`/`duration` aliases |
| `field_default_values_parse_as_fields` | Jazzy default values (including quoted `#`/`=`) kept as fields |
| `nested_empty_message_consumes_no_cdr_bytes` | `std_msgs/Empty` field → placeholder record, no CDR bytes consumed |
| `service_and_action_interfaces_translate` | `.srv` → request/response; `.action` → goal/result/feedback; bad section count → `Parse` |
| `load_dir_scans_message_tree` | `<pkg>/msg/*.msg` discovery |
| `drm-cli ros2::import_writes_schema_and_mapping` | CLI writes `.drm` + mapping files |
