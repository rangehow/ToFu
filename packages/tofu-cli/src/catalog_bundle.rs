//! Authoritative CLI & repository builder for signed cloud model catalog
//! hot-update bundles (`tofu.model-catalog-bundle/v1`).
//!
//! Exposed both directly as `tofu catalog-bundle <build|sign|verify|keygen>`
//! and via `tofu-xtask catalog-bundle <build|sign|verify|keygen>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use tofu_core_utils::catalog_bundle::{
    load_trusted_catalog_keys, sign_bundle_value, validate_bundle_structure, verify_bundle_bytes,
    MODEL_CATALOG_BUNDLE_SCHEMA, SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
};
use tofu_core_utils::self_update::ReleaseSigningKeypair;
use tofu_model_routing::creator_identity::creator_family;
use tofu_model_routing::display_names::canonical_display_name;
use tofu_model_routing::model_defaults::ModelDefaultsTable;
use tofu_model_routing::model_info::{op_release_date, op_static_context_profile, ModelInfoState};

use crate::resolve_project_root;

fn creator_display(creator_id: &str) -> String {
    tofu_model_routing::creator_identity::creator_display_name(creator_id)
}

/// Harvest authoritative repository model facts (`lib/model_info/`,
/// `packages/tofu-core-utils/src/pricing/pricing_tables.json`) into a valid
/// `tofu.model-catalog-bundle/v1` JSON object.
pub fn build_bundle_from_repo(
    root: &Path,
    catalog_version: &str,
    published_at: &str,
) -> Result<Value, String> {
    let defaults_text =
        fs::read_to_string(root.join("lib/model_info/model_inference_defaults.json"))
            .map_err(|e| format!("read model_inference_defaults.json: {e}"))?;
    let defaults = ModelDefaultsTable::parse(&defaults_text)
        .map_err(|e| format!("parse model_inference_defaults.json: {}", e.message))?;

    let pricing_text =
        fs::read_to_string(root.join("packages/tofu-core-utils/src/pricing/pricing_tables.json"))
            .map_err(|e| format!("read pricing_tables.json: {e}"))?;
    let pricing_doc: Value = serde_json::from_str(&pricing_text)
        .map_err(|e| format!("parse pricing_tables.json: {e}"))?;
    let model_pricing = pricing_doc
        .get("model_pricing")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut pricing_lower: BTreeMap<String, (&String, &Map<String, Value>)> = BTreeMap::new();
    for (k, v) in &model_pricing {
        if let Some(obj) = v.as_object() {
            pricing_lower
                .entry(k.to_ascii_lowercase())
                .or_insert((k, obj));
        }
    }

    let media_text = fs::read_to_string(root.join("lib/model_info/media_model_facts.json"))
        .map_err(|e| format!("read media_model_facts.json: {e}"))?;
    let media_doc: Value = serde_json::from_str(&media_text)
        .map_err(|e| format!("parse media_model_facts.json: {e}"))?;
    let mut media_by_key: BTreeMap<(String, String), Map<String, Value>> = BTreeMap::new();
    if let Some(rows) = media_doc.get("models").and_then(Value::as_array) {
        for row in rows.iter().filter_map(Value::as_object) {
            if let (Some(c), Some(m)) = (
                row.get("creator_id").and_then(Value::as_str),
                row.get("model_id").and_then(Value::as_str),
            ) {
                media_by_key.insert((c.to_owned(), m.to_owned()), row.clone());
            }
        }
    }

    let mut creators: BTreeMap<String, Value> = BTreeMap::new();
    let mut models: BTreeMap<(String, String), Map<String, Value>> = BTreeMap::new();
    let mut providers: Vec<Value> = Vec::new();
    let mut wire_mappings: Map<String, Value> = Map::new();
    let mut deprecated_aliases: Map<String, Value> = Map::new();

    let ensure_creator = |creators: &mut BTreeMap<String, Value>, cid: &str| {
        creators.entry(cid.to_owned()).or_insert_with(|| {
            json!({
                "creator_id": cid,
                "name": creator_display(cid),
            })
        });
    };

    // 1. Harvest provider recipes & contract models from `lib/model_info/data/*.json`.
    let data_dir = root.join("lib/model_info/data");
    let mut data_files: Vec<PathBuf> = fs::read_dir(&data_dir)
        .map_err(|e| format!("read {}: {e}", data_dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    data_files.sort();

    let mut openai_contract_models: BTreeSet<String> = BTreeSet::new();
    let mut openai_contract_ctx: i64 = 1_050_000;
    let mut openai_contract_max_out: i64 = 128_000;

    for path in &data_files {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(obj) = doc.as_object() else {
            continue;
        };
        let provider_id = obj
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let provider_name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&provider_id)
            .trim()
            .to_owned();
        if !provider_id.is_empty() && !provider_name.is_empty() {
            let mut p = Map::new();
            p.insert("provider_id".into(), Value::String(provider_id.clone()));
            p.insert("name".into(), Value::String(provider_name));
            for field in ["brand", "website", "base_url", "protocol"] {
                if let Some(val) = obj
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    p.insert(field.into(), Value::String(val.to_owned()));
                }
            }
            if let Some(recipes) = obj.get("offering_recipes").and_then(Value::as_array) {
                p.insert("offering_recipes".into(), Value::Array(recipes.clone()));
            }
            providers.push(Value::Object(p));
        }

        // OpenAI contract block (GPT-5.6+ / GPT-6.x / GPT-6.3 Astra).
        if provider_id == "openai" {
            if let Some(contract) = obj.get("contract").and_then(Value::as_object) {
                if let Some(ctx) = contract.get("context_window").and_then(Value::as_i64) {
                    openai_contract_ctx = ctx;
                }
                if let Some(max_out) = contract.get("max_output_tokens").and_then(Value::as_i64) {
                    openai_contract_max_out = max_out;
                }
                if let Some(alias_map) = contract.get("alias").and_then(Value::as_object) {
                    for (alias, target) in alias_map {
                        if let Some(target_id) = target.as_str() {
                            deprecated_aliases.insert(
                                alias.clone(),
                                json!({"creator_id": "openai", "model_id": target_id}),
                            );
                        }
                    }
                }
                if let Some(cmodels) = contract.get("models").and_then(Value::as_object) {
                    for (mid, spec_val) in cmodels {
                        let Some(spec) = spec_val.as_object() else {
                            continue;
                        };
                        openai_contract_models.insert(mid.clone());
                        ensure_creator(&mut creators, "openai");
                        let display_name = spec
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| canonical_display_name(mid));
                        let mut m = Map::new();
                        m.insert("creator_id".into(), Value::String("openai".into()));
                        m.insert("model_id".into(), Value::String(mid.clone()));
                        m.insert("display_name".into(), Value::String(display_name));
                        m.insert("capabilities".into(), json!(["text", "vision", "thinking"]));
                        m.insert(
                            "context_window".into(),
                            Value::from(
                                spec.get("context_window")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(openai_contract_ctx),
                            ),
                        );
                        m.insert(
                            "max_output_tokens".into(),
                            Value::from(
                                spec.get("max_output_tokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(openai_contract_max_out),
                            ),
                        );
                        m.insert("quality_rank".into(), json!(90.0));
                        m.insert("lifecycle".into(), Value::String("stable".into()));
                        if let (Some(inp), Some(out)) = (
                            spec.get("input").and_then(Value::as_f64),
                            spec.get("output").and_then(Value::as_f64),
                        ) {
                            let mut lp = json!({
                                "input": inp,
                                "output": out,
                                "currency": "USD",
                                "unit": "per_million_tokens",
                            });
                            if let Some(cr) = spec.get("cached_input").and_then(Value::as_f64) {
                                lp["cache_read"] = json!(cr);
                            }
                            if let Some(cw) = spec.get("cache_write").and_then(Value::as_f64) {
                                lp["cache_write"] = json!(cw);
                            }
                            m.insert("list_pricing".into(), lp);
                        }
                        if let Some(caps) = spec.get("capabilities").and_then(Value::as_array) {
                            m.insert("capabilities".into(), Value::Array(caps.clone()));
                        }
                        models.insert(("openai".to_owned(), mid.clone()), m);
                    }
                }
            }
        }

        // Offering recipes supply exact capabilities & model references.
        if let Some(recipes) = obj.get("offering_recipes").and_then(Value::as_array) {
            for recipe in recipes.iter().filter_map(Value::as_object) {
                let Some(raw_mid) = recipe.get("model_id").and_then(Value::as_str) else {
                    continue;
                };
                let raw_mid = raw_mid.trim();
                if raw_mid.is_empty() {
                    continue;
                }
                let bare = raw_mid.rsplit_once('/').map_or(raw_mid, |(_, t)| t);
                let Some(cid) = creator_family(raw_mid).or_else(|| creator_family(bare)) else {
                    continue;
                };
                ensure_creator(&mut creators, cid);
                if raw_mid != bare {
                    wire_mappings.insert(
                        raw_mid.to_owned(),
                        json!({"creator_id": cid, "model_id": bare}),
                    );
                }
                let entry = models
                    .entry((cid.to_owned(), bare.to_owned()))
                    .or_insert_with(|| {
                        let mut m = Map::new();
                        m.insert("creator_id".into(), Value::String(cid.to_owned()));
                        m.insert("model_id".into(), Value::String(bare.to_owned()));
                        m.insert(
                            "display_name".into(),
                            Value::String(canonical_display_name(bare)),
                        );
                        m.insert(
                            "capabilities".into(),
                            recipe
                                .get("capabilities")
                                .cloned()
                                .unwrap_or_else(|| json!(["text"])),
                        );
                        m.insert("context_window".into(), Value::from(128_000));
                        m.insert("quality_rank".into(), json!(50.0));
                        m
                    });
                if let Some(caps) = recipe.get("capabilities").and_then(Value::as_array) {
                    if !caps.is_empty() {
                        entry.insert("capabilities".into(), Value::Array(caps.clone()));
                    }
                }
            }
        }
    }

    // 2. Harvest every model declared in `model_inference_defaults.json`.
    for ((cid, mid), def_entry) in &defaults.exact {
        ensure_creator(&mut creators, cid);
        let entry = models.entry((cid.clone(), mid.clone())).or_insert_with(|| {
            let mut m = Map::new();
            m.insert("creator_id".into(), Value::String(cid.clone()));
            m.insert("model_id".into(), Value::String(mid.clone()));
            m.insert(
                "display_name".into(),
                Value::String(canonical_display_name(mid)),
            );
            let supports_thinking = def_entry
                .profile
                .get("reasoning")
                .and_then(|r| r.get("support"))
                .and_then(Value::as_str)
                == Some("supported");
            m.insert(
                "capabilities".into(),
                if supports_thinking {
                    json!(["text", "thinking"])
                } else {
                    json!(["text"])
                },
            );
            m.insert("context_window".into(), Value::from(128_000));
            m.insert("quality_rank".into(), json!(50.0));
            m
        });
        entry.insert("inference_profile".into(), def_entry.profile.clone());
    }

    // 3. Harvest media models from `media_model_facts.json`.
    for ((cid, mid), media_row) in &media_by_key {
        ensure_creator(&mut creators, cid);
        let cap = match media_row.get("kind").and_then(Value::as_str) {
            Some("image_generation") => "image_gen",
            Some("video_generation") => "video_gen",
            Some("audio_generation") => "audio_gen",
            Some("speech_synthesis") => "tts",
            Some("speech_recognition") => "transcription",
            Some("embedding") => "embedding",
            Some("reranking") => "reranking",
            _ => "text",
        };
        let entry = models.entry((cid.clone(), mid.clone())).or_insert_with(|| {
            let mut m = Map::new();
            m.insert("creator_id".into(), Value::String(cid.clone()));
            m.insert("model_id".into(), Value::String(mid.clone()));
            m.insert(
                "display_name".into(),
                Value::String(canonical_display_name(mid)),
            );
            m.insert("capabilities".into(), json!([cap]));
            m.insert("context_window".into(), Value::from(128_000));
            m.insert("quality_rank".into(), json!(50.0));
            m
        });
        if let Some(mp) = media_row.get("media_pricing") {
            entry.insert("media_pricing".into(), mp.clone());
        }
        if let Some(mp) = media_row.get("media_profile") {
            entry.insert("media_profile".into(), mp.clone());
        }
    }

    // 4. Enrich every model with authoritative context_window, release_date,
    //    and list_pricing without fabricating missing facts.
    let mut info_state = ModelInfoState::default();
    if !openai_contract_models.is_empty() {
        info_state.gpt56_model_ids = openai_contract_models.into_iter().collect();
        info_state.gpt56_context_window = openai_contract_ctx;
        info_state.gpt56_max_output_tokens = openai_contract_max_out;
        info_state.gpt56_loaded = true;
    }

    for ((cid, mid), mobj) in &mut models {
        if let Ok(profile) = op_static_context_profile(&info_state, &json!({"model": mid})) {
            if profile.get("exact").and_then(Value::as_bool) == Some(true) {
                if let Some(win) = profile.get("window").and_then(Value::as_i64) {
                    if win > 0 {
                        mobj.insert("context_window".into(), Value::from(win));
                    }
                }
            }
        }
        if !mobj.contains_key("release_date") {
            if let Ok(Value::String(date)) = op_release_date(&json!({"model": mid})) {
                if !date.is_empty() {
                    mobj.insert("release_date".into(), Value::String(date));
                }
            }
        }
        if !mobj.contains_key("list_pricing") {
            if let Some((_, prow)) = pricing_lower.get(&mid.to_ascii_lowercase()) {
                let inp = prow.get("input").and_then(Value::as_f64).unwrap_or(0.0);
                let out = prow.get("output").and_then(Value::as_f64).unwrap_or(0.0);
                if inp > 0.0 || out > 0.0 {
                    let currency = prow
                        .get("currency")
                        .and_then(Value::as_str)
                        .filter(|s| matches!(*s, "USD" | "CNY"))
                        .unwrap_or("USD");
                    let mut lp = json!({
                        "input": inp,
                        "output": out,
                        "currency": currency,
                        "unit": "per_million_tokens",
                    });
                    if let Some(crm) = prow.get("cacheReadMul").and_then(Value::as_f64) {
                        if inp > 0.0 && crm > 0.0 {
                            let rounded = (inp * crm * 1_000_000.0).round() / 1_000_000.0;
                            lp["cache_read"] = json!(rounded);
                        }
                    }
                    if let Some(cwm) = prow.get("cacheWriteMul").and_then(Value::as_f64) {
                        if inp > 0.0 && cwm > 0.0 {
                            let rounded = (inp * cwm * 1_000_000.0).round() / 1_000_000.0;
                            lp["cache_write"] = json!(rounded);
                        }
                    }
                    mobj.insert("list_pricing".into(), lp);
                }
                if let Some(name) = prow.get("name").and_then(Value::as_str) {
                    if !name.trim().is_empty()
                        && mobj.get("display_name").and_then(Value::as_str)
                            == Some(canonical_display_name(mid).as_str())
                    {
                        mobj.insert("display_name".into(), Value::String(name.trim().to_owned()));
                    }
                }
            }
        }
        if !mobj.contains_key("inference_profile") {
            if let Some(def) = defaults.resolve(cid, mid) {
                mobj.insert("inference_profile".into(), def.profile.clone());
            }
        }
    }

    // 5. Harvest full provider onboarding templates (`provider_templates_static.json`),
    //    curated MCP catalog (`mcp_catalog.json`), and curated skills catalog
    //    (`skills_catalog.json`) so hot-updates refresh all declarative catalogs
    //    together in a single Ed25519-signed bundle without a binary release.
    let templates_path =
        root.join("packages/tofu-front-rs/host/src/routes/provider_templates_static.json");
    let provider_templates: Vec<Value> = fs::read_to_string(&templates_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.get("items").and_then(Value::as_array).cloned())
        .unwrap_or_default();

    let mcp_path = root.join("packages/tofu-front-rs/host/src/routes/mcp_catalog.json");
    let mcp_catalog: Vec<Value> = fs::read_to_string(&mcp_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.get("catalog").and_then(Value::as_array).cloned())
        .unwrap_or_default();

    let skills_path = root.join("packages/tofu-front-rs/host/src/routes/skills_catalog.json");
    let skills_catalog: Vec<Value> = fs::read_to_string(&skills_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.as_array().cloned())
        .unwrap_or_default();

    let bundle = json!({
        "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
        "catalog_version": catalog_version,
        "published_at": published_at,
        "min_schema_version": SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
        "creators": creators.into_values().collect::<Vec<_>>(),
        "models": models.into_values().map(Value::Object).collect::<Vec<_>>(),
        "providers": providers,
        "provider_templates": provider_templates,
        "mcp_catalog": mcp_catalog,
        "skills_catalog": skills_catalog,
        "pricing_tables": {
            "model_pricing": model_pricing,
            "provider_pricing": pricing_doc.get("provider_pricing").cloned().unwrap_or_else(|| json!({})),
            "qwen_pricing_cny": pricing_doc.get("qwen_pricing_cny").cloned().unwrap_or_else(|| json!({})),
        },
        "wire_mappings": wire_mappings,
        "deprecated_aliases": deprecated_aliases,
    });
    validate_bundle_structure(&bundle).map_err(|e| e.to_string())?;
    Ok(bundle)
}

