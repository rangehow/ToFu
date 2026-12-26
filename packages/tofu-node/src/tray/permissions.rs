//! Computer Control permission persistence and shared-folder helpers for the tray.

use crate::config;
use crate::contract;
use crate::permissions::Permissions;
use serde_json::{json, Map, Value};

/// The persisted `computer_control` blob: `(enabled, allow_* map)`. A fresh
/// install (or a malformed blob) is `(false, {})`.
pub fn load_computer_control(cfg: &Map<String, Value>) -> (bool, Map<String, Value>) {
    let Some(cc) = cfg.get("computer_control").and_then(Value::as_object) else {
        return (false, Map::new());
    };
    let keys: Vec<&str> = contract::permission_keys()
        .values()
        .filter_map(Value::as_str)
        .collect();
    let perms = cc
        .get("perms")
        .and_then(Value::as_object)
        .map(|saved| {
            saved
                .iter()
                .filter(|(k, _)| keys.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), Value::Bool(v.as_bool().unwrap_or(false))))
                .collect()
        })
        .unwrap_or_default();
    (
        cc.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        perms,
    )
}

/// Merge saved `allow_*` switches over `permissions`; unsaved tiers keep
/// their current (deny-by-default) value.
pub fn restore_permissions(permissions: &mut Permissions, saved: &Map<String, Value>) {
    for (tier, key) in contract::permission_keys() {
        if let Some(on) = key
            .as_str()
            .and_then(|k| saved.get(k))
            .and_then(Value::as_bool)
        {
            permissions.set(tier, on);
        }
    }
}

/// Persist the tray's state; called only from explicit user actions, never
/// from startup or quit, so neither can erase what the user chose.
pub fn save_computer_control(enabled: bool, permissions: &Permissions) -> Result<(), String> {
    let state = json!({"enabled": enabled, "perms": Value::Object(permissions.as_allow_map())});
    config::update(
        |cfg| {
            cfg.insert("computer_control".into(), state);
        },
        |_| true,
    )
}

pub(super) fn parse_share_roots_pairs(roots: &[Value]) -> Vec<(String, String)> {
    roots
        .iter()
        .filter_map(|entry| {
            let name = entry.get("name").and_then(Value::as_str)?.trim();
            let path = entry.get("path").and_then(Value::as_str)?.trim();
            (!name.is_empty() && !path.is_empty()).then(|| (name.to_owned(), path.to_owned()))
        })
        .collect()
}

pub(super) fn suggest_unique_root_name(folder: &str, existing: &[(String, String)]) -> String {
    let raw = std::path::Path::new(folder)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shared");
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':'))
        .take(96)
        .collect();
    let base = if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.contains("..")
    {
        "shared".to_owned()
    } else {
        cleaned
    };
    if !existing.iter().any(|(name, _)| name == &base) {
        return base;
    }
    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|(name, _)| name == &candidate) {
            return candidate;
        }
    }
    base
}
