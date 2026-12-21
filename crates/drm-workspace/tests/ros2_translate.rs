//! ROS 2 translator (Phase 5): `.msg` parsing, DRM schema generation, and
//! generated CDR→canonical mapping compiled and exercised end to end.
//! REQ: REQ-TOOL-087.

mod ros2_translate {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    use drm_workspace::codegen::{FingerprintDb, GenKind, Lang, execute, out_path, plan};
    use drm_workspace::model::{PackageInput, TreeInput, build};
    use drm_workspace::ros2::{
        BoundsPolicy, Ros2Error, Ros2Store, Translation, translate, translate_action,
        translate_service,
    };

    fn scratch(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("drm-ros2-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| unreachable!("scratch: {e}"));
        dir
    }

    fn fixture_store() -> Ros2Store {
        let mut s = Ros2Store::default();
        for (pkg, name, text) in [
            ("builtin_interfaces", "Time", "int32 sec\nuint32 nanosec\n"),
            (
                "builtin_interfaces",
                "Duration",
                "int32 sec\nuint32 nanosec\n",
            ),
            (
                "std_msgs",
                "Header",
                "builtin_interfaces/Time stamp\nstring frame_id\n",
            ),
            ("std_msgs", "Empty", ""),
            (
                "demo_msgs",
                "HasEmpty",
                "std_msgs/Empty result\nuint16 code\n",
            ),
            (
                "geometry_msgs",
                "Point",
                "float64 x\nfloat64 y\nfloat64 z\n",
            ),
            (
                "geometry_msgs",
                "Quaternion",
                "float64 x\nfloat64 y\nfloat64 z\nfloat64 w\n",
            ),
            (
                "geometry_msgs",
                "Pose",
                "geometry_msgs/Point position\ngeometry_msgs/Quaternion orientation\n",
            ),
            (
                "geometry_msgs",
                "PoseStamped",
                "std_msgs/Header header\ngeometry_msgs/Pose pose\n",
            ),
            (
                "nav_msgs",
                "Path",
                "std_msgs/Header header\ngeometry_msgs/PoseStamped[] poses\n",
            ),
            (
                "sensor_msgs",
                "JointState",
                "std_msgs/Header header\nstring[] name\nfloat64[] position\nfloat64[] velocity\nfloat64[] effort\n",
            ),
            (
                "sensor_msgs",
                "LaserScan",
                "std_msgs/Header header\nfloat32 angle_min\nfloat32 angle_max\nfloat32 angle_increment\nfloat32 time_increment\nfloat32 scan_time\nfloat32 range_min\nfloat32 range_max\nfloat32[] ranges\nfloat32[] intensities\n",
            ),
            (
                "sensor_msgs",
                "Image",
                "std_msgs/Header header\nuint32 height\nuint32 width\nstring encoding\nuint8 is_bigendian\nuint32 step\nuint8[] data\n",
            ),
            (
                "demo_msgs",
                "Bounded",
                "string<=16 label\nuint8[<=8] blob\nfloat32[4] vec\nuint8 STATUS_OK=0\nuint8 status\n",
            ),
            (
                "demo_msgs",
                "Wide",
                "wstring<=32 label\nwstring[] names\ntime stamp\nduration period\n",
            ),
            ("bad_msgs", "BadBound", "string<=abc label\n"),
            (
                "demo_msgs",
                "Defaults",
                "uint8 x 42\nstring name \"a#b=c\"\nint32[] samples [-200, -100, 0, 100, 200]\n",
            ),
            ("loop_msgs", "A", "loop_msgs/B b\n"),
            ("loop_msgs", "B", "loop_msgs/A a\n"),
            ("bad_msgs", "Multi", "float64[2][3] m\n"),
        ] {
            s.insert_text(pkg, name, text);
        }
        s
    }

    fn compile_cdr_rlib(root: &Path) -> PathBuf {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../drm-cdr/src/lib.rs");
        let out = root.join("libdrm_cdr.rlib");
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--crate-name",
                "drm_cdr",
                "--crate-type",
                "rlib",
                "--cfg",
                "feature=\"alloc\"",
                "--cfg",
                "feature=\"std\"",
            ])
            .arg(&src)
            .arg("-o")
            .arg(&out)
            .status()
            .unwrap_or_else(|e| unreachable!("rustc drm-cdr: {e}"));
        assert!(status.success(), "drm-cdr rlib must build");
        out
    }

    /// Generates the DRM Rust codec for `tr` and returns (target path, mapping path).
    fn generate(tr: &Translation, root: &Path) -> (PathBuf, PathBuf) {
        let tree = TreeInput {
            packages: vec![PackageInput {
                name: tr.package.clone(),
                topics: vec![(tr.topic_stem.clone(), tr.schema.as_bytes().to_vec())],
            }],
            nodes: Vec::new(),
            topology: None,
        };
        let model = build(&tree).unwrap_or_else(|e| unreachable!("model: {e:?}"));
        let mut db = FingerprintDb::default();
        execute(&plan(&model, &db, root), &mut db, root)
            .unwrap_or_else(|e| unreachable!("execute: {e:?}"));
        let target = out_path(root, Lang::Rust, GenKind::Topic, &tr.topic);
        let mapping = root.join("mapping.rs");
        fs::write(&mapping, &tr.rust_mapping)
            .unwrap_or_else(|e| unreachable!("write mapping: {e}"));
        (target, mapping)
    }

    #[allow(clippy::unnecessary_debug_formatting)]
    fn compile_and_run(root: &Path, target: &Path, mapping: &Path, driver_body: &str, tag: &str) {
        let cdr = compile_cdr_rlib(root);
        let driver = root.join(format!("driver_{tag}.rs"));
        let body = format!(
            r"
#[path = {target:?}]
mod topic;
#[path = {mapping:?}]
mod mapping;

struct W {{ b: Vec<u8> }}
impl W {{
    fn new() -> Self {{ Self {{ b: vec![0, 1, 0, 0] }} }}
    fn align(&mut self, a: usize) {{
        while (self.b.len() - 4) % a != 0 {{ self.b.push(0); }}
    }}
    fn u32(&mut self, v: u32) {{ self.align(4); self.b.extend_from_slice(&v.to_le_bytes()); }}
    fn u16(&mut self, v: u16) {{ self.align(2); self.b.extend_from_slice(&v.to_le_bytes()); }}
    fn i32(&mut self, v: i32) {{ self.u32(v as u32); }}
    fn u8(&mut self, v: u8) {{ self.b.push(v); }}
    fn f32(&mut self, v: f32) {{ self.align(4); self.b.extend_from_slice(&v.to_le_bytes()); }}
    fn f64(&mut self, v: f64) {{ self.align(8); self.b.extend_from_slice(&v.to_le_bytes()); }}
    fn string(&mut self, s: &str) {{
        self.u32((s.len() + 1) as u32);
        self.b.extend_from_slice(s.as_bytes());
        self.b.push(0);
    }}
}}
fn main() {{
{driver_body}
}}
"
        );
        fs::write(&driver, body).unwrap_or_else(|e| unreachable!("write driver: {e}"));
        let exe = root.join(format!("driver_{tag}"));
        let status = Command::new("rustc")
            .args(["--edition=2024", "-A", "warnings"])
            .arg("--extern")
            .arg(format!("drm_cdr={}", cdr.display()))
            .arg(&driver)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("rustc driver: {e}"));
        assert!(status.success(), "driver for {tag} must compile");
        let run = Command::new(&exe)
            .status()
            .unwrap_or_else(|e| unreachable!("run driver: {e}"));
        assert!(run.success(), "driver for {tag} must pass");
    }

    /// REQ: REQ-TOOL-087 — bounded syntax and constants are handled.
    #[test]
    fn parses_ros2_bounded_syntax_and_constants() {
        let store = fixture_store();
        let tr = translate(&store, "demo_msgs/Bounded", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert!(tr.schema.contains("label: string[16]"), "{}", tr.schema);
        assert!(tr.schema.contains("blob: bytes[<=8]"), "{}", tr.schema);
        assert!(tr.schema.contains("vec: f32[4]"), "{}", tr.schema);
        assert!(tr.schema.contains("status: u8"), "{}", tr.schema);
        assert!(!tr.schema.contains("STATUS_OK"), "{}", tr.schema);
    }

    /// REQ: REQ-TOOL-087 — `.srv` and `.action` definitions translate into
    /// request/response and goal/result/feedback topic translations, including
    /// nested message records.
    #[test]
    fn service_and_action_interfaces_translate() {
        let mut store = fixture_store();
        store.insert_service(
            "nav_msgs",
            "GetPlan",
            "geometry_msgs/PoseStamped start\ngeometry_msgs/PoseStamped goal\nfloat32 tolerance\n---\ngeometry_msgs/PoseStamped plan\nuint16 status\n",
        );
        store.insert_action(
            "nav_msgs",
            "Navigate",
            "geometry_msgs/PoseStamped target\n---\nfloat32 distance\n---\ngeometry_msgs/PoseStamped current\n",
        );
        let srv = translate_service(&store, "nav_msgs/srv/GetPlan", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("service: {e}"));
        assert_eq!(srv.service, "GetPlan");
        assert_eq!(srv.request.topic, "nav_msgs/get_plan_request");
        assert_eq!(srv.response.topic, "nav_msgs/get_plan_response");
        assert!(
            srv.request.schema.contains("start: "),
            "{}",
            srv.request.schema
        );
        assert!(
            srv.response.schema.contains("plan: "),
            "{}",
            srv.response.schema
        );
        assert!(srv.request.rust_mapping.contains("cdr_to_drm"));
        // Generated codecs for service/action parts compile with the mapping.
        for (tag, part) in [("srv-req", &srv.request), ("srv-resp", &srv.response)] {
            let root = scratch(tag);
            let (target, mapping) = generate(part, &root);
            compile_and_run(
                &root,
                &target,
                &mapping,
                "    let _ = topic::decode(&[]);\n",
                tag,
            );
            let _ = fs::remove_dir_all(&root);
        }

        let act = translate_action(&store, "nav_msgs/action/Navigate", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("action: {e}"));
        assert_eq!(act.goal.topic, "nav_msgs/navigate_goal");
        assert_eq!(act.result.topic, "nav_msgs/navigate_result");
        assert_eq!(act.feedback.topic, "nav_msgs/navigate_feedback");
        assert!(
            act.feedback.schema.contains("current: "),
            "{}",
            act.feedback.schema
        );
        for (tag, part) in [
            ("act-goal", &act.goal),
            ("act-result", &act.result),
            ("act-feedback", &act.feedback),
        ] {
            let root = scratch(tag);
            let (target, mapping) = generate(part, &root);
            compile_and_run(
                &root,
                &target,
                &mapping,
                "    let _ = topic::decode(&[]);\n",
                tag,
            );
            let _ = fs::remove_dir_all(&root);
        }

        // Wrong section count is an explicit parse error.
        store.insert_service("nav_msgs", "Broken", "uint8 a\n");
        match translate_service(&store, "nav_msgs/srv/Broken", &BoundsPolicy::default()) {
            Err(Ros2Error::Parse { .. }) => {}
            other => unreachable!("expected section parse error, got {other:?}"),
        }
    }

    /// REQ: REQ-TOOL-087 — `wstring` (UTF-16 CDR) and legacy `time`/`duration`
    /// aliases translate and decode end to end.
    #[test]
    fn wide_string_and_time_alias_translate() {
        let store = fixture_store();
        let tr = translate(&store, "demo_msgs/Wide", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert!(tr.schema.contains("label: string[32]"), "{}", tr.schema);
        assert!(
            tr.schema.contains("names: string[64][<=64]"),
            "{}",
            tr.schema
        );
        assert!(
            tr.rust_mapping.contains("read_wstring"),
            "{}",
            tr.rust_mapping
        );
        let root = scratch("wide");
        let (target, mapping) = generate(&tr, &root);
        let body = r#"
    let mut w = W::new();
    w.u32(5);
    for u in "héllo".encode_utf16() { w.b.extend_from_slice(&u.to_le_bytes()); }
    w.u32(1);
    w.u32(2);
    w.b.push(b'a');
    w.b.push(0);
    w.i32(1);
    w.u32(2);
    w.i32(3);
    w.u32(4);
    let mut dst = [0u8; mapping::SAMPLE_MAX];
    let n = mapping::cdr_to_drm(&w.b, &mut dst).expect("cdr_to_drm");
    let _decoded = topic::decode(&dst[..n]).expect("decode");
    assert!(dst.windows(6).any(|win| win == "héllo".as_bytes()));
"#;
        compile_and_run(&root, &target, &mapping, body, "wide");
        let _ = fs::remove_dir_all(&root);
    }

    /// REQ: REQ-TOOL-087 — field default values (Jazzy `.msg` syntax) are not
    /// wire fields but must not drop the field when a string default contains
    /// `=`.
    #[test]
    fn field_default_values_parse_as_fields() {
        let store = fixture_store();
        let tr = translate(&store, "demo_msgs/Defaults", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert!(tr.schema.contains("x: u8"), "{}", tr.schema);
        assert!(tr.schema.contains("name: string[64]"), "{}", tr.schema);
        assert!(tr.schema.contains("samples: i32[<=64]"), "{}", tr.schema);
        let root = scratch("defaults");
        let (target, mapping) = generate(&tr, &root);
        let body = r#"
    let mut w = W::new();
    w.u8(7);
    w.string("hi");
    w.u32(2);
    w.i32(1);
    w.i32(2);
    let mut dst = [0u8; mapping::SAMPLE_MAX];
    let n = mapping::cdr_to_drm(&w.b, &mut dst).expect("cdr_to_drm");
    let decoded = topic::decode(&dst[..n]).expect("decode");
    assert_eq!(decoded.x, 7);
"#;
        compile_and_run(&root, &target, &mapping, body, "defaults");
        let _ = fs::remove_dir_all(&root);
    }

    /// REQ: REQ-TOOL-087 — a nested field-less message (`std_msgs/Empty`) is a
    /// marker value on the wire; it becomes a one-byte placeholder record and
    /// consumes no CDR bytes.
    #[test]
    fn nested_empty_message_consumes_no_cdr_bytes() {
        let store = fixture_store();
        let tr = translate(&store, "demo_msgs/HasEmpty", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert!(tr.schema.contains("record StdMsgsEmpty"), "{}", tr.schema);
        assert!(tr.schema.contains("empty: u8"), "{}", tr.schema);
        let root = scratch("empty-nested");
        let (target, mapping) = generate(&tr, &root);
        let body = r#"
    let mut w = W::new();
    w.u16(7);
    let mut dst = [0u8; mapping::SAMPLE_MAX];
    let n = mapping::cdr_to_drm(&w.b, &mut dst).expect("cdr_to_drm");
    let decoded = topic::decode(&dst[..n]).expect("decode");
    assert_eq!(decoded.code, 7);
"#;
        compile_and_run(&root, &target, &mapping, body, "empty-nested");
        let _ = fs::remove_dir_all(&root);
    }

    /// REQ: REQ-TOOL-087 — explicit failures for recursive/unsupported/unknown.
    #[test]
    fn translator_reports_explicit_errors() {
        let store = fixture_store();
        let policy = BoundsPolicy::default();
        match translate(&store, "loop_msgs/A", &policy) {
            Err(Ros2Error::Recursive(_)) => {}
            other => unreachable!("expected recursive error, got {other:?}"),
        }
        match translate(&store, "bad_msgs/Multi", &policy) {
            Err(Ros2Error::Unsupported(_)) => {}
            other => unreachable!("expected unsupported error, got {other:?}"),
        }
        match translate(&store, "no_such/Msg", &policy) {
            Err(Ros2Error::UnknownMessage(_)) => {}
            other => unreachable!("expected unknown message, got {other:?}"),
        }
        let mut zero = policy;
        zero.string_bound = 0;
        match translate(&store, "sensor_msgs/JointState", &zero) {
            Err(Ros2Error::InvalidBound(_)) => {}
            other => unreachable!("expected invalid bound, got {other:?}"),
        }
        match translate(&store, "bad_msgs/BadBound", &policy) {
            Err(Ros2Error::Parse { .. }) => {}
            other => unreachable!("expected parse error for bad string bound, got {other:?}"),
        }
    }

    /// REQ: REQ-TOOL-087 — native DRM application reads `JointState` fields
    /// from a ROS CDR payload without interpreting CDR.
    #[test]
    fn joint_state_cdr_reads_as_native_drm_fields() {
        let store = fixture_store();
        let tr = translate(&store, "sensor_msgs/JointState", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert_eq!(tr.topic, "sensor_msgs/joint_state");
        assert!(tr.schema.contains("record StdMsgsHeader"), "{}", tr.schema);
        let root = scratch("joint");
        let (target, mapping) = generate(&tr, &root);
        compile_and_run(
            &root,
            &target,
            &mapping,
            r#"
    let mut w = W::new();
    w.i32(7); w.u32(9); w.string("map");
    w.u32(2); w.string("a"); w.string("bc");
    w.u32(2); w.f64(1.25); w.f64(-2.5);
    w.u32(1); w.f64(0.5);
    w.u32(0);
    let payload = w.b;
    let mut buf = [0u8; mapping::SAMPLE_MAX];
    let n = mapping::cdr_to_drm(&payload, &mut buf).expect("cdr_to_drm");
    let out = topic::decode(&buf[..n]).expect("drm decode");
    assert_eq!(out.header.stamp.sec, 7);
    assert_eq!(out.header.stamp.nanosec, 9);
    assert_eq!(out.header.frame_id_len, 3);
    assert_eq!(&out.header.frame_id[..3], b"map");
    assert_eq!(out.name_len, 2);
    assert_eq!(out.name_elen[0], 1);
    assert_eq!(&out.name[0][..1], b"a");
    assert_eq!(out.name_elen[1], 2);
    assert_eq!(&out.name[1][..2], b"bc");
    assert_eq!(out.position_len, 2);
    assert_eq!(out.position[0], 1.25);
    assert_eq!(out.position[1], -2.5);
    assert_eq!(out.velocity_len, 1);
    assert_eq!(out.velocity[0], 0.5);
    assert_eq!(out.effort_len, 0);

    // Truncated input fails explicitly.
    assert!(mapping::cdr_to_drm(&payload[..payload.len() - 1], &mut buf).is_err());
    // Trailing byte fails explicitly.
    let mut extra = payload.clone();
    extra.push(0);
    assert_eq!(mapping::cdr_to_drm(&extra, &mut buf), Err(drm_cdr::CdrError::TrailingBytes));
    // Over-bound sequence count fails explicitly.
    let mut over = W::new();
    over.i32(0); over.u32(0); over.string("map");
    over.u32(65);
    over.b.extend(std::iter::repeat_n(0u8, 400));
    assert_eq!(mapping::cdr_to_drm(&over.b, &mut buf), Err(drm_cdr::CdrError::BoundExceeded));
    // Over-bound string fails explicitly.
    let mut long = W::new();
    long.i32(0); long.u32(0); long.string(&"x".repeat(65));
    assert_eq!(mapping::cdr_to_drm(&long.b, &mut buf), Err(drm_cdr::CdrError::BoundExceeded));
"#,
            "joint",
        );
    }

    /// REQ: REQ-TOOL-087 — nested record arrays (Path/PoseStamped/Pose) map to
    /// native DRM fields.
    #[test]
    fn path_cdr_reads_as_native_drm_fields() {
        let store = fixture_store();
        let tr = translate(&store, "nav_msgs/Path", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert_eq!(tr.topic, "nav_msgs/path");
        assert!(
            tr.schema.contains("record GeometryMsgsPoseStamped"),
            "{}",
            tr.schema
        );
        let root = scratch("path");
        let (target, mapping) = generate(&tr, &root);
        compile_and_run(
            &root,
            &target,
            &mapping,
            r#"
    let mut w = W::new();
    w.i32(1); w.u32(2); w.string("world");
    w.u32(2);
    w.i32(3); w.u32(4); w.string("a");
    w.f64(1.0); w.f64(2.0); w.f64(3.0);
    w.f64(0.0); w.f64(0.0); w.f64(0.0); w.f64(1.0);
    w.i32(5); w.u32(6); w.string("b");
    w.f64(4.0); w.f64(5.0); w.f64(6.0);
    w.f64(1.0); w.f64(0.0); w.f64(0.0); w.f64(0.0);
    let payload = w.b;
    let mut buf = [0u8; mapping::SAMPLE_MAX];
    let n = mapping::cdr_to_drm(&payload, &mut buf).expect("cdr_to_drm");
    let out = topic::decode(&buf[..n]).expect("drm decode");
    assert_eq!(out.header.frame_id_len, 5);
    assert_eq!(&out.header.frame_id[..5], b"world");
    assert_eq!(out.poses_len, 2);
    assert_eq!(out.poses[0].pose.position.x, 1.0);
    assert_eq!(out.poses[0].pose.position.z, 3.0);
    assert_eq!(out.poses[0].pose.orientation.w, 1.0);
    assert_eq!(out.poses[1].pose.position.y, 5.0);
    assert_eq!(out.poses[1].pose.orientation.x, 1.0);
    assert_eq!(out.poses[1].header.frame_id_len, 1);
    assert_eq!(&out.poses[1].header.frame_id[..1], b"b");
"#,
            "path",
        );
    }

    /// REQ: REQ-TOOL-087 — `LaserScan` and `Image` (byte blob) translate with
    /// explicit bounds; the policy's bytes bound is applied.
    #[test]
    fn laser_scan_and_image_translate() {
        let store = fixture_store();
        let policy = BoundsPolicy {
            array_bound: 2048,
            bytes_bound: 65536,
            ..BoundsPolicy::default()
        };
        let scan = translate(&store, "sensor_msgs/LaserScan", &policy)
            .unwrap_or_else(|e| unreachable!("scan: {e}"));
        assert!(
            scan.schema.contains("ranges: f32[<=2048]"),
            "{}",
            scan.schema
        );
        let image = translate(&store, "sensor_msgs/Image", &policy)
            .unwrap_or_else(|e| unreachable!("image: {e}"));
        assert!(
            image.schema.contains("data: bytes[<=65536]"),
            "{}",
            image.schema
        );
    }

    /// REQ: REQ-TOOL-087 — `load_dir` scans `<pkg>/msg/*.msg` trees.
    #[test]
    fn load_dir_scans_message_tree() {
        let root = scratch("tree");
        let msg_dir = root.join("sensor_msgs/msg");
        fs::create_dir_all(&msg_dir).unwrap_or_else(|e| unreachable!("mkdir: {e}"));
        fs::write(
            msg_dir.join("JointState.msg"),
            "std_msgs/Header header\nstring[] name\n",
        )
        .unwrap_or_else(|e| unreachable!("write: {e}"));
        let header_dir = root.join("std_msgs/msg");
        fs::create_dir_all(&header_dir).unwrap_or_else(|e| unreachable!("mkdir: {e}"));
        fs::write(
            header_dir.join("Header.msg"),
            "builtin_interfaces/Time stamp\nstring frame_id\n",
        )
        .unwrap_or_else(|e| unreachable!("write: {e}"));
        let time_dir = root.join("builtin_interfaces/msg");
        fs::create_dir_all(&time_dir).unwrap_or_else(|e| unreachable!("mkdir: {e}"));
        fs::write(time_dir.join("Time.msg"), "int32 sec\nuint32 nanosec\n")
            .unwrap_or_else(|e| unreachable!("write: {e}"));
        let store = Ros2Store::load_dir(&root).unwrap_or_else(|e| unreachable!("load: {e}"));
        let tr = translate(&store, "sensor_msgs/JointState", &BoundsPolicy::default())
            .unwrap_or_else(|e| unreachable!("translate: {e}"));
        assert_eq!(tr.topic, "sensor_msgs/joint_state");
        assert_eq!(store.keys().len(), 3);
    }
}
