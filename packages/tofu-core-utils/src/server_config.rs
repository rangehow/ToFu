//! Shared source for saved and shipped server defaults.

use serde_json::{Map, Value};
use std::path::Path;
use std::sync::OnceLock;

#[cfg(unix)]
pub mod lock;

pub fn static_document() -> &'static Value {
    static DOCUMENT: OnceLock<Value> = OnceLock::new();
    DOCUMENT.get_or_init(|| {
        serde_json::from_str(include_str!("server_config_static.json"))
            .expect("shipped server configuration document")
    })
}

pub fn read_saved(directory: &Path) -> Map<String, Value> {
    std::fs::read(directory.join("server_config.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn default_conversation_model(saved: &Map<String, Value>) -> String {
    [
        saved
            .get("model_defaults")
            .and_then(|defaults| defaults.get("default_model")),
        saved
            .get("models")
            .and_then(|models| models.get("LLM_MODEL")),
        static_document().pointer("/default_model_defaults/default_model"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|model| !model.is_empty())
    .unwrap_or_default()
    .to_owned()
}

pub fn default_conversation_provider(saved: &Map<String, Value>) -> String {
    saved
        .get("model_defaults")
        .and_then(|defaults| defaults.get("default_provider_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

pub fn default_fallback_model(saved: &Map<String, Value>) -> String {
    [
        saved
            .get("model_defaults")
            .and_then(|defaults| defaults.get("fallback_model")),
        saved
            .get("models")
            .and_then(|models| models.get("FALLBACK_MODEL")),
        static_document().pointer("/default_model_defaults/fallback_model"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|model| !model.is_empty())
    .unwrap_or_default()
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_saved_defaults_precedence_and_lock_acquire() {
        let dir = tempfile::tempdir().unwrap();
        // Missing file -> empty map, falls back to static document default model
        let missing = read_saved(dir.path());
        assert!(missing.is_empty());
        assert!(!default_conversation_model(&missing).is_empty());
        assert_eq!(default_conversation_provider(&missing), "");

        // Corrupt JSON -> empty map
        let cfg_path = dir.path().join("server_config.json");
        std::fs::write(&cfg_path, "{broken").unwrap();
        assert!(read_saved(dir.path()).is_empty());

        // Legacy models.LLM_MODEL used when model_defaults.default_model absent
        std::fs::write(&cfg_path, r#"{"models":{"LLM_MODEL":"  legacy-m  "}}"#).unwrap();
        let saved_legacy = read_saved(dir.path());
        assert_eq!(default_conversation_model(&saved_legacy), "legacy-m");

        // model_defaults.default_model takes precedence over models.LLM_MODEL
        std::fs::write(
            &cfg_path,
            r#"{"models":{"LLM_MODEL":"legacy-m"},"model_defaults":{"default_model":"  primary-m  ","default_provider_id":"  openai  "}}"#,
        )
        .unwrap();
        let saved = read_saved(dir.path());
        assert_eq!(default_conversation_model(&saved), "primary-m");
        assert_eq!(default_conversation_provider(&saved), "openai");

        // Lock acquisition creates sibling .json.lock regular file and rejects symlink lock
        #[cfg(unix)]
        {
            let lock_file = lock::acquire(&cfg_path).unwrap();
            assert!(cfg_path.with_extension("json.lock").is_file());
            drop(lock_file);

            let target = dir.path().join("real.lock");
            std::fs::write(&target, b"").unwrap();
            let sym_cfg = dir.path().join("sym.json");
            std::os::unix::fs::symlink(&target, sym_cfg.with_extension("json.lock")).unwrap();
            let err = lock::acquire(&sym_cfg).unwrap_err();
            assert_ne!(err.kind(), std::io::ErrorKind::NotFound);
        }
    }
}
