//! `drm ros2 import` — build-time ROS 2 message translator (Phase 5).
//! Writes `<out>/packages/<pkg>/topics/<stem>.drm` and the generated Rust
//! CDR-to-canonical mapping module under `<out>/.drm/ros2/<pkg>/<stem>.rs`.
//! REQ: REQ-TOOL-087.

use std::path::{Path, PathBuf};

use drm_workspace::ros2::{
    BoundsPolicy, Ros2Error, Ros2Store, Translation, translate, translate_action, translate_service,
};

use crate::error::CliError;

/// Translates one target (message, service, or action) into its DRM
/// translation parts.
/// REQ: REQ-TOOL-087.
fn translate_target(
    store: &Ros2Store,
    target: &str,
    policy: &BoundsPolicy,
) -> Result<Vec<(&'static str, Translation)>, Ros2Error> {
    let parts: Vec<&str> = target.split('/').collect();
    match parts.as_slice() {
        [_pkg, "srv", _] => {
            let srv = translate_service(store, target, policy)?;
            Ok(vec![("request", srv.request), ("response", srv.response)])
        }
        [_pkg, "action", _] => {
            let act = translate_action(store, target, policy)?;
            Ok(vec![
                ("goal", act.goal),
                ("result", act.result),
                ("feedback", act.feedback),
            ])
        }
        _ => Ok(vec![("", translate(store, target, policy)?)]),
    }
}

/// Writes one translation's schema and mapping files.
/// REQ: REQ-TOOL-087.
fn write_translation(
    out_root: &Path,
    target: &str,
    part: &str,
    tr: &Translation,
) -> Result<(), CliError> {
    let topic_dir = out_root.join("packages").join(&tr.package).join("topics");
    std::fs::create_dir_all(&topic_dir)
        .map_err(|e| CliError::Io(format!("{}: {e}", topic_dir.display())))?;
    let drm_path = topic_dir.join(format!("{}.drm", tr.topic_stem));
    std::fs::write(&drm_path, &tr.schema)
        .map_err(|e| CliError::Io(format!("{}: {e}", drm_path.display())))?;
    let map_dir = out_root.join(".drm").join("ros2").join(&tr.package);
    std::fs::create_dir_all(&map_dir)
        .map_err(|e| CliError::Io(format!("{}: {e}", map_dir.display())))?;
    let map_path = map_dir.join(format!("{}.rs", tr.topic_stem));
    std::fs::write(&map_path, &tr.rust_mapping)
        .map_err(|e| CliError::Io(format!("{}: {e}", map_path.display())))?;
    if part.is_empty() {
        println!(
            "ros2: {target} -> {} (sample_max {}, {} bytes)",
            tr.topic,
            tr.layout.sample_max,
            tr.schema.len()
        );
    } else {
        println!(
            "ros2: {target} ({part}) -> {} (sample_max {}, {} bytes)",
            tr.topic,
            tr.layout.sample_max,
            tr.schema.len()
        );
    }
    Ok(())
}

