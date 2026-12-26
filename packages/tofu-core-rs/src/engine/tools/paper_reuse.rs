//! In-port, validated visual judgments only. No workspace file can seed this cache.
use crate::engine::{provider_routing::ResolvedProviderRoute, types::MessageImage};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex};
use tofu_research::research::figure_workshop::DualChannelJudgeVerdict;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paper_reuse_keys_distinguish_requests_and_normalize_object_order() {
        let key = |args: Value| panel_key(1, "t", "v", &args, "pdf");
        let first = key(json!({"a":1,"models":["x","y"]}));
        assert_eq!(first, key(json!({"models":["x","y"],"a":1})));
        assert_ne!(first, key(json!({"a":1,"models":["y","x"]})));
        for (owner, tenant, venue, pdf) in [
            (2, "t", "v", "pdf"),
            (1, "other", "v", "pdf"),
            (1, "t", "v2", "pdf"),
            (1, "t", "v", "new"),
        ] {
            assert_ne!(
                first,
                panel_key(
                    owner,
                    tenant,
                    venue,
                    &json!({"a":1,"models":["x","y"]}),
                    pdf
                )
            );
        }
    }
    #[test]
    fn visual_key_requires_routes_and_binds_prompt_pixels_and_route_revision() {
        use super::super::media_inspect::build_verified_tool_image;
        use crate::engine::provider_routing::test_resolved_media_route;
        let mut route = test_resolved_media_route("p", "https://example.org", "c", "m", "wire");
        let key = |prompt: &str, pixel: u8, routes: &[ResolvedProviderRoute]| {
            let image = build_verified_tool_image("image/png", vec![pixel]);
            visual_key(&[prompt], routes, std::iter::once(&image))
        };
        assert!(key("a", 1, &[]).is_none());
        let routes = std::slice::from_ref(&route);
        let first = key("a", 1, routes).unwrap();
        assert_eq!(first, key("a", 1, routes).unwrap());
        assert_ne!(first, key("b", 1, routes).unwrap());
        assert_ne!(first, key("a", 2, routes).unwrap());
        route.revision += 1;
        assert_ne!(first, key("a", 1, &[route]).unwrap());
    }
    #[test]
    fn paper_reuse_frames_inputs() {
        assert_ne!(fingerprint(&["ab", "c"]), fingerprint(&["a", "bc"]));
    }
}

fn fingerprint(fields: &[&str]) -> String {
    let mut hash = Sha256::new();
    for field in fields {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub(super) fn panel_key(owner: u64, tenant: &str, venue: &str, args: &Value, pdf: &str) -> String {
    let mut input = json!([owner, tenant, venue, args, pdf]);
    input.sort_all_objects();
    fingerprint(&["panel/v1", &input.to_string()])
}

#[derive(Default)]
pub(crate) struct VisualMemo(Mutex<HashMap<String, DualChannelJudgeVerdict>>);
impl VisualMemo {
    pub(super) fn lookup(&self, key: &str) -> Option<DualChannelJudgeVerdict> {
        self.0.lock().ok()?.get(key).cloned()
    }
    pub(super) fn remember(&self, key: String, v: &DualChannelJudgeVerdict) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(key, v.clone());
        }
    }
}

pub(super) fn visual_key<'a>(
    fields: &[&str],
    routes: &[ResolvedProviderRoute],
    images: impl Iterator<Item = &'a MessageImage>,
) -> Option<String> {
    if routes.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(fingerprint(fields));
    hash.update((routes.len() as u64).to_le_bytes());
    for r in routes {
        hash.update(Sha256::digest(
            json!([
                r.provider_id,
                r.base_url,
                r.max_output_tokens,
                r.context_window,
                r.offering_id,
                r.deployment_id,
                r.connection_id,
                r.credential_id,
                r.creator_id,
                r.logical_model_id,
                r.wire_model_id,
                r.account_id,
                r.revision,
                r.inference_profile
            ])
            .to_string(),
        ));
    }
    for image in images {
        hash.update(Sha256::digest(image.mime()?));
        hash.update(Sha256::digest(image.bytes()?));
    }
    Some(format!("{:x}", hash.finalize()))
}