pub fn run_cli(args: &[String]) -> i32 {
    let root = resolve_project_root(None);
    match run_inner(args, &root) {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("error: {msg}");
            1
        }
    }
}

fn run_inner(args: &[String], root: &Path) -> Result<(), String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("usage: tofu catalog-bundle <build|sign|verify|keygen> [options]".to_owned());
    };
    let rest = &args[1..];
    match sub {
        "build" => cli_build(rest, root),
        "sign" => cli_sign(rest),
        "verify" => cli_verify(rest),
        "keygen" => cli_keygen(rest),
        other => Err(format!(
            "unknown catalog-bundle subcommand {other:?} (expected build|sign|verify|keygen)"
        )),
    }
}

fn flag_value(args: &[String], name: &str) -> Result<Option<String>, String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("{name} requires a value"))?;
            return Ok(Some(val.clone()));
        }
        i += 1;
    }
    Ok(None)
}

fn now_rfc3339_utc() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    // Civil date from Unix days (Howard Hinnant algorithm, zero extra deps).
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn cli_build(args: &[String], default_root: &Path) -> Result<(), String> {
    let version = flag_value(args, "--version")?
        .ok_or_else(|| "catalog-bundle build requires --version <ver>".to_owned())?;
    let output = flag_value(args, "--output")?
        .ok_or_else(|| "catalog-bundle build requires --output <file>".to_owned())?;
    let published_at = flag_value(args, "--published-at")?.unwrap_or_else(now_rfc3339_utc);
    let key_path = flag_value(args, "--key")?;
    let root = flag_value(args, "--root")?
        .map(PathBuf::from)
        .unwrap_or_else(|| default_root.to_path_buf());

    let mut bundle = build_bundle_from_repo(&root, &version, &published_at)?;
    let mut signed_key_id = None;
    if let Some(kp) = key_path {
        let keypair = ReleaseSigningKeypair::load_secret_file(Path::new(&kp))
            .map_err(|e| format!("load signing key {kp}: {e}"))?;
        let sig = sign_bundle_value(&mut bundle, &keypair).map_err(|e| e.to_string())?;
        signed_key_id = Some(sig.key_id);
    }

    let out_path = PathBuf::from(&output);
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    let bytes =
        serde_json::to_vec_pretty(&bundle).map_err(|e| format!("serialize catalog bundle: {e}"))?;
    fs::write(&out_path, &bytes).map_err(|e| format!("write {}: {e}", out_path.display()))?;

    let model_count = bundle["models"].as_array().map_or(0, Vec::len);
    let pricing_count = bundle["pricing_tables"]["model_pricing"]
        .as_object()
        .map_or(0, Map::len);
    let provider_template_count = bundle["provider_templates"].as_array().map_or(0, Vec::len);
    let mcp_catalog_count = bundle["mcp_catalog"].as_array().map_or(0, Vec::len);
    let skills_catalog_count = bundle["skills_catalog"].as_array().map_or(0, Vec::len);
    println!(
        "{}",
        json!({
            "ok": true,
            "output": out_path.display().to_string(),
            "catalog_version": version,
            "published_at": published_at,
            "models": model_count,
            "pricing_rows": pricing_count,
            "provider_templates": provider_template_count,
            "mcp_catalog": mcp_catalog_count,
            "skills_catalog": skills_catalog_count,
            "signed_key_id": signed_key_id,
            "bytes": bytes.len(),
        })
    );
    Ok(())
}