/// Runs `drm ros2 import`. `pkg/*` expands to every interface (message,
/// service, action) in that package; explicit targets fail on the first error.
/// REQ: REQ-TOOL-087.
///
/// # Errors
/// [`CliError::Io`] on scan/write/translation failure, [`CliError::NotFound`]
/// when a wildcard package has no interfaces.
pub fn run(
    workspace: &Path,
    root: &str,
    targets: &[String],
    out: Option<&str>,
    policy: &BoundsPolicy,
) -> Result<(), CliError> {
    let root = Path::new(root);
    let out_root = out.map_or_else(|| workspace.to_path_buf(), PathBuf::from);
    let store = Ros2Store::load_dir(root).map_err(|e| CliError::Io(e.to_string()))?;

    let mut expanded: Vec<(String, bool)> = Vec::new();
    for target in targets {
        if let Some(pkg) = target.strip_suffix("/*") {
            let prefix = format!("{pkg}/");
            let mut found = false;
            for key in store.interface_keys() {
                if key.starts_with(&prefix) {
                    expanded.push((key, false));
                    found = true;
                }
            }
            if !found {
                return Err(CliError::NotFound(format!(
                    "no interfaces found for package `{pkg}` under {}",
                    root.display()
                )));
            }
        } else {
            expanded.push((target.clone(), true));
        }
    }

    let mut translated = 0_usize;
    let mut failures = 0_usize;
    for (target, explicit) in expanded {
        match translate_target(&store, &target, policy) {
            Ok(parts) => {
                for (part, tr) in parts {
                    write_translation(&out_root, &target, part, &tr)?;
                    translated += 1;
                }
            }
            Err(e) => {
                if explicit {
                    return Err(CliError::Io(e.to_string()));
                }
                eprintln!("drm: {e}");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        return Err(CliError::Io(format!(
            "ros2: {failures} interface(s) could not be translated"
        )));
    }
    println!("ros2: translated {translated} interface part(s)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::run;
    use drm_workspace::ros2::BoundsPolicy;

    /// REQ: REQ-TOOL-087 — `drm ros2 import` writes schema + mapping files.
    #[test]
    fn import_writes_schema_and_mapping() {
        let root = std::env::temp_dir().join(format!("drm-cli-ros2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let msg_dir = root.join("src/sensor_msgs/msg");
        fs::create_dir_all(&msg_dir).unwrap_or_else(|e| unreachable!("{e}"));
        fs::write(
            msg_dir.join("JointState.msg"),
            "string[] name\nfloat64[] position\n",
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
        let out = root.join("ws");
        let result = run(
            &out,
            root.join("src").to_str().unwrap_or(""),
            &["sensor_msgs/JointState".to_string()],
            None,
            &BoundsPolicy::default(),
        );
        assert!(result.is_ok(), "{result:?}");
        let drm = out.join("packages/sensor_msgs/topics/joint_state.drm");
        assert!(drm.is_file());
        let schema = fs::read_to_string(&drm).unwrap_or_else(|e| unreachable!("{e}"));
        assert!(schema.contains("name: string[64][<=64]"), "{schema}");
        let mapping = out.join(".drm/ros2/sensor_msgs/joint_state.rs");
        assert!(mapping.is_file());
        let _ = fs::remove_dir_all(&root);
    }

    /// REQ: REQ-TOOL-087 — wildcard import covers `.msg`, `.srv`, and `.action`
    /// interfaces in the package.
    #[test]
    fn import_writes_service_and_action_parts() {
        let root = std::env::temp_dir().join(format!("drm-cli-ros2-ia-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let pkg = root.join("src/demo_msgs");
        fs::create_dir_all(pkg.join("msg")).unwrap_or_else(|e| unreachable!("{e}"));
        fs::create_dir_all(pkg.join("srv")).unwrap_or_else(|e| unreachable!("{e}"));
        fs::create_dir_all(pkg.join("action")).unwrap_or_else(|e| unreachable!("{e}"));
        fs::write(pkg.join("msg/Point.msg"), "float64 x\nfloat64 y\n")
            .unwrap_or_else(|e| unreachable!("{e}"));
        fs::write(pkg.join("srv/Reset.srv"), "uint8 id\n---\nbool ok\n")
            .unwrap_or_else(|e| unreachable!("{e}"));
        fs::write(
            pkg.join("action/Move.action"),
            "float64 target\n---\nfloat64 reached\n---\nfloat64 progress\n",
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
        let out = root.join("ws");
        let result = run(
            &out,
            root.join("src").to_str().unwrap_or(""),
            &["demo_msgs/*".to_string()],
            None,
            &BoundsPolicy::default(),
        );
        assert!(result.is_ok(), "{result:?}");
        for stem in [
            "point",
            "reset_request",
            "reset_response",
            "move_goal",
            "move_result",
            "move_feedback",
        ] {
            assert!(
                out.join(format!("packages/demo_msgs/topics/{stem}.drm"))
                    .is_file(),
                "missing {stem}.drm"
            );
            assert!(
                out.join(format!(".drm/ros2/demo_msgs/{stem}.rs")).is_file(),
                "missing {stem}.rs"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }
}
