//! #202: `permissions.defaultMode` decides the permission mode at start. A fresh install starts
//! in `standard`; a project may lower the user's mode but never raise it.

use oxa_config::Settings;
use oxa_proto::PermissionMode;
use serde_json::{json, Value};

fn mode(user: Value, project: Value) -> PermissionMode {
    Settings::from_values(user, project).default_permission_mode()
}

fn dm(m: &str) -> Value {
    json!({ "permissions": { "defaultMode": m } })
}

#[test]
fn a_fresh_install_starts_in_standard() {
    assert_eq!(mode(json!({}), Value::Null), PermissionMode::Standard);
}

#[test]
fn the_users_saved_default_is_used() {
    for m in ["standard", "auto", "ask", "plan"] {
        assert_eq!(mode(dm(m), Value::Null).as_str(), m);
    }
}

#[test]
fn a_project_may_lower_but_never_raise() {
    // Lower: taken.
    assert_eq!(mode(dm("standard"), dm("ask")), PermissionMode::Ask);
    assert_eq!(mode(dm("auto"), dm("plan")), PermissionMode::Plan);
    assert_eq!(mode(json!({}), dm("ask")), PermissionMode::Ask);
    // Raise: ignored, the user's mode stands.
    assert_eq!(mode(dm("auto"), dm("standard")), PermissionMode::Auto);
    assert_eq!(mode(dm("ask"), dm("standard")), PermissionMode::Ask);
    assert_eq!(mode(dm("ask"), dm("auto")), PermissionMode::Ask);
    assert_eq!(mode(dm("plan"), dm("standard")), PermissionMode::Plan);
}

#[test]
fn an_unknown_value_is_reported_and_ignored() {
    let s = Settings::from_values(dm("root"), Value::Null);
    assert_eq!(s.default_permission_mode(), PermissionMode::Standard);
}

#[test]
fn the_cli_yolo_alias_is_not_a_settings_value() {
    let s = Settings::from_values(dm("yolo"), Value::Null);
    assert_eq!(s.permission_mode_or(PermissionMode::Auto), PermissionMode::Auto);
    assert!(!oxa_config::validate(&dm("yolo"), "settings.json").is_empty());
}