fn cli_sign(args: &[String]) -> Result<(), String> {
    let input = flag_value(args, "--input")?
        .ok_or_else(|| "catalog-bundle sign requires --input <file>".to_owned())?;
    let key_path = flag_value(args, "--key")?
        .ok_or_else(|| "catalog-bundle sign requires --key <secret.json>".to_owned())?;
    let output = flag_value(args, "--output")?.unwrap_or_else(|| input.clone());

    let raw = fs::read(&input).map_err(|e| format!("read {input}: {e}"))?;
    let mut bundle: Value =
        serde_json::from_slice(&raw).map_err(|e| format!("parse {input}: {e}"))?;
    let keypair = ReleaseSigningKeypair::load_secret_file(Path::new(&key_path))
        .map_err(|e| format!("load signing key {key_path}: {e}"))?;
    let sig = sign_bundle_value(&mut bundle, &keypair).map_err(|e| e.to_string())?;
    let out_bytes =
        serde_json::to_vec_pretty(&bundle).map_err(|e| format!("serialize signed bundle: {e}"))?;
    fs::write(&output, &out_bytes).map_err(|e| format!("write {output}: {e}"))?;
    println!(
        "{}",
        json!({
            "ok": true,
            "output": output,
            "key_id": sig.key_id,
            "format": sig.format,
        })
    );
    Ok(())
}

