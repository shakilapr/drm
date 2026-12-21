//! Native bounded composite types (Phase 4): named records, arrays of records,
//! arrays of bounded strings — parse/render round-trip, canonical layout,
//! value codec, and generated-code round-trip.
//! REQ: REQ-TOOL-085, REQ-TOOL-086.

mod composite_types {
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    use drm_workspace::canon::value::{Value, decode_with, encode_with};
    use drm_workspace::canon::{Region, layout_struct_with, record_layout, string_slot_stride};
    use drm_workspace::codegen::{FingerprintDb, GenKind, Lang, execute, out_path, plan};
    use drm_workspace::model::{PackageInput, TreeInput, build};
    use drm_workspace::parser::{Reason, parse_bytes, render_canonical};

    fn parse(src: &str) -> drm_workspace::parser::TopicFile {
        match parse_bytes(src.as_bytes()) {
            Ok(f) => f,
            Err(e) => unreachable!("fixture must parse: {e:?}"),
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("drm-composite-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| unreachable!("scratch: {e}"));
        dir
    }

    /// REQ: REQ-TOOL-085 — records round-trip through canonical render.
    #[test]
    fn records_round_trip() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\nrecord Header {\nstamp_sec: i32\nstamp_nanosec: u32\nframe_id: string[16]\n}\n@history: latest\nheader: Header\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let f = parse(src);
        assert_eq!(f.records.len(), 2);
        let rendered = render_canonical(&f);
        let reparsed = parse(&rendered);
        assert_eq!(reparsed, f);
        assert_eq!(render_canonical(&reparsed), rendered);
    }

    /// REQ: REQ-TOOL-085 — record diagnostics.
    #[test]
    fn record_diagnostics() {
        let cases: &[(&str, Reason)] = &[
            (
                "record A {\nx: f32\n}\nrecord A {\ny: f32\n}\n",
                Reason::DuplicateRecord,
            ),
            ("record A {\n}\n", Reason::RecordEmpty),
            ("record A {\nx: Missing\n}\n", Reason::UnknownType),
            ("record A {\nx: f32\n", Reason::UnterminatedRecord),
            ("record A {\nx: A\n}\n", Reason::UnknownType),
        ];
        for (src, want) in cases {
            let Err(diags) = parse_bytes(src.as_bytes()) else {
                unreachable!("{src:?} must be rejected");
            };
            assert!(
                diags.iter().any(|d| d.reason == *want),
                "{src:?}: want {want:?}, got {:?}",
                diags.iter().map(|d| d.reason).collect::<Vec<_>>()
            );
        }
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — canonical layout of records and
    /// composite sequences.
    #[test]
    fn composite_layout() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let f = parse(src);
        let point = record_layout(&f.records, "Point").unwrap_or_else(|e| unreachable!("{e:?}"));
        assert_eq!(point.header_end, 12);
        assert_eq!(point.sample_max, 12);
        assert_eq!(point.struct_align, 4);

        let sl =
            layout_struct_with(&f.fields, &f.records).unwrap_or_else(|e| unreachable!("{e:?}"));
        // Two variable members: 2 descriptors × 8 bytes = 16? No: 4-byte count +
        // 4-byte offset per member = 8 bytes each.
        assert_eq!(sl.header_end, 16);
        assert_eq!(sl.struct_align, 4);
        let points_body = sl
            .members
            .iter()
            .find(|m| m.region == Region::Body && m.name == "points")
            .unwrap_or_else(|| unreachable!("points body"));
        assert_eq!(points_body.offset, 16);
        assert_eq!(points_body.size, 4 * 12);
        assert_eq!(points_body.align, 4);
        let stride = string_slot_stride(8).unwrap_or_else(|e| unreachable!("{e:?}"));
        assert_eq!(stride, 12);
        let names_body = sl
            .members
            .iter()
            .find(|m| m.region == Region::Body && m.name == "names")
            .unwrap_or_else(|| unreachable!("names body"));
        assert_eq!(names_body.offset, 16 + 48);
        assert_eq!(names_body.size, 2 * stride);
        assert_eq!(sl.sample_max, 16 + 48 + 24);
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — value codec round-trips records and
    /// composite sequences.
    #[test]
    fn composite_value_round_trip() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let f = parse(src);
        let values = vec![
            Value::Bounded(vec![
                Value::Record(vec![Value::F32(1.0), Value::F32(2.0), Value::F32(3.0)]),
                Value::Record(vec![Value::F32(4.0), Value::F32(5.0), Value::F32(6.0)]),
            ]),
            Value::Bounded(vec![Value::Str("ab".into()), Value::Str("cde".into())]),
        ];
        let mut buf = vec![0xAA_u8; 128];
        let len = encode_with(&f.fields, &f.records, &values, &mut buf)
            .unwrap_or_else(|e| unreachable!("encode: {e:?}"));
        // 16 header + 2*12 point blocks + 2*12 string slots.
        assert_eq!(len, 16 + 24 + 24);
        let (decoded, dlen) = decode_with(
            &f.fields,
            &f.records,
            &buf[..usize::try_from(len).unwrap_or(0)],
        )
        .unwrap_or_else(|e| unreachable!("decode: {e:?}"));
        assert_eq!(dlen, len);
        assert_eq!(decoded, values);
    }

    /// REQ: REQ-TOOL-085 — a record with a variable member round-trips inside a
    /// topic and inside a record array (Header-like).
    #[test]
    fn record_with_variable_member_round_trips() {
        let src = "record Header {\nstamp_sec: i32\nstamp_nanosec: u32\nframe_id: string[16]\n}\nheader: Header\n";
        let f = parse(src);
        let header = record_layout(&f.records, "Header").unwrap_or_else(|e| unreachable!("{e:?}"));
        assert_eq!(header.header_end, 12);
        assert_eq!(header.sample_max, 12 + 16);
        let values = vec![Value::Record(vec![
            Value::I32(7),
            Value::U32(9),
            Value::Str("map".into()),
        ])];
        let mut buf = vec![0_u8; 64];
        let len = encode_with(&f.fields, &f.records, &values, &mut buf)
            .unwrap_or_else(|e| unreachable!("{e:?}"));
        // Fixed record field occupies the full record block.
        assert_eq!(len, 28);
        let (decoded, _) = decode_with(
            &f.fields,
            &f.records,
            &buf[..usize::try_from(len).unwrap_or(0)],
        )
        .unwrap_or_else(|e| unreachable!("{e:?}"));
        assert_eq!(decoded, values);
    }

    fn generate(src: &str, tag: &str) -> std::path::PathBuf {
        let tree = TreeInput {
            packages: vec![PackageInput {
                name: "ros".to_string(),
                topics: vec![("msg".to_string(), src.as_bytes().to_vec())],
            }],
            nodes: Vec::new(),
            topology: None,
        };
        let model = build(&tree).unwrap_or_else(|e| unreachable!("model: {e:?}"));
        let root = scratch(tag);
        let mut db = FingerprintDb::default();
        execute(&plan(&model, &db, &root), &mut db, &root)
            .unwrap_or_else(|e| unreachable!("execute: {e:?}"));
        root
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — generated Rust compiles and
    /// round-trips a record + record array + string array.
    #[test]
    fn generated_rust_composites_round_trip() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let root = generate(src, "rust");
        let mod_path = out_path(&root, Lang::Rust, GenKind::Topic, "ros/msg");
        let driver = root.join("driver.rs");
        let body = format!(
            r#"
#[path = {mod_path:?}]
mod generated;
use generated::*;
fn main() {{
    let mut v = RosMsg::default();
    v.points_len = 2;
    v.points[0] = Point {{ x: 1.0, y: 2.0, z: 3.0 }};
    v.points[1] = Point {{ x: 4.0, y: 5.0, z: 6.0 }};
    v.names_len = 2;
    v.names_elen[0] = 2;
    v.names[0][..2].copy_from_slice(b"ab");
    v.names_elen[1] = 3;
    v.names[1][..3].copy_from_slice(b"cde");
    let mut buf = [0u8; SAMPLE_MAX];
    let n = encode(&v, &mut buf).expect("encode");
    let out = decode(&buf[..n]).expect("decode");
    assert_eq!(out, v);
}}
"#
        );
        fs::write(&driver, body).unwrap_or_else(|e| unreachable!("write driver: {e}"));
        let exe = root.join("driver");
        let status = Command::new("rustc")
            .args(["--edition=2024", "-A", "dead_code"])
            .arg(&driver)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("rustc: {e}"));
        assert!(status.success(), "generated Rust must compile");
        let run = Command::new(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("run: {e}"));
        assert!(run.success(), "generated Rust must round-trip");
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — generated C compiles and round-trips.
    #[test]
    fn generated_c_composites_round_trip() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let root = generate(src, "c");
        let hdr = out_path(&root, Lang::C, GenKind::Topic, "ros/msg")
            .display()
            .to_string();
        let driver = root.join("driver.c");
        let body = format!(
            r#"
#include "{hdr}"
#include <string.h>
int main(void) {{
    drm_ros_msg v;
    memset(&v, 0, sizeof v);
    v.points_len = 2;
    v.points[0].x = 1.0f; v.points[0].y = 2.0f; v.points[0].z = 3.0f;
    v.points[1].x = 4.0f; v.points[1].y = 5.0f; v.points[1].z = 6.0f;
    v.names_len = 2;
    v.names_elen[0] = 2; memcpy(v.names[0], "ab", 2);
    v.names_elen[1] = 3; memcpy(v.names[1], "cde", 3);
    uint8_t buf[DRM_ROS_MSG_SAMPLE_MAX];
    size_t n = drm_ros_msg_encode(&v, buf, sizeof buf);
    if (n == 0) return 1;
    drm_ros_msg out;
    if (drm_ros_msg_decode(&out, buf, n) == 0) return 2;
    if (out.points_len != 2 || out.names_len != 2) return 3;
    if (out.points[1].z != 6.0f) return 4;
    if (out.names_elen[1] != 3 || memcmp(out.names[1], "cde", 3) != 0) return 5;
    return 0;
}}
"#
        );
        fs::write(&driver, body).unwrap_or_else(|e| unreachable!("write driver: {e}"));
        let exe = root.join("driver");
        let status = Command::new("cc")
            .args(["-std=c11", "-Wall", "-Wextra", "-Werror"])
            .arg(&driver)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("cc: {e}"));
        assert!(status.success(), "generated C must compile");
        let run = Command::new(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("run: {e}"));
        assert!(run.success(), "generated C must round-trip");
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — generated Python round-trips.
    #[test]
    fn generated_python_composites_round_trip() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let root = generate(src, "py");
        let py_path = out_path(&root, Lang::Python, GenKind::Topic, "ros/msg");
        let driver = root.join("driver.py");
        let body = format!(
            r#"
import importlib.util
import sys
spec = importlib.util.spec_from_file_location("target", r"{py_path}")
m = importlib.util.module_from_spec(spec)
sys.modules["target"] = m
spec.loader.exec_module(m)
v = m.RosMsg()
v.points = [m.Point(x=1.0, y=2.0, z=3.0), m.Point(x=4.0, y=5.0, z=6.0)]
v.names = ["ab", "cde"]
raw = m.encode(v)
out = m.decode(raw)
assert out == v, (out, v)
assert m.SAMPLE_MAX >= len(raw)
"#,
            py_path = py_path.display()
        );
        fs::write(&driver, body).unwrap_or_else(|e| unreachable!("write driver: {e}"));
        let status = Command::new("python3")
            .arg(&driver)
            .status()
            .unwrap_or_else(|e| unreachable!("python3: {e}"));
        assert!(status.success(), "generated Python must round-trip");
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — generated C++ compiles and round-trips.
    #[test]
    fn generated_cpp_composites_round_trip() {
        let src = "record Point {\nx: f32\ny: f32\nz: f32\n}\npoints: Point[<=4]\nnames: string[8][<=2]\n";
        let root = generate(src, "cpp");
        let hdr = out_path(&root, Lang::Cpp, GenKind::Topic, "ros/msg")
            .display()
            .to_string();
        let driver = root.join("driver.cpp");
        let body = format!(
            r#"
#include "{hdr}"
#include <cstring>
int main() {{
    using namespace drm::gen::ros_msg;
    RosMsg v{{}};
    v.points_len = 2;
    v.points[0].x = 1.0f; v.points[0].y = 2.0f; v.points[0].z = 3.0f;
    v.points[1].x = 4.0f; v.points[1].y = 5.0f; v.points[1].z = 6.0f;
    v.names_len = 2;
    v.names_elen[0] = 2; std::memcpy(v.names[0], "ab", 2);
    v.names_elen[1] = 3; std::memcpy(v.names[1], "cde", 3);
    std::uint8_t buf[SAMPLE_MAX];
    std::size_t n = encode(v, buf, sizeof buf);
    if (n == 0) return 1;
    RosMsg out{{}};
    if (decode(&out, buf, n) == 0) return 2;
    if (out.points_len != 2 || out.names_len != 2) return 3;
    if (out.points[1].z != 6.0f) return 4;
    if (out.names_elen[1] != 3 || std::memcmp(out.names[1], "cde", 3) != 0) return 5;
    return 0;
}}
"#
        );
        fs::write(&driver, body).unwrap_or_else(|e| unreachable!("write driver: {e}"));
        let probe = Command::new("g++").arg("--version").output();
        if probe.is_err() {
            return;
        }
        let exe = root.join("driver");
        let cpp_include =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bindings/cpp/include");
        let c_include =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bindings/c/include");
        let status = Command::new("g++")
            .args(["-std=c++20", "-Wall", "-Wextra", "-Werror"])
            .arg("-I")
            .arg(&cpp_include)
            .arg("-I")
            .arg(&c_include)
            .arg(&driver)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("g++: {e}"));
        assert!(status.success(), "generated C++ must compile");
        let run = Command::new(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("run: {e}"));
        assert!(run.success(), "generated C++ must round-trip");
    }

    /// REQ: REQ-TOOL-085, REQ-TOOL-086 — ROS equivalents that were previously
    /// inexpressible (`TFMessage`, `JointState`, `Path`, `Marker`) compile as
    /// native typed DRM topics.
    #[test]
    fn ros_band_d_equivalents_compile() {
        let header =
            "record Header {\nstamp_sec: i32\nstamp_nanosec: u32\nframe_id: string[64]\n}\n";
        let topics = vec![
            (
                "tf_message".to_string(),
                format!(
                    "{header}record Vector3 {{\nx: f64\ny: f64\nz: f64\n}}\nrecord Quaternion {{\nx: f64\ny: f64\nz: f64\nw: f64\n}}\nrecord Transform {{\ntranslation: Vector3\nrotation: Quaternion\n}}\nrecord TransformStamped {{\nheader: Header\nchild_frame_id: string[64]\ntransform: Transform\n}}\ntransforms: TransformStamped[<=64]\n"
                )
                .into_bytes(),
            ),
            (
                "joint_state".to_string(),
                format!(
                    "{header}name: string[64][<=64]\nposition: f64[<=64]\nvelocity: f64[<=64]\neffort: f64[<=64]\n"
                )
                .into_bytes(),
            ),
            (
                "path".to_string(),
                format!(
                    "{header}record Point {{\nx: f64\ny: f64\nz: f64\n}}\nrecord Quaternion {{\nx: f64\ny: f64\nz: f64\nw: f64\n}}\nrecord Pose {{\nposition: Point\norientation: Quaternion\n}}\nrecord PoseStamped {{\nheader: Header\npose: Pose\n}}\nposes: PoseStamped[<=128]\n"
                )
                .into_bytes(),
            ),
            (
                "marker".to_string(),
                format!(
                    "{header}record Point {{\nx: f64\ny: f64\nz: f64\n}}\nns: string[64]\nid: i32\ntype: u8\npoints: Point[<=1024]\ntext: string[128]\n"
                )
                .into_bytes(),
            ),
        ];
        let tree = TreeInput {
            packages: vec![PackageInput {
                name: "ros".to_string(),
                topics,
            }],
            nodes: Vec::new(),
            topology: None,
        };
        let model =
            build(&tree).unwrap_or_else(|e| unreachable!("ROS equivalents must build: {e:?}"));
        for topic in [
            "ros/tf_message",
            "ros/joint_state",
            "ros/path",
            "ros/marker",
        ] {
            let entry = model
                .topics
                .get(topic)
                .unwrap_or_else(|| unreachable!("{topic} missing"));
            assert!(entry.layout.sample_max > 0);
        }
        let root = scratch("ros-equivalents");
        let mut db = FingerprintDb::default();
        execute(&plan(&model, &db, &root), &mut db, &root)
            .unwrap_or_else(|e| unreachable!("execute: {e:?}"));
        for topic in [
            "ros/tf_message",
            "ros/joint_state",
            "ros/path",
            "ros/marker",
        ] {
            for lang in [Lang::C, Lang::Cpp, Lang::Rust, Lang::Python] {
                let out = out_path(&root, lang, GenKind::Topic, topic);
                assert!(out.is_file(), "{topic} {lang:?} generated");
            }
        }
    }
}
