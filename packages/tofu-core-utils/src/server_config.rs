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