fn cli_verify(args: &[String]) -> Result<(), String> {
    let input = flag_value(args, "--input")?
        .ok_or_else(|| "catalog-bundle verify requires --input <file>".to_owned())?;
    let pub_keys = flag_value(args, "--public-keys")?;
    let detached = flag_value(args, "--sig")?;

    let raw = fs::read(&input).map_err(|e| format!("read {input}: {e}"))?;
    let detached_bytes = match detached {
        Some(p) => Some(fs::read(&p).map_err(|e| format!("read {p}: {e}"))?),
        None => None,
    };
    let trusted =
        load_trusted_catalog_keys(pub_keys.as_deref().map(Path::new)).map_err(|e| e.to_string())?;
    let verified = verify_bundle_bytes(&raw, detached_bytes.as_deref(), &trusted)
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        json!({
            "ok": true,
            "catalog_version": verified.catalog_version,
            "published_at": verified.published_at,
            "min_schema_version": verified.min_schema_version,
            "verified_key_id": verified.verified_key_id,
            "bundle_sha256": verified.bundle_sha256,
            "model_count": verified.model_count,
            "pricing_count": verified.pricing_count,
            "provider_template_count": verified.provider_template_count,
            "mcp_catalog_count": verified.mcp_catalog_count,
            "skills_catalog_count": verified.skills_catalog_count,
        })
    );
    Ok(())
}

