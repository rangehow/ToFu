//! Template-supply convergence engine (template matching, face resolution,
//! probe planning, face backfill, bundle transplant, and renamed-supply
//! supersession), ported from `lib/model_routing/template_supply.py` and
//! `lib/llm_dispatch/provider_face.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use url::Url;

use crate::creator_identity::{is_claude_model, merge_keys};
use crate::domain::{NativeModelSelection, ProviderOfferingRef, MANAGED_TIER_TAGS};
use crate::headers::merge_header_layers;
use crate::inference::resolve_inference_profile;
use crate::json_util::{
    as_exact_i64, as_plain_object, py_str, py_text_or_empty, py_truthy, sha256_hex, stable_id,
};
use crate::migration::normalize_protocol;
use crate::rpc::RoutingError;
use crate::selection::CompiledAuthority;
use crate::traversal::{compile_candidates, CompileOptions};

pub const DEFAULT_FACE: &str = "default";

fn norm_url(value: Option<&Value>) -> String {
    py_text_or_empty(value)
        .trim()
        .trim_end_matches('/')
        .to_owned()
}

fn gateway_namespace(row: &Map<String, Value>) -> String {
    py_text_or_empty(row.get("gateway_namespace"))
        .trim()
        .to_owned()
}

fn url_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default()
}

fn template_urls(template: &Map<String, Value>) -> BTreeSet<String> {
    let mut urls = BTreeSet::new();
    let base = norm_url(template.get("base_url"));
    if !base.is_empty() {
        urls.insert(base);
    }
    if let Some(faces) = template.get("faces").and_then(as_plain_object) {
        for face in faces.values() {
            if let Some(fobj) = as_plain_object(face) {
                let u = norm_url(fobj.get("base_url"));
                if !u.is_empty() {
                    urls.insert(u);
                }
            }
        }
    }
    urls
}

fn access_connections<'a>(
    document: &'a Map<String, Value>,
    access_id: &str,
) -> Vec<&'a Map<String, Value>> {
    document
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .filter(|r| r.get("provider_access_id").and_then(Value::as_str) == Some(access_id))
                .collect()
        })
        .unwrap_or_default()
}

fn recipe_keys(recipe: &Map<String, Value>) -> BTreeSet<String> {
    let mut keys = merge_keys(&py_text_or_empty(recipe.get("model_id")), None);
    if let Some(wires) = recipe.get("request_ids").and_then(Value::as_array) {
        for wire in wires {
            keys.extend(merge_keys(&py_text_or_empty(Some(wire)), None));
        }
    }
    keys
}

fn known_keys(document: &Map<String, Value>, access_id: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Some(offs) = document.get("offerings").and_then(Value::as_array) {
        for row in offs {
            let Some(robj) = as_plain_object(row) else {
                continue;
            };
            if robj.get("provider_access_id").and_then(Value::as_str) != Some(access_id) {
                continue;
            }
            if let Some(model) = robj.get("model").and_then(as_plain_object) {
                keys.extend(merge_keys(&py_text_or_empty(model.get("model_id")), None));
            }
            let pending = py_text_or_empty(robj.get("pending_model_id"))
                .trim()
                .to_owned();
            if !pending.is_empty() {
                keys.extend(merge_keys(&pending, None));
            }
        }
    }
    keys
}

pub type WireFaceKey = (String, String, String, Vec<(String, String)>);

pub fn wire_face_key(
    wire: &str,
    base_url: &str,
    protocol: &str,
    conn_headers: Option<&Map<String, Value>>,
    dep_headers: Option<&Map<String, Value>>,
) -> WireFaceKey {
    let empty = Map::new();
    let merged = merge_header_layers(&[
        conn_headers.unwrap_or(&empty),
        dep_headers.unwrap_or(&empty),
    ]);
    let mut hdrs: Vec<(String, String)> = merged
        .iter()
        .map(|(k, v)| {
            let nk = if k.is_ascii() {
                k.to_ascii_lowercase()
            } else {
                k.clone()
            };
            (nk, py_str(v))
        })
        .collect();
    hdrs.sort();
    (
        wire.to_owned(),
        base_url.trim().trim_end_matches('/').to_owned(),
        normalize_protocol(Some(&Value::String(protocol.to_owned())), ""),
        hdrs,
    )
}

pub fn probe_transport_key(
    wire: &str,
    url: &str,
    protocol: &str,
    headers: &Map<String, Value>,
) -> WireFaceKey {
    let mut hashed = Map::with_capacity(headers.len());
    for (name, value) in headers {
        let s = py_str(value);
        hashed.insert(name.clone(), Value::String(sha256_hex(s.as_bytes())));
    }
    wire_face_key(wire, url, protocol, Some(&hashed), None)
}

