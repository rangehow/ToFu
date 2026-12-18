//! Persisted conversation model-choice normalization.
//!
//! `model`, `preset`, and `modelRef` are one routing choice. Partial settings
//! patches must not leave a stored conversation with a model name that
//! disagrees with its routed reference, and a valid `{creator_id, model_id}`
//! reference binds the stored `model`/`preset` to its `model_id`.

use serde_json::{Map, Value};

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn creator_model_ref_id(settings: &Map<String, Value>) -> Option<String> {
    let reference = settings.get("modelRef")?.as_object()?;
    if reference.len() != 2
        || !reference.contains_key("creator_id")
        || !reference.contains_key("model_id")
    {
        return None;
    }
    non_empty_str(reference.get("creator_id"))?;
    non_empty_str(reference.get("model_id")).map(str::to_owned)
}

fn has_reference(settings: &Map<String, Value>) -> bool {
    settings
        .get("modelRef")
        .and_then(Value::as_object)
        .is_some_and(|reference| !reference.is_empty())
}

/// Reconcile the persisted `model`/`preset`/`modelRef` triple after merging
/// `updates` into `settings`.
///
/// - A partial update that sets `model` without `modelRef` drops a stale
///   reference (and clears `preferredProviderId`, matching the composer's
///   model-change contract) while keeping `preset` aligned.
/// - Otherwise, a valid `{creator_id, model_id}` reference binds the stored
///   `model` and `preset` to its `model_id`.
pub fn normalize_conversation_model_choice(
    settings: &mut Map<String, Value>,
    updates: Option<&Map<String, Value>>,
) {
    let patch_has_model = updates.is_some_and(|patch| patch.contains_key("model"));
    let patch_has_ref = updates.is_some_and(|patch| patch.contains_key("modelRef"));
    let patch_model = updates
        .and_then(|patch| non_empty_str(patch.get("model")))
        .map(str::to_owned);

    if patch_has_model && !patch_has_ref {
        if let Some(model) = patch_model {
            let ref_matches =
                creator_model_ref_id(settings).is_some_and(|referenced| referenced == model);
            if !ref_matches && has_reference(settings) {
                settings.insert("modelRef".to_owned(), Value::Null);
                settings.insert(
                    "preferredProviderId".to_owned(),
                    Value::String(String::new()),
                );
            }
            settings.insert("preset".to_owned(), Value::String(model));
        } else {
            settings.insert("modelRef".to_owned(), Value::Null);
            settings.insert(
                "preferredProviderId".to_owned(),
                Value::String(String::new()),
            );
            settings.remove("preset");
        }
        return;
    }

    if let Some(referenced) = creator_model_ref_id(settings) {
        let model_matches =
            non_empty_str(settings.get("model")).is_some_and(|model| model == referenced);
        if !model_matches {
            settings.insert("model".to_owned(), Value::String(referenced.clone()));
        }
        let preset_matches =
            non_empty_str(settings.get("preset")).is_some_and(|preset| preset == referenced);
        if !preset_matches {
            settings.insert("preset".to_owned(), Value::String(referenced));
        }
        return;
    }

    let touched_choice =
        updates.is_some_and(|patch| patch.contains_key("model") || patch.contains_key("modelRef"));
    if touched_choice || updates.is_none() {
        match non_empty_str(settings.get("model")).map(str::to_owned) {
            Some(model) => {
                if touched_choice || non_empty_str(settings.get("preset")).is_none() {
                    settings.insert("preset".to_owned(), Value::String(model));
                }
            }
            None if touched_choice => {
                settings.remove("preset");
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn model_only_patch_clears_a_stale_reference_and_keeps_preset_aligned() {
        let mut settings = map(json!({
            "model": "deepseek-v4.1-flash-1017",
            "preset": "deepseek-v4.1-flash-1017",
            "modelRef": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"},
            "preferredProviderId": "opencode_go"
        }));
        let patch = map(json!({"model": "deepseek-v4.1-flash-1214"}));
        settings.extend(patch.clone());
        normalize_conversation_model_choice(&mut settings, Some(&patch));
        assert_eq!(
            Value::Object(settings),
            json!({
                "model": "deepseek-v4.1-flash-1214",
                "preset": "deepseek-v4.1-flash-1214",
                "modelRef": null,
                "preferredProviderId": ""
            })
        );
    }

    #[test]
    fn model_only_patch_keeps_a_matching_reference() {
        let mut settings = map(json!({
            "model": "gpt-5",
            "preset": "gpt-5",
            "modelRef": {"creator_id": "openai", "model_id": "gpt-5"},
            "preferredProviderId": "owner-openai"
        }));
        let patch = map(json!({"model": "gpt-5"}));
        normalize_conversation_model_choice(&mut settings, Some(&patch));
        assert_eq!(
            settings.get("modelRef"),
            Some(&json!({"creator_id": "openai", "model_id": "gpt-5"}))
        );
        assert_eq!(
            settings.get("preferredProviderId"),
            Some(&json!("owner-openai"))
        );
    }

    #[test]
    fn routed_reference_binds_model_and_preset_and_heals_split_choices() {
        for (updates, expected_model) in [
            (None, "claude-opus-5.5"),
            (
                Some(map(json!({"thinkingDepth": "max"}))),
                "claude-opus-5.5",
            ),
            (
                Some(map(json!({
                    "model": "gpt-6-sol",
                    "modelRef": {"creator_id": "anthropic", "model_id": "claude-opus-5.5"}
                }))),
                "claude-opus-5.5",
            ),
            (
                Some(map(json!({
                    "modelRef": {"creator_id": "anthropic", "model_id": "claude-opus-5.5"}
                }))),
                "claude-opus-5.5",
            ),
        ] {
            let mut settings = map(json!({
                "model": "kimi-k3.1-pro",
                "preset": "kimi-k3.1-pro",
                "modelRef": {"creator_id": "anthropic", "model_id": "claude-opus-5.5"}
            }));
            normalize_conversation_model_choice(&mut settings, updates.as_ref());
            assert_eq!(settings.get("model"), Some(&json!(expected_model)));
            assert_eq!(settings.get("preset"), Some(&json!(expected_model)));
        }
    }

    #[test]
    fn clearing_model_clears_the_reference_and_offering_reference_is_dropped_on_model_change() {
        let mut settings = map(json!({
            "model": "plain-model",
            "preset": "plain-model",
            "modelRef": {"provider_id": "owner-provider", "offering_id": "off_1"}
        }));
        let patch = map(json!({"model": "next-model"}));
        normalize_conversation_model_choice(&mut settings, Some(&patch));
        assert_eq!(settings.get("modelRef"), Some(&Value::Null));
        assert_eq!(settings.get("preset"), Some(&json!("next-model")));

        let patch = map(json!({"model": null}));
        normalize_conversation_model_choice(&mut settings, Some(&patch));
        assert_eq!(settings.get("modelRef"), Some(&Value::Null));
        assert!(settings.get("preset").is_none());
    }
}