fn cli_keygen(args: &[String]) -> Result<(), String> {
    let secret = flag_value(args, "--secret")?
        .ok_or_else(|| "catalog-bundle keygen requires --secret <path>".to_owned())?;
    let public = flag_value(args, "--public")?
        .ok_or_else(|| "catalog-bundle keygen requires --public <path>".to_owned())?;

    let pair = ReleaseSigningKeypair::generate().map_err(|e| e.to_string())?;
    pair.save_secret_file(Path::new(&secret))
        .map_err(|e| e.to_string())?;
    pair.save_public_file(Path::new(&public))
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        json!({
            "ok": true,
            "key_id": pair.key_id(),
            "public_hex": pair.public_hex(),
            "secret_file": secret,
            "public_file": public,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_core_utils::self_update::TrustedReleaseKeys;

    #[test]
    fn build_sign_verify_roundtrip_includes_gpt_6_3_astra_and_new_official_models() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("packages/tofu-cli is two levels below repository root");
        let mut bundle = build_bundle_from_repo(repo_root, "2026.12.15.1", "2026-12-15T00:00:00Z")
            .expect("build repo bundle");
        let models = bundle["models"].as_array().expect("models array");
        let astra = models
            .iter()
            .find(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6.3-astra")
            .expect("gpt-6.3-astra present in repo catalog bundle");
        assert_eq!(astra["context_window"], 1_050_000);
        assert_eq!(astra["max_output_tokens"], 128_000);
        assert_eq!(astra["release_date"], "2026-12-11");
        assert_eq!(astra["list_pricing"]["input"], 8.0);
        assert_eq!(astra["list_pricing"]["output"], 40.0);
        assert_eq!(astra["list_pricing"]["cache_read"], 0.4);
        assert_eq!(
            astra["inference_profile"]["reasoning"]["default_effort"],
            "medium"
        );
        assert_eq!(
            astra["inference_profile"]["reasoning"]["can_disable"],
            false
        );

        for (cid, mid) in [
            ("google", "gemini-4-neon"),
            ("zhipu", "glm-5.4"),
            ("tencent", "hy4-flash"),
            ("stepfun", "step-5"),
            ("meta", "muse-ember-1.1"),
            ("minimax", "MiniMax-M4"),
        ] {
            assert!(
                models
                    .iter()
                    .any(|m| m["creator_id"] == cid && m["model_id"] == mid),
                "expected {cid}/{mid} in built catalog bundle"
            );
        }

        let keypair = ReleaseSigningKeypair::generate().unwrap();
        let sig = sign_bundle_value(&mut bundle, &keypair).unwrap();
        assert_eq!(sig.key_id, keypair.key_id());

        let bytes = serde_json::to_vec(&bundle).unwrap();
        let trusted =
            TrustedReleaseKeys::from_single_public_bytes(keypair.public_key_bytes(), "test");
        let verified = verify_bundle_bytes(&bytes, None, &trusted).expect("verify signed bundle");
        assert_eq!(verified.catalog_version, "2026.12.15.1");
        assert!(verified.model_count >= 100);
        assert!(
            verified.provider_template_count >= 50,
            "expected full provider_templates in built bundle, got {}",
            verified.provider_template_count
        );
        assert!(
            verified.mcp_catalog_count > 0,
            "expected curated mcp_catalog in built bundle"
        );
        assert!(
            verified.skills_catalog_count > 0,
            "expected curated skills_catalog in built bundle"
        );

        // Tamper test: mutating a single pricing field must fail verification.
        let mut tampered = bundle.clone();
        tampered["pricing_tables"]["model_pricing"]["gpt-6.3-astra"]["input"] = json!(0.01);
        let tampered_bytes = serde_json::to_vec(&tampered).unwrap();
        assert!(verify_bundle_bytes(&tampered_bytes, None, &trusted).is_err());
    }
}