fn known_wire_faces(document: &Map<String, Value>, access_id: &str) -> BTreeSet<WireFaceKey> {
    let connections: BTreeMap<String, &Map<String, Value>> =
        access_connections(document, access_id)
            .into_iter()
            .map(|r| (py_text_or_empty(r.get("connection_id")), r))
            .collect();
    let mut out = BTreeSet::new();
    if let Some(deps) = document.get("deployments").and_then(Value::as_array) {
        for dep in deps {
            let Some(dobj) = as_plain_object(dep) else {
                continue;
            };
            let cid = py_text_or_empty(dobj.get("connection_id"));
            let Some(conn) = connections.get(&cid) else {
                continue;
            };
            let wire = py_text_or_empty(dobj.get("wire_model_id"))
                .trim()
                .to_owned();
            if wire.is_empty() {
                continue;
            }
            out.insert(wire_face_key(
                &wire,
                &py_text_or_empty(conn.get("base_url")),
                &py_text_or_empty(conn.get("protocol")),
                conn.get("extra_headers").and_then(as_plain_object),
                dobj.get("extra_headers").and_then(as_plain_object),
            ));
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct FaceResolution {
    pub ok: bool,
    pub base_url: String,
    pub protocol: String,
    pub face_name: String,
    pub extra_headers: Map<String, Value>,
}

fn provider_faces_map(provider: &Map<String, Value>) -> Vec<(String, Map<String, Value>)> {
    let mut faces = Vec::new();
    let mut def = Map::new();
    def.insert(
        "base_url".into(),
        Value::String(py_text_or_empty(provider.get("base_url"))),
    );
    def.insert(
        "protocol".into(),
        Value::String(py_text_or_empty(provider.get("protocol"))),
    );
    def.insert(
        "responses_profile".into(),
        Value::String(py_text_or_empty(provider.get("responses_profile"))),
    );
    def.insert(
        "extra_headers".into(),
        Value::Object(
            provider
                .get("extra_headers")
                .and_then(as_plain_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    faces.push((DEFAULT_FACE.to_owned(), def));
    if let Some(declared) = provider.get("faces").and_then(as_plain_object) {
        for (raw_name, spec_val) in declared {
            let Some(spec) = as_plain_object(spec_val) else {
                continue;
            };
            let name = raw_name.trim();
            if name.is_empty() || name == DEFAULT_FACE {
                continue;
            }
            let base = {
                let b = py_text_or_empty(spec.get("base_url"));
                if b.is_empty() {
                    py_text_or_empty(provider.get("base_url"))
                } else {
                    b
                }
            };
            let mut f = Map::new();
            f.insert("base_url".into(), Value::String(base));
            f.insert(
                "protocol".into(),
                Value::String(py_text_or_empty(spec.get("protocol"))),
            );
            f.insert(
                "extra_headers".into(),
                Value::Object(
                    spec.get("extra_headers")
                        .and_then(as_plain_object)
                        .cloned()
                        .unwrap_or_default(),
                ),
            );
            faces.push((name.to_owned(), f));
        }
    }
    faces
}

fn anthropic_face_name(faces: &[(String, Map<String, Value>)]) -> Option<String> {
    for (name, spec) in faces {
        if name != DEFAULT_FACE && spec.get("protocol").and_then(Value::as_str) == Some("anthropic")
        {
            return Some(name.clone());
        }
    }
    if faces
        .iter()
        .find(|(n, _)| n == DEFAULT_FACE)
        .and_then(|(_, s)| s.get("protocol").and_then(Value::as_str))
        == Some("anthropic")
    {
        return Some(DEFAULT_FACE.to_owned());
    }
    None
}

fn entry_routing_group(entry: &Map<String, Value>) -> BTreeSet<String> {
    let mut group = BTreeSet::new();
    let mid = py_text_or_empty(entry.get("model_id")).trim().to_owned();
    if !mid.is_empty() {
        group.insert(mid.clone());
    }
    if let Some(rids) = entry.get("request_ids").and_then(Value::as_array) {
        for r in rids {
            let s = py_text_or_empty(Some(r)).trim().to_owned();
            if !s.is_empty() {
                group.insert(s);
            }
        }
    }
    if let Some(aliases) = entry.get("aliases").and_then(Value::as_array) {
        for a in aliases {
            let s = py_text_or_empty(Some(a)).trim().to_owned();
            if !s.is_empty() {
                group.insert(s);
            }
        }
    }
    group
}

pub fn resolve_face(
    provider: &Map<String, Value>,
    model_entry: &Map<String, Value>,
    wire_id: &str,
    dual_face_hosts: &BTreeSet<String>,
) -> FaceResolution {
    let faces = provider_faces_map(provider);
    let get_face = |name: &str| -> Option<&Map<String, Value>> {
        faces.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    };
    let make_ok = |spec: &Map<String, Value>, name: &str| FaceResolution {
        ok: true,
        base_url: py_text_or_empty(spec.get("base_url")),
        protocol: py_text_or_empty(spec.get("protocol")),
        face_name: name.to_owned(),
        extra_headers: spec
            .get("extra_headers")
            .and_then(as_plain_object)
            .cloned()
            .unwrap_or_default(),
    };

    let mut pinned = py_text_or_empty(model_entry.get("face")).trim().to_owned();
    if pinned.is_empty() && !wire_id.is_empty() {
        if let Some(rf) = model_entry.get("request_faces").and_then(as_plain_object) {
            pinned = py_text_or_empty(rf.get(wire_id)).trim().to_owned();
        }
    }
    if !pinned.is_empty() {
        return match get_face(&pinned) {
            Some(spec) => make_ok(spec, &pinned),
            None => FaceResolution {
                ok: false,
                base_url: String::new(),
                protocol: String::new(),
                face_name: DEFAULT_FACE.to_owned(),
                extra_headers: Map::new(),
            },
        };
    }

    let group = entry_routing_group(model_entry);
    if group.iter().any(|m| is_claude_model(m)) {
        if let Some(anth) = anthropic_face_name(&faces) {
            if let Some(spec) = get_face(&anth) {
                return make_ok(spec, &anth);
            }
        }
        let default_spec = &faces[0].1;
        let host = url_host(&py_text_or_empty(default_spec.get("base_url")));
        if dual_face_hosts.contains(&host) {
            return FaceResolution {
                ok: false,
                base_url: String::new(),
                protocol: String::new(),
                face_name: DEFAULT_FACE.to_owned(),
                extra_headers: Map::new(),
            };
        }
    }

    make_ok(&faces[0].1, DEFAULT_FACE)
}

pub fn find_template<'a>(
    document: &Map<String, Value>,
    access: &Map<String, Value>,
    templates: &'a [Value],
) -> Option<&'a Value> {
    let access_id = py_text_or_empty(access.get("provider_access_id"));
    let access_urls: BTreeSet<String> = access_connections(document, &access_id)
        .into_iter()
        .map(|r| norm_url(r.get("base_url")))
        .filter(|u| !u.is_empty())
        .collect();
    if access_urls.is_empty() {
        return None;
    }
    let prov_id = py_text_or_empty(access.get("provider_id"));
    let brand = document
        .get("providers")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .find(|p| p.get("provider_id").and_then(Value::as_str) == Some(prov_id.as_str()))
        })
        .map(|p| py_text_or_empty(p.get("brand")).trim().to_owned())
        .unwrap_or_default();
    let known = known_keys(document, &access_id);

    for tpl in templates {
        let Some(tobj) = as_plain_object(tpl) else {
            continue;
        };
        let t_urls = template_urls(tobj);
        if t_urls.is_empty() {
            continue;
        }
        let faces_map = tobj.get("faces").and_then(as_plain_object);
        let mut selector_urls: BTreeSet<String> = BTreeSet::new();
        if let Some(recipes) = tobj.get("offering_recipes").and_then(Value::as_array) {
            for r in recipes {
                if let Some(rf) = r.get("request_faces").and_then(as_plain_object) {
                    for face_val in rf.values() {
                        if let Some(fname) = face_val.as_str() {
                            if let Some(fspec) = faces_map
                                .and_then(|m| m.get(fname))
                                .and_then(as_plain_object)
                            {
                                let u = norm_url(fspec.get("base_url"));
                                if !u.is_empty() {
                                    selector_urls.insert(u);
                                }
                            }
                        }
                    }
                }
            }
        }
        let required_urls: BTreeSet<&String> = t_urls.difference(&selector_urls).collect();
        if required_urls.is_empty() || !required_urls.iter().all(|u| access_urls.contains(*u)) {
            continue;
        }
        let Some(recipes) = tobj.get("offering_recipes").and_then(Value::as_array) else {
            continue;
        };
        if recipes.is_empty() {
            continue;
        }
        let tpl_brand = py_text_or_empty(tobj.get("brand")).trim().to_owned();
        if !brand.is_empty() && brand == tpl_brand {
            return Some(tpl);
        }
        if recipes.iter().any(|r| {
            as_plain_object(r)
                .is_some_and(|robj| recipe_keys(robj).iter().any(|k| known.contains(k)))
        }) {
            return Some(tpl);
        }
    }
    None
}

pub fn probe_plan(
    document: &Map<String, Value>,
    access: &Map<String, Value>,
    template: &Map<String, Value>,
) -> (String, String, Map<String, Value>, Map<String, Value>) {
    let access_id = py_text_or_empty(access.get("provider_access_id"));
    let connections = access_connections(document, &access_id);
    let template_base = norm_url(template.get("base_url"));
    let mut declared_faces: Vec<(String, &Map<String, Value>)> = Vec::new();
    let mut face_urls: BTreeSet<String> = BTreeSet::new();
    if let Some(raw_faces) = template.get("faces").and_then(as_plain_object) {
        for (name, fval) in raw_faces {
            if let Some(fobj) = as_plain_object(fval) {
                face_urls.insert(norm_url(fobj.get("base_url")));
                declared_faces.push((name.clone(), fobj));
            }
        }
    }
    let owner_rows: Vec<&Map<String, Value>> = connections
        .iter()
        .copied()
        .filter(|r| gateway_namespace(r).is_empty())
        .collect();
    let primary = owner_rows
        .iter()
        .copied()
        .find(|r| norm_url(r.get("base_url")) == template_base)
        .or_else(|| {
            owner_rows
                .iter()
                .copied()
                .find(|r| !face_urls.contains(&norm_url(r.get("base_url"))))
        });
    let primary_cid = primary.map(|p| py_text_or_empty(p.get("connection_id")));

    let empty_hdrs = Map::new();
    let mut faces = Map::new();
    for (name, face) in declared_faces {
        let face_url = norm_url(face.get("base_url"));
        let at_url: Vec<&Map<String, Value>> = connections
            .iter()
            .copied()
            .filter(|r| norm_url(r.get("base_url")) == face_url)
            .collect();
        let matched = at_url
            .iter()
            .copied()
            .find(|r| gateway_namespace(r) == name)
            .or_else(|| {
                at_url.iter().copied().find(|r| {
                    gateway_namespace(r).is_empty()
                        && primary_cid.as_deref()
                            != Some(py_text_or_empty(r.get("connection_id")).as_str())
                })
            });
        let mut entry = face.clone();
        let effective_base = matched
            .and_then(|m| m.get("base_url"))
            .or_else(|| face.get("base_url"))
            .cloned()
            .unwrap_or(Value::Null);
        entry.insert("base_url".into(), effective_base);
        let merged_hdrs = merge_header_layers(&[
            matched
                .and_then(|m| m.get("extra_headers"))
                .and_then(as_plain_object)
                .unwrap_or(&empty_hdrs),
            face.get("extra_headers")
                .and_then(as_plain_object)
                .unwrap_or(&empty_hdrs),
        ]);
        entry.insert("extra_headers".into(), Value::Object(merged_hdrs));
        faces.insert(name, Value::Object(entry));
    }

    match primary {
        None => {
            let proto = py_text_or_empty(template.get("protocol"));
            (
                template_base,
                if proto.is_empty() {
                    "openai".to_owned()
                } else {
                    proto
                },
                faces,
                Map::new(),
            )
        }
        Some(p) => {
            let proto = py_text_or_empty(p.get("protocol"));
            (
                norm_url(p.get("base_url")),
                if proto.is_empty() {
                    "openai".to_owned()
                } else {
                    proto
                },
                faces,
                p.get("extra_headers")
                    .and_then(as_plain_object)
                    .cloned()
                    .unwrap_or_default(),
            )
        }
    }
}

pub fn missing_probe_recipes(
    document: &Map<String, Value>,
    access: &Map<String, Value>,
    template: &Map<String, Value>,
    dual_face_hosts: &BTreeSet<String>,
) -> Vec<Value> {
    let access_id = py_text_or_empty(access.get("provider_access_id"));
    let mut seen = known_wire_faces(document, &access_id);
    let (base_url, protocol, faces, headers) = probe_plan(document, access, template);
    let mut provider = Map::new();
    provider.insert("base_url".into(), Value::String(base_url));
    provider.insert("protocol".into(), Value::String(protocol));
    provider.insert("faces".into(), Value::Object(faces));
    provider.insert("extra_headers".into(), Value::Object(headers));

    let mut missing = Vec::new();
    if let Some(recipes) = template.get("offering_recipes").and_then(Value::as_array) {
        for recipe in recipes {
            let Some(robj) = as_plain_object(recipe) else {
                continue;
            };
            let wires: Vec<String> = robj
                .get("request_ids")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| a.iter().map(|v| py_text_or_empty(Some(v))).collect())
                .unwrap_or_else(|| vec![py_text_or_empty(robj.get("model_id"))]);
            let mut missing_wires = Vec::new();
            for wire in &wires {
                let res = resolve_face(&provider, robj, wire, dual_face_hosts);
                if !res.ok {
                    continue;
                }
                let cell = wire_face_key(
                    wire,
                    &res.base_url,
                    &res.protocol,
                    Some(&res.extra_headers),
                    None,
                );
                if seen.insert(cell) {
                    missing_wires.push(wire.clone());
                }
            }
            if !missing_wires.is_empty() {
                if missing_wires == wires {
                    missing.push(recipe.clone());
                } else {
                    let mut copy_r = robj.clone();
                    copy_r.insert(
                        "request_ids".into(),
                        Value::Array(missing_wires.into_iter().map(Value::String).collect()),
                    );
                    missing.push(Value::Object(copy_r));
                }
            }
        }
    }
    missing
}

pub fn recipe_probe_entry(recipe: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert(
        "model_id".into(),
        recipe.get("model_id").cloned().unwrap_or(Value::Null),
    );
    out.insert("capabilities".into(), Value::Array(Vec::new()));
    if let Some(rids) = recipe.get("request_ids").and_then(Value::as_array) {
        if !rids.is_empty() {
            out.insert("request_ids".into(), Value::Array(rids.clone()));
        }
    }
    for field in ["face", "request_faces"] {
        if let Some(v) = recipe.get(field) {
            if py_truthy(Some(v)) {
                out.insert(field.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn probe_cell_connection_headers(
    item: &[Value],
    default_url: &str,
    default_face_headers: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    if item.len() > 7 {
        return item[7]
            .get("extra_headers")
            .and_then(as_plain_object)
            .cloned()
            .unwrap_or_default();
    }
    if item.len() > 5 && norm_url(Some(&item[5])) == default_url.trim().trim_end_matches('/') {
        return default_face_headers.cloned().unwrap_or_default();
    }
    Map::new()
}

fn declares_only(current: Option<&Value>, declared: &Value) -> bool {
    if let Some(dmap) = as_plain_object(declared) {
        let Some(cmap) = current.and_then(as_plain_object) else {
            return false;
        };
        return dmap.iter().all(|(k, v)| declares_only(cmap.get(k), v));
    }
    current == Some(declared)
}

fn converge_declared_face(
    row: &mut Map<String, Value>,
    face_name: &str,
    spec: &Map<String, Value>,
) -> Result<bool, RoutingError> {
    if py_text_or_empty(row.get("gateway_namespace")) != face_name {
        return Ok(false);
    }
    let mut changed = false;
    if let Some(declared_hdrs) = spec.get("extra_headers").and_then(as_plain_object) {
        if !declared_hdrs.is_empty() {
            let headers = row
                .get("extra_headers")
                .and_then(as_plain_object)
                .cloned()
                .unwrap_or_default();
            let merged = merge_header_layers(&[&headers, declared_hdrs]);
            if merged != headers {
                row.insert("extra_headers".into(), Value::Object(merged));
                changed = true;
            }
        }
    }
    if let Some(dpn) = spec.get("responses_profile").filter(|v| py_truthy(Some(v))) {
        if row.get("responses_profile") != Some(dpn) {
            row.insert("responses_profile".into(), dpn.clone());
            changed = true;
        }
    }
    if let Some(declared_prof) = spec.get("inference_profile").and_then(as_plain_object) {
        if !declared_prof.is_empty() {
            let current = row
                .get("inference_profile")
                .and_then(as_plain_object)
                .cloned()
                .unwrap_or_default();
            if declares_only(
                Some(&Value::Object(current.clone())),
                &Value::Object(declared_prof.clone()),
            ) {
                return Ok(changed);
            }
            let mut merged = resolve_inference_profile(
                None,
                None,
                Some(&json!({"inference_profile": Value::Object(current.clone())})),
                Some(&json!({"inference_profile": Value::Object(declared_prof.clone())})),
            )?;
            let mut features = current
                .get("features")
                .and_then(as_plain_object)
                .cloned()
                .unwrap_or_default();
            if let Some(df) = declared_prof.get("features").and_then(as_plain_object) {
                for (k, v) in df {
                    features.insert(k.clone(), v.clone());
                }
            }
            if !features.is_empty() {
                merged.insert("features".into(), Value::Object(features));
            }
            if merged != current {
                row.insert("inference_profile".into(), Value::Object(merged));
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn grant_face_connection(
    working: &mut Map<String, Value>,
    access_id: &str,
    connection_id: &str,
    model_ref: &Map<String, Value>,
    wire: &str,
    source_connection_ids: &BTreeSet<String>,
) -> bool {
    let mut changed = false;
    let Some(creds) = working.get_mut("credentials").and_then(Value::as_array_mut) else {
        return false;
    };
    let creator_id = model_ref.get("creator_id");
    let model_id = model_ref.get("model_id");
    for cred in creds.iter_mut() {
        let Some(cobj) = cred.as_object_mut() else {
            continue;
        };
        if cobj.get("provider_access_id").and_then(Value::as_str) != Some(access_id) {
            continue;
        }
        let Some(auth) = cobj.get_mut("authorization").and_then(Value::as_object_mut) else {
            continue;
        };
        let has_source = auth
            .get("connection_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .any(|id| source_connection_ids.contains(id))
            });
        if !has_source {
            continue;
        }
        let has_model = auth
            .get("models")
            .and_then(Value::as_array)
            .is_some_and(|grants| {
                grants.iter().any(|g| {
                    g.get("creator_id") == creator_id
                        && g.get("model_id") == model_id
                        && !g
                            .get("excluded_wire_model_ids")
                            .and_then(Value::as_array)
                            .is_some_and(|ex| ex.iter().any(|w| w.as_str() == Some(wire)))
                })
            });
        if !has_model {
            continue;
        }
        if let Some(ids) = auth.get_mut("connection_ids").and_then(Value::as_array_mut) {
            if !ids.iter().any(|v| v.as_str() == Some(connection_id)) {
                ids.push(Value::String(connection_id.to_owned()));
                changed = true;
            }
        }
    }
    changed
}

fn inc_stat(stats: &mut Map<String, Value>, key: &str, delta: i64) {
    let cur = stats.get(key).and_then(as_exact_i64).unwrap_or(0);
    stats.insert(key.to_owned(), Value::Number((cur + delta).into()));
}

pub fn backfill_request_faces(
    working: &mut Value,
    access: &Map<String, Value>,
    template: &Map<String, Value>,
    stats: &mut Map<String, Value>,
    dual_face_hosts: &BTreeSet<String>,
) -> Result<bool, RoutingError> {
    let Some(faces) = template.get("faces").and_then(as_plain_object) else {
        return Ok(false);
    };
    let Some(wobj) = working.as_object_mut() else {
        return Ok(false);
    };
    let access_id = py_text_or_empty(access.get("provider_access_id"));
    let mut provider = Map::new();
    provider.insert(
        "id".into(),
        Value::String(py_text_or_empty(template.get("key"))),
    );
    if let Some(b) = template.get("base_url") {
        provider.insert("base_url".into(), b.clone());
    }
    if let Some(p) = template.get("protocol") {
        provider.insert("protocol".into(), p.clone());
    }
    provider.insert("faces".into(), Value::Object(faces.clone()));

    let mut connection_ids: BTreeSet<String> = BTreeSet::new();
    let mut by_url_default: BTreeMap<String, String> = BTreeMap::new();
    let mut conn_namespace_by_id: BTreeMap<String, String> = BTreeMap::new();
    if let Some(conns) = wobj.get("connections").and_then(Value::as_array) {
        for r in conns {
            let Some(cobj) = as_plain_object(r) else {
                continue;
            };
            if cobj.get("provider_access_id").and_then(Value::as_str) != Some(access_id.as_str()) {
                continue;
            }
            let cid = py_text_or_empty(cobj.get("connection_id"));
            let ns = gateway_namespace(cobj);
            connection_ids.insert(cid.clone());
            conn_namespace_by_id.insert(cid.clone(), ns.clone());
            if ns.is_empty() {
                by_url_default
                    .entry(norm_url(cobj.get("base_url")))
                    .or_insert(cid);
            }
        }
    }

    let mut changed = false;
    let mut new_connection_ids: BTreeSet<String> = BTreeSet::new();

    let recipes = template
        .get("offering_recipes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for recipe in &recipes {
        let Some(robj) = as_plain_object(recipe) else {
            continue;
        };
        let model_id = py_text_or_empty(robj.get("model_id")).trim().to_owned();
        if model_id.is_empty() {
            continue;
        }
        let empty_rf = Map::new();
        let request_faces = robj
            .get("request_faces")
            .and_then(as_plain_object)
            .unwrap_or(&empty_rf);
        let pinned: BTreeSet<String> = request_faces
            .keys()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .collect();

        let offering_info = wobj
            .get("offerings")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().filter_map(as_plain_object).find_map(|o| {
                    if o.get("provider_access_id").and_then(Value::as_str)
                        == Some(access_id.as_str())
                        && o.get("identity_state").and_then(Value::as_str) == Some("confirmed")
                        && o.get("model")
                            .and_then(as_plain_object)
                            .and_then(|m| m.get("model_id"))
                            .and_then(Value::as_str)
                            == Some(model_id.as_str())
                    {
                        Some((
                            py_text_or_empty(o.get("offering_id")),
                            o.get("model")
                                .and_then(as_plain_object)
                                .cloned()
                                .unwrap_or_default(),
                        ))
                    } else {
                        None
                    }
                })
            });
        let Some((offering_id, offering_model)) = offering_info else {
            continue;
        };

        let mut rows_by_wire: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut source_connection_ids: BTreeSet<String> = BTreeSet::new();
        if let Some(deps) = wobj.get("deployments").and_then(Value::as_array) {
            for (idx, dep) in deps.iter().enumerate() {
                let Some(dobj) = as_plain_object(dep) else {
                    continue;
                };
                if dobj.get("offering_id").and_then(Value::as_str) != Some(offering_id.as_str()) {
                    continue;
                }
                let wire = py_text_or_empty(dobj.get("wire_model_id"))
                    .trim()
                    .to_owned();
                if !wire.is_empty() {
                    rows_by_wire.entry(wire).or_default().push(idx);
                    let cid = py_text_or_empty(dobj.get("connection_id"));
                    if !new_connection_ids.contains(&cid) {
                        source_connection_ids.insert(cid);
                    }
                }
            }
        }

        let mut wires: BTreeSet<String> = robj
            .get("request_ids")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.iter()
                    .map(|v| py_text_or_empty(Some(v)).trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| BTreeSet::from([model_id.clone()]));
        wires.extend(pinned.iter().cloned());

        for wire in wires {
            let existing_rows = rows_by_wire.get(&wire).cloned().unwrap_or_default();
            if existing_rows.is_empty() {
                let stolen = wobj
                    .get("deployments")
                    .and_then(Value::as_array)
                    .is_some_and(|deps| {
                        deps.iter().any(|d| {
                            d.get("wire_model_id").and_then(Value::as_str) == Some(wire.as_str())
                                && d.get("connection_id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|cid| connection_ids.contains(cid))
                        })
                    });
                if stolen {
                    let conflict = format!("{access_id}:{wire}");
                    let conflicts = stats
                        .entry("wire_conflicts".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = conflicts.as_array_mut() {
                        if !arr.iter().any(|v| v.as_str() == Some(conflict.as_str())) {
                            arr.push(Value::String(conflict));
                        }
                    }
                    continue;
                }
            }
            let resolution = resolve_face(&provider, robj, &wire, dual_face_hosts);
            if !resolution.ok || resolution.base_url.is_empty() {
                continue;
            }
            let connection_id: Option<String> = if resolution.face_name == DEFAULT_FACE {
                let u = resolution.base_url.trim().trim_end_matches('/');
                by_url_default.get(u).cloned()
            } else {
                let face_name = &resolution.face_name;
                let url = resolution.base_url.trim().trim_end_matches('/').to_owned();
                let spec = faces
                    .get(face_name)
                    .and_then(as_plain_object)
                    .cloned()
                    .unwrap_or_default();
                let other_face_urls: BTreeSet<String> = faces
                    .iter()
                    .filter(|(n, _)| *n != face_name)
                    .filter_map(|(_, s)| as_plain_object(s).map(|m| norm_url(m.get("base_url"))))
                    .collect();

                let mut existing_idx: Option<usize> = None;
                if let Some(conns) = wobj.get("connections").and_then(Value::as_array) {
                    existing_idx = conns.iter().position(|r| {
                        as_plain_object(r).is_some_and(|c| {
                            c.get("provider_access_id").and_then(Value::as_str)
                                == Some(access_id.as_str())
                                && norm_url(c.get("base_url")) == url
                                && gateway_namespace(c) == *face_name
                        })
                    });
                    if existing_idx.is_none() && !other_face_urls.contains(&url) {
                        existing_idx = conns.iter().position(|r| {
                            as_plain_object(r).is_some_and(|c| {
                                c.get("provider_access_id").and_then(Value::as_str)
                                    == Some(access_id.as_str())
                                    && norm_url(c.get("base_url")) == url
                                    && gateway_namespace(c).is_empty()
                            })
                        });
                    }
                }
                if let Some(idx) = existing_idx {
                    let conn = wobj["connections"][idx].as_object_mut().unwrap();
                    if converge_declared_face(conn, face_name, &spec)? {
                        inc_stat(stats, "repaired_connections", 1);
                        changed = true;
                    }
                    Some(py_text_or_empty(conn.get("connection_id")))
                } else {
                    let cid = stable_id("conn", &[&access_id, face_name, &url]);
                    if !connection_ids.contains(&cid) {
                        let mut row = Map::new();
                        row.insert("connection_id".into(), Value::String(cid.clone()));
                        row.insert(
                            "provider_access_id".into(),
                            Value::String(access_id.clone()),
                        );
                        row.insert("base_url".into(), Value::String(url.clone()));
                        row.insert(
                            "protocol".into(),
                            Value::String(normalize_protocol(
                                Some(&Value::String(resolution.protocol.clone())),
                                &url,
                            )),
                        );
                        row.insert("enabled".into(), Value::Bool(true));
                        row.insert("priority".into(), Value::Number(100.into()));
                        row.insert(
                            "extra_headers".into(),
                            Value::Object(
                                spec.get("extra_headers")
                                    .and_then(as_plain_object)
                                    .cloned()
                                    .unwrap_or_default(),
                            ),
                        );
                        if let Some(rp) =
                            spec.get("responses_profile").filter(|v| py_truthy(Some(v)))
                        {
                            row.insert("responses_profile".into(), rp.clone());
                        }
                        if let Some(ip) =
                            spec.get("inference_profile").filter(|v| py_truthy(Some(v)))
                        {
                            row.insert("inference_profile".into(), ip.clone());
                        }
                        row.insert("gateway_namespace".into(), Value::String(face_name.clone()));
                        wobj["connections"]
                            .as_array_mut()
                            .unwrap()
                            .push(Value::Object(row));
                        connection_ids.insert(cid.clone());
                        new_connection_ids.insert(cid.clone());
                        conn_namespace_by_id.insert(cid.clone(), face_name.clone());
                        inc_stat(stats, "added_connections", 1);
                    }
                    Some(cid)
                }
            };
            let Some(connection_id) = connection_id else {
                continue;
            };
            if new_connection_ids.contains(&connection_id)
                && grant_face_connection(
                    wobj,
                    &access_id,
                    &connection_id,
                    &offering_model,
                    &wire,
                    &source_connection_ids,
                )
            {
                changed = true;
            }
            if existing_rows.iter().any(|&idx| {
                wobj["deployments"][idx]
                    .get("connection_id")
                    .and_then(Value::as_str)
                    == Some(connection_id.as_str())
            }) {
                continue;
            }
            if !existing_rows.is_empty() {
                if existing_rows.len() > 1 {
                    continue;
                }
                let dep_idx = existing_rows[0];
                let cur_cid = py_text_or_empty(wobj["deployments"][dep_idx].get("connection_id"));
                let cur_ns = conn_namespace_by_id
                    .get(&cur_cid)
                    .map(String::as_str)
                    .unwrap_or("");
                if cur_ns.is_empty() {
                    continue;
                }
                let dep_obj = wobj["deployments"][dep_idx].as_object_mut().unwrap();
                dep_obj.insert("connection_id".into(), Value::String(connection_id));
                dep_obj.insert("probe_status".into(), Value::String("unprobed".into()));
                inc_stat(stats, "repaired_deployments", 1);
                changed = true;
                continue;
            }
            if !pinned.contains(&wire) {
                continue;
            }
            let deployment_id = stable_id("dep", &[&access_id, &connection_id, &wire]);
            let already_dep = wobj["deployments"].as_array().unwrap().iter().any(|d| {
                d.get("deployment_id").and_then(Value::as_str) == Some(deployment_id.as_str())
            });
            if already_dep {
                continue;
            }
            wobj["deployments"].as_array_mut().unwrap().push(json!({
                "deployment_id": deployment_id,
                "offering_id": offering_id,
                "connection_id": connection_id,
                "wire_model_id": wire,
                "identity_confidence": "high",
                "probe_status": "unprobed",
                "priority": 110,
            }));
            inc_stat(stats, "added_deployments", 1);
            let accesses_map = stats
                .entry("accesses".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(amap) = accesses_map.as_object_mut() {
                let list = amap
                    .entry(access_id.clone())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = list.as_array_mut() {
                    arr.push(Value::String(format!("{model_id}+{wire}")));
                }
            }
            changed = true;
        }
    }

    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
pub fn transplant_bundle(
    working: &mut Value,
    access: &Map<String, Value>,
    bundle: &Map<String, Value>,
    cell_verdicts: &BTreeMap<(String, WireFaceKey), String>,
    stats: &mut Map<String, Value>,
    grantable_credentials: &BTreeSet<String>,
) -> (bool, Vec<(String, String)>) {
    let Some(wobj) = working.as_object_mut() else {
        return (false, Vec::new());
    };
    let access_id = py_text_or_empty(access.get("provider_access_id"));
    let mut known = known_keys(wobj, &access_id);
    let mut wire_faces = known_wire_faces(wobj, &access_id);
    let mut wires: BTreeSet<String> = wire_faces.iter().map(|c| c.0.clone()).collect();
    let mut offering_ids: BTreeSet<String> = wobj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| py_text_or_empty(r.get("offering_id")))
                .collect()
        })
        .unwrap_or_default();
    let mut deployment_ids: BTreeSet<String> = wobj
        .get("deployments")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| py_text_or_empty(r.get("deployment_id")))
                .collect()
        })
        .unwrap_or_default();

    let connections_owned: Vec<Map<String, Value>> = access_connections(wobj, &access_id)
        .into_iter()
        .cloned()
        .collect();
    let bundle_connections: BTreeMap<String, &Map<String, Value>> = bundle
        .get("connections")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(as_plain_object)
                .map(|r| (py_text_or_empty(r.get("connection_id")), r))
                .collect()
        })
        .unwrap_or_default();
    let model_rows: BTreeMap<(String, String), &Value> = bundle
        .get("models")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| {
                    (
                        (
                            py_text_or_empty(r.get("creator_id")),
                            py_text_or_empty(r.get("model_id")),
                        ),
                        r,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let creator_rows: BTreeMap<String, &Value> = bundle
        .get("creators")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| (py_text_or_empty(r.get("creator_id")), r))
                .collect()
        })
        .unwrap_or_default();
    let bundle_deps = bundle
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty_hdrs = Map::new();

    let mut appended = false;
    let mut unroutable: Vec<(String, String)> = Vec::new();

    let bundle_offerings = bundle
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for source in &bundle_offerings {
        let Some(sobj) = as_plain_object(source) else {
            continue;
        };
        let model = sobj.get("model").and_then(as_plain_object);
        let pending = py_text_or_empty(sobj.get("pending_model_id"))
            .trim()
            .to_owned();
        let identity = match model {
            Some(m) => format!(
                "{}/{}",
                py_text_or_empty(m.get("creator_id")),
                py_text_or_empty(m.get("model_id"))
            ),
            None => format!("pending:{pending}"),
        };
        let root = match model {
            Some(m) => py_text_or_empty(m.get("model_id")),
            None => pending.clone(),
        };
        let identity_keys = merge_keys(&root, None);
        if identity_keys.iter().any(|k| known.contains(k)) {
            continue;
        }
        let offering_id = stable_id("off", &[&access_id, &identity]);
        if offering_ids.contains(&offering_id) {
            continue;
        }
        let source_oid = py_text_or_empty(sobj.get("offering_id"));
        let mut new_deps: Vec<Value> = Vec::new();
        let mut unrouted_wire = false;
        for dep in &bundle_deps {
            let Some(dobj) = as_plain_object(dep) else {
                continue;
            };
            if py_text_or_empty(dobj.get("offering_id")) != source_oid {
                continue;
            }
            let wire = py_text_or_empty(dobj.get("wire_model_id"))
                .trim()
                .to_owned();
            if wire.is_empty() {
                continue;
            }
            let bconn = bundle_connections
                .get(&py_text_or_empty(dobj.get("connection_id")))
                .copied();
            if wires.contains(&wire) {
                let wfk = wire_face_key(
                    &wire,
                    &bconn
                        .map(|c| py_text_or_empty(c.get("base_url")))
                        .unwrap_or_default(),
                    &bconn
                        .map(|c| py_text_or_empty(c.get("protocol")))
                        .unwrap_or_default(),
                    bconn.and_then(|c| c.get("extra_headers").and_then(as_plain_object)),
                    dobj.get("extra_headers").and_then(as_plain_object),
                );
                if !wire_faces.contains(&wfk) {
                    let conflict = format!("{access_id}:{wire}");
                    let conflicts = stats
                        .entry("wire_conflicts".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = conflicts.as_array_mut() {
                        if !arr.iter().any(|v| v.as_str() == Some(conflict.as_str())) {
                            arr.push(Value::String(conflict));
                        }
                    }
                }
                continue;
            }
            unrouted_wire = true;
            let b_ns = bconn
                .map(|c| py_text_or_empty(c.get("gateway_namespace")))
                .unwrap_or_default();
            let b_url = bconn
                .map(|c| norm_url(c.get("base_url")))
                .unwrap_or_default();
            let b_proto = bconn.and_then(|c| c.get("protocol"));

            let target = connections_owned
                .iter()
                .find(|r| {
                    norm_url(r.get("base_url")) == b_url
                        && py_text_or_empty(r.get("gateway_namespace")) == b_ns
                })
                .or_else(|| {
                    if b_ns.is_empty() {
                        connections_owned.iter().find(|r| {
                            norm_url(r.get("base_url")) == b_url
                                && !py_truthy(r.get("gateway_namespace"))
                        })
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    connections_owned.iter().find(|r| {
                        r.get("protocol") == b_proto
                            && py_truthy(r.get("enabled"))
                            && py_text_or_empty(r.get("gateway_namespace")) == b_ns
                    })
                });
            let Some(target) = target else {
                continue;
            };
            let target_cid = py_text_or_empty(target.get("connection_id"));
            let deployment_id = stable_id("dep", &[&access_id, &target_cid, &wire]);
            if deployment_ids.contains(&deployment_id) {
                continue;
            }
            let declared_hdrs = merge_header_layers(&[
                target
                    .get("extra_headers")
                    .and_then(as_plain_object)
                    .unwrap_or(&empty_hdrs),
                dobj.get("extra_headers")
                    .and_then(as_plain_object)
                    .unwrap_or(&empty_hdrs),
            ]);
            let ptk = probe_transport_key(
                &wire,
                &py_text_or_empty(target.get("base_url")),
                &py_text_or_empty(target.get("protocol")),
                &declared_hdrs,
            );
            let passed = cell_verdicts
                .get(&(root.clone(), ptk))
                .is_some_and(|v| v == "ok");
            let mut dep_copy = dobj.clone();
            dep_copy.insert("deployment_id".into(), Value::String(deployment_id));
            dep_copy.insert("offering_id".into(), Value::String(offering_id.clone()));
            dep_copy.insert("connection_id".into(), Value::String(target_cid));
            dep_copy.insert("wire_model_id".into(), Value::String(wire));
            dep_copy.insert(
                "probe_status".into(),
                Value::String(if passed { "passed" } else { "unprobed" }.into()),
            );
            new_deps.push(Value::Object(dep_copy));
        }
        if new_deps.is_empty() {
            if unrouted_wire {
                unroutable.push((access_id.clone(), identity));
            }
            continue;
        }

        let mut offering = sobj.clone();
        offering.insert("offering_id".into(), Value::String(offering_id.clone()));
        offering.insert(
            "provider_access_id".into(),
            Value::String(access_id.clone()),
        );

        if let Some(m) = model {
            let mkey = (
                py_text_or_empty(m.get("creator_id")),
                py_text_or_empty(m.get("model_id")),
            );
            if let Some(&mrow) = model_rows.get(&mkey) {
                let existing = wobj
                    .get("models")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find(|e| {
                            e.get("creator_id").and_then(Value::as_str) == Some(mkey.0.as_str())
                                && e.get("model_id").and_then(Value::as_str)
                                    == Some(mkey.1.as_str())
                        })
                    })
                    .cloned();
                if let Some(existing_val) = existing {
                    let mut allowed: BTreeSet<String> = existing_val
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    for &t in MANAGED_TIER_TAGS {
                        allowed.insert(t.to_owned());
                    }
                    let narrowed: Vec<Value> = offering
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .filter(|c| allowed.contains(c))
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .map(Value::String)
                                .collect()
                        })
                        .unwrap_or_default();
                    offering.insert("capabilities".into(), Value::Array(narrowed));
                    let off_ctx = offering
                        .get("context_window")
                        .and_then(as_exact_i64)
                        .unwrap_or(0);
                    let ex_ctx = existing_val
                        .get("context_window")
                        .and_then(as_exact_i64)
                        .unwrap_or(off_ctx);
                    offering.insert(
                        "context_window".into(),
                        Value::Number(off_ctx.min(ex_ctx).into()),
                    );
                } else {
                    wobj.entry("models".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .unwrap()
                        .push(mrow.clone());
                }
            }
            if let Some(&crow) = creator_rows.get(&mkey.0) {
                let has_creator =
                    wobj.get("creators")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|r| {
                                r.get("creator_id").and_then(Value::as_str) == Some(mkey.0.as_str())
                            })
                        });
                if !has_creator {
                    wobj.entry("creators".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .unwrap()
                        .push(crow.clone());
                }
            }
            let ref_val = json!({"creator_id": mkey.0, "model_id": mkey.1});
            if let Some(creds) = wobj.get_mut("credentials").and_then(Value::as_array_mut) {
                for cred in creds.iter_mut() {
                    let Some(cobj) = cred.as_object_mut() else {
                        continue;
                    };
                    if cobj.get("provider_access_id").and_then(Value::as_str)
                        != Some(access_id.as_str())
                        || !grantable_credentials
                            .contains(&py_text_or_empty(cobj.get("credential_id")))
                    {
                        continue;
                    }
                    let auth = cobj
                        .entry("authorization".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    let models_arr = auth
                        .as_object_mut()
                        .unwrap()
                        .entry("models".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .unwrap();
                    let already = models_arr.iter().any(|g| {
                        g.get("creator_id") == ref_val.get("creator_id")
                            && g.get("model_id") == ref_val.get("model_id")
                    });
                    if !already {
                        models_arr.push(ref_val.clone());
                    }
                }
            }
        }

        let added_deps_len = new_deps.len() as i64;
        for d in &new_deps {
            deployment_ids.insert(py_text_or_empty(d.get("deployment_id")));
            let w = py_text_or_empty(d.get("wire_model_id"));
            wires.insert(w.clone());
            let cid = py_text_or_empty(d.get("connection_id"));
            if let Some(conn) = connections_owned
                .iter()
                .find(|c| py_text_or_empty(c.get("connection_id")) == cid)
            {
                wire_faces.insert(wire_face_key(
                    &w,
                    &py_text_or_empty(conn.get("base_url")),
                    &py_text_or_empty(conn.get("protocol")),
                    conn.get("extra_headers").and_then(as_plain_object),
                    d.get("extra_headers").and_then(as_plain_object),
                ));
            }
        }
        wobj["offerings"]
            .as_array_mut()
            .unwrap()
            .push(Value::Object(offering));
        wobj["deployments"].as_array_mut().unwrap().extend(new_deps);
        offering_ids.insert(offering_id);
        known.extend(identity_keys);
        appended = true;
        inc_stat(stats, "added_offerings", 1);
        inc_stat(stats, "added_deployments", added_deps_len);
        let accesses_map = stats
            .entry("accesses".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(amap) = accesses_map.as_object_mut() {
            let list = amap
                .entry(access_id.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = list.as_array_mut() {
                arr.push(Value::String(root));
            }
        }
    }

    (appended, unroutable)
}

#[allow(clippy::too_many_arguments)]
pub fn supersede_renamed_supply(
    working: &mut Value,
    access: &Map<String, Value>,
    template: &Map<String, Value>,
    stats: &mut Map<String, Value>,
    admitted: &Value,
    dual_face_hosts: &BTreeSet<String>,
    now: f64,
) -> Result<bool, RoutingError> {
    let Some(wobj) = working.as_object_mut() else {
        return Ok(false);
    };
    let access_id = py_text_or_empty(access.get("provider_access_id"));
    let (base_url, protocol, faces, headers) = probe_plan(wobj, access, template);
    let mut provider = Map::new();
    provider.insert("base_url".into(), Value::String(base_url));
    provider.insert("protocol".into(), Value::String(protocol));
    provider.insert("faces".into(), Value::Object(faces));
    provider.insert("extra_headers".into(), Value::Object(headers));

    let mut authored: Vec<(String, BTreeSet<String>, BTreeSet<WireFaceKey>)> = Vec::new();
    if let Some(recipes) = template.get("offering_recipes").and_then(Value::as_array) {
        for recipe in recipes {
            let Some(robj) = as_plain_object(recipe) else {
                continue;
            };
            let model_id = py_text_or_empty(robj.get("model_id")).trim().to_owned();
            if model_id.is_empty() {
                continue;
            }
            let wires: BTreeSet<String> = robj
                .get("request_ids")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| {
                    a.iter()
                        .map(|v| py_text_or_empty(Some(v)).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_else(|| BTreeSet::from([model_id.clone()]));
            let mut cells = BTreeSet::new();
            for wire in &wires {
                let res = resolve_face(&provider, robj, wire, dual_face_hosts);
                if res.ok {
                    cells.insert(wire_face_key(
                        wire,
                        &res.base_url,
                        &res.protocol,
                        Some(&res.extra_headers),
                        None,
                    ));
                }
            }
            if !cells.is_empty() {
                authored.push((model_id.clone(), merge_keys(&model_id, None), cells));
            }
        }
    }
    if authored.is_empty() {
        return Ok(false);
    }

    let connections: BTreeMap<String, &Map<String, Value>> = access_connections(wobj, &access_id)
        .into_iter()
        .map(|r| (py_text_or_empty(r.get("connection_id")), r))
        .collect();
    let mut wires_by_offering: BTreeMap<String, BTreeSet<WireFaceKey>> = BTreeMap::new();
    if let Some(deps) = wobj.get("deployments").and_then(Value::as_array) {
        for dep in deps {
            let Some(dobj) = as_plain_object(dep) else {
                continue;
            };
            let cid = py_text_or_empty(dobj.get("connection_id"));
            let Some(conn) = connections.get(&cid) else {
                continue;
            };
            let wire = py_text_or_empty(dobj.get("wire_model_id"))
                .trim()
                .to_owned();
            if !wire.is_empty() {
                wires_by_offering
                    .entry(py_text_or_empty(dobj.get("offering_id")))
                    .or_default()
                    .insert(wire_face_key(
                        &wire,
                        &py_text_or_empty(conn.get("base_url")),
                        &py_text_or_empty(conn.get("protocol")),
                        conn.get("extra_headers").and_then(as_plain_object),
                        dobj.get("extra_headers").and_then(as_plain_object),
                    ));
            }
        }
    }

    let mut active_indices: Vec<(usize, String, String)> = Vec::new();
    let mut installed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(offs) = wobj.get("offerings").and_then(Value::as_array) {
        for (idx, row) in offs.iter().enumerate() {
            let Some(oobj) = as_plain_object(row) else {
                continue;
            };
            if oobj.get("provider_access_id").and_then(Value::as_str) != Some(access_id.as_str())
                || oobj.get("stale").and_then(Value::as_bool) == Some(true)
                || oobj.get("enabled").and_then(Value::as_bool) == Some(false)
                || oobj.get("identity_state").and_then(Value::as_str) != Some("confirmed")
            {
                continue;
            }
            let oid = py_text_or_empty(oobj.get("offering_id"));
            if wires_by_offering.get(&oid).is_none_or(BTreeSet::is_empty) {
                continue;
            }
            let mid = oobj
                .get("model")
                .and_then(as_plain_object)
                .map(|m| py_text_or_empty(m.get("model_id")))
                .unwrap_or_default();
            if !mid.is_empty() {
                installed.entry(mid.clone()).or_default().push(oid.clone());
            }
            active_indices.push((idx, oid, mid));
        }
    }

    let provider_id = wobj
        .get("provider_accesses")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|a| {
                    a.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .map(|a| py_text_or_empty(a.get("provider_id")))
        })
        .unwrap_or_default();

    let mut compiler: Option<CompiledAuthority> = None;
    let mut eligible_faces: BTreeMap<String, BTreeSet<WireFaceKey>> = BTreeMap::new();
    let mut replacements: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

    for (model_id, oids) in &installed {
        let keys = merge_keys(model_id, None);
        for oid in oids {
            let wires = &wires_by_offering[oid];
            if authored.iter().any(|(_, rkeys, cells)| {
                wires.is_subset(cells) && keys.iter().any(|k| rkeys.contains(k))
            }) {
                continue;
            }
            for (heir_id, heir_keys, cells) in &authored {
                let Some(heirs) = installed.get(heir_id) else {
                    continue;
                };
                if heirs.len() != 1
                    || keys.iter().any(|k| heir_keys.contains(k))
                    || !wires.is_subset(cells)
                {
                    continue;
                }
                let heir = &heirs[0];
                if !wires_by_offering[heir].iter().any(|c| cells.contains(c)) {
                    continue;
                }
                if compiler.is_none() {
                    compiler = Some(CompiledAuthority::from_normalized(admitted.clone())?);
                }
                if !eligible_faces.contains_key(heir) {
                    let sel = NativeModelSelection {
                        model: None,
                        provider_offering: Some(ProviderOfferingRef {
                            provider_id: provider_id.clone(),
                            offering_id: heir.clone(),
                        }),
                        preferred_provider_id: String::new(),
                    };
                    let opts = CompileOptions {
                        required_capabilities: vec!["text".to_owned()],
                        required_context: 1,
                        price_currency: "USD".to_owned(),
                        one_authorization_witness: true,
                        now,
                        ..CompileOptions::default()
                    };
                    let out = compile_candidates(compiler.as_ref().unwrap(), &sel, &opts, None)?;
                    let set: BTreeSet<WireFaceKey> = out
                        .candidates
                        .iter()
                        .map(|c| {
                            wire_face_key(
                                &py_text_or_empty(c.deployment.get("wire_model_id")),
                                &py_text_or_empty(c.connection.get("base_url")),
                                &py_text_or_empty(c.connection.get("protocol")),
                                c.connection.get("extra_headers").and_then(as_plain_object),
                                c.deployment.get("extra_headers").and_then(as_plain_object),
                            )
                        })
                        .collect();
                    eligible_faces.insert(heir.clone(), set);
                }
                type FaceRef<'a> = (&'a String, &'a String, &'a Vec<(String, String)>);
                let needed_faces: BTreeSet<FaceRef<'_>> =
                    wires.iter().map(|c| (&c.1, &c.2, &c.3)).collect();
                let heir_eligible = &eligible_faces[heir];
                let covered_faces: BTreeSet<FaceRef<'_>> = cells
                    .iter()
                    .filter(|c| heir_eligible.contains(*c))
                    .map(|c| (&c.1, &c.2, &c.3))
                    .collect();
                if needed_faces.is_subset(&covered_faces) {
                    replacements
                        .entry(oid.clone())
                        .or_default()
                        .push((heir.clone(), heir_id.clone()));
                }
            }
        }
    }

    let mut changed = false;
    for (idx, oid, mid) in active_indices {
        let heir_id = replacements.get(&oid).and_then(|list| {
            list.iter()
                .find(|(heir, _)| !replacements.contains_key(heir))
                .map(|(_, hid)| hid.clone())
        });
        if let Some(hid) = heir_id {
            if let Some(oobj) = wobj["offerings"][idx].as_object_mut() {
                oobj.insert("stale".into(), Value::Bool(true));
                changed = true;
                let entry = format!("{access_id}:{mid}->{hid}");
                let sup = stats
                    .entry("superseded".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = sup.as_array_mut() {
                    if !arr.iter().any(|v| v.as_str() == Some(entry.as_str())) {
                        arr.push(Value::String(entry));
                    }
                }
            }
        }
    }

    Ok(changed)
}

pub type ConvergencePlan = (
    String,
    Map<String, Value>,
    BTreeMap<(String, WireFaceKey), String>,
);

/// Run the full template-supply convergence mutation pass (backfill -> transplant -> supersede)
/// atomically inside Rust.
#[allow(clippy::too_many_arguments)]
pub fn apply_convergence_pass(
    previous: &Value,
    matched: &[(String, Map<String, Value>)],
    plans: &[ConvergencePlan],
    planned_credentials: &BTreeMap<String, Value>,
    dual_face_hosts: &BTreeSet<String>,
    now: f64,
    defaults: &crate::model_defaults::ModelDefaultsTable,
    extra_thinking_formats: &[String],
    release_dates: &Map<String, Value>,
    official_pricing_rows: &Map<String, Value>,
    pricing_model_ids: &BTreeSet<String>,
    media_facts: &BTreeMap<(String, String), Value>,
    registered_dialects: &BTreeSet<String>,
) -> Result<Value, RoutingError> {
    let mut grantable: BTreeSet<String> = BTreeSet::new();
    if let Some(creds) = previous.get("credentials").and_then(Value::as_array) {
        for row in creds {
            if let Some(cid) = row.get("credential_id").and_then(Value::as_str) {
                if planned_credentials.get(cid) == Some(row) {
                    grantable.insert(cid.to_owned());
                }
            }
        }
    }

    let mut working = previous.clone();
    let mut stats = json!({
        "added_offerings": 0,
        "added_deployments": 0,
        "repaired_deployments": 0,
        "added_connections": 0,
        "repaired_connections": 0,
        "superseded_offerings": 0,
        "superseded": [],
        "wire_conflicts": [],
        "accesses": {},
    })
    .as_object()
    .unwrap()
    .clone();
    let mut unroutable: Vec<(String, String)> = Vec::new();

    let access_by_id = |doc: &Value, aid: &str| -> Option<Map<String, Value>> {
        doc.get("provider_accesses")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(as_plain_object)
            .find(|r| r.get("provider_access_id").and_then(Value::as_str) == Some(aid))
            .cloned()
    };

    for (aid, template) in matched {
        if let Some(current) = access_by_id(&working, aid) {
            backfill_request_faces(
                &mut working,
                &current,
                template,
                &mut stats,
                dual_face_hosts,
            )?;
        }
    }
    for (aid, bundle, verdicts) in plans {
        if let Some(current) = access_by_id(&working, aid) {
            let (_changed, unrt) = transplant_bundle(
                &mut working,
                &current,
                bundle,
                verdicts,
                &mut stats,
                &grantable,
            );
            unroutable.extend(unrt);
        }
    }
    for (aid, template) in matched {
        if let Some(current) = access_by_id(&working, aid) {
            let admitted = crate::registration::prepare_registration_document(
                &working,
                previous,
                defaults,
                extra_thinking_formats,
                release_dates,
                official_pricing_rows,
                pricing_model_ids,
                media_facts,
                registered_dialects,
            )?;
            supersede_renamed_supply(
                &mut working,
                &current,
                template,
                &mut stats,
                &admitted,
                dual_face_hosts,
                now,
            )?;
        }
    }
    let changed = working != *previous;
    Ok(json!({
        "working": working,
        "changed": changed,
        "stats": Value::Object(stats),
        "unroutable": unroutable.into_iter().map(|(a, i)| json!([a, i])).collect::<Vec<Value>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_defaults::ModelDefaultsTable;

    #[test]
    fn apply_convergence_pass_noop_on_empty_plans() {
        let doc = crate::domain::empty_document(0);
        let defaults = ModelDefaultsTable::default();
        let res = apply_convergence_pass(
            &doc,
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeSet::new(),
            1_700_000_000.0,
            &defaults,
            &[],
            &Map::new(),
            &Map::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(res["changed"], json!(false));
        assert_eq!(res["stats"]["added_offerings"], json!(0));
        assert_eq!(res["unroutable"], json!([]));
    }

    #[test]
    fn apply_convergence_pass_reports_unroutable_when_no_connection_matches() {
        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "acme", "display_name": "Acme"}],
            "models": [],
            "providers": [{"provider_id": "p1", "display_name": "P1"}],
            "provider_accesses": [{
                "provider_access_id": "pa1",
                "provider_id": "p1",
                "scope": "public",
                "enabled": true,
            }],
            "connections": [],
            "credentials": [{
                "credential_id": "c1",
                "provider_access_id": "pa1",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "mrs_1",
                "authorization": {"connection_ids": [], "models": []},
            }],
            "offerings": [],
            "deployments": [],
        });
        let bundle = json!({
            "creators": [{"creator_id": "acme", "display_name": "Acme"}],
            "models": [{"creator_id": "acme", "model_id": "m1", "display_name": "M1"}],
            "connections": [{"connection_id": "conn_b", "base_url": "https://api.acme.test/v1", "protocol": "openai"}],
            "offerings": [{
                "offering_id": "off_b",
                "identity_state": "confirmed",
                "model": {"creator_id": "acme", "model_id": "m1"},
                "capabilities": ["text"],
                "context_window": 32768,
            }],
            "deployments": [{
                "deployment_id": "dep_b",
                "offering_id": "off_b",
                "connection_id": "conn_b",
                "wire_model_id": "m1",
            }],
        })
        .as_object()
        .unwrap()
        .clone();
        let plans = vec![("pa1".to_owned(), bundle, BTreeMap::new())];
        let defaults = ModelDefaultsTable::default();
        let res = apply_convergence_pass(
            &doc,
            &[],
            &plans,
            &BTreeMap::new(),
            &BTreeSet::new(),
            1_700_000_000.0,
            &defaults,
            &[],
            &Map::new(),
            &Map::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(res["unroutable"], json!([["pa1", "acme/m1"]]));
    }
}
