//! Curated, license-vetted typeface registry, resolution, CSS `@font-face`
//! generation, weight matching, and store alias staging (pure Rust).

use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

use crate::design_sys::store::{sha256_hex, store_bytes_inner};
use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const MIN_FONT_BYTES: usize = 8192;

pub struct LicenseDef {
    pub id: &'static str,
    pub name: &'static str,
    pub url: &'static str,
    pub note: &'static str,
}

pub struct FontSourceDef {
    pub weight: i64,
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: usize,
    pub fmt: &'static str,
}

pub struct FontFaceDef {
    pub id: &'static str,
    pub family: &'static str,
    pub label: &'static str,
    pub roles: &'static [&'static str],
    pub scenarios: &'static [&'static str],
    pub sources: &'static [FontSourceDef],
    pub license_id: &'static str,
    pub fallback_stack: &'static str,
    pub note: &'static str,
}

pub const LICENSES: &[LicenseDef] = &[
    LicenseDef {
        id: "ofl-1.1",
        name: "SIL Open Font License 1.1",
        url: "https://openfontlicense.org/",
        note: "Free for commercial use, embedding and modification; the font itself may not be sold on its own.",
    },
    LicenseDef {
        id: "misans-free",
        name: "MiSans 字体知识产权许可协议(免费商用)",
        url: "https://hyperos.mi.com/font/",
        note: "Xiaomi grants free commercial use; no resale of the font file itself, no trademark use.",
    },
    LicenseDef {
        id: "alimama-free",
        name: "阿里妈妈字体授权声明(免费商用)",
        url: "https://fonts.alibabagroup.com/",
        note: "Alimama grants individuals and enterprises free commercial use of the font software.",
    },
    LicenseDef {
        id: "zcool-free",
        name: "站酷字体免费商用声明",
        url: "https://www.zcool.com.cn/assets/ZNzg1Ng==",
        note: "免费授权全社会使用(包括商用)。",
    },
];

pub const FONT_REGISTRY: &[FontFaceDef] = &[
    FontFaceDef {
        id: "misans",
        family: "MiSans",
        label: "小米 MiSans",
        roles: &["display", "body"],
        scenarios: &[
            "tech-engineering",
            "business-plan",
            "management-report",
            "analysis-decision",
        ],
        sources: &[
            FontSourceDef {
                weight: 400,
                url: "https://cdn.jsdelivr.net/npm/@fontpkg/mi-sans@4.3.0/MiSans-Regular.otf",
                sha256: "962c1755fbfe9e0ac9762c9ec954784dcf0beb8cc2731537abddf8371b164b9a",
                size: 6499984,
                fmt: "opentype",
            },
            FontSourceDef {
                weight: 600,
                url: "https://cdn.jsdelivr.net/npm/@fontpkg/mi-sans@4.3.0/MiSans-Demibold.otf",
                sha256: "67824977c8be99f4d47cef03c7a45c22dc37047b8be158b24941d11c3ad56455",
                size: 6456744,
                fmt: "opentype",
            },
            FontSourceDef {
                weight: 700,
                url: "https://cdn.jsdelivr.net/npm/@fontpkg/mi-sans@4.3.0/MiSans-Bold.otf",
                sha256: "bff025b049c83d614fdabfbee0e4c2e4569ff9956745e669a45da1b7a4ea09a8",
                size: 6573740,
                fmt: "opentype",
            },
        ],
        license_id: "misans-free",
        fallback_stack: "sans-serif",
        note: "现代几何黑体,屏幕阅读极佳;科技/商务/汇报的默认首选。",
    },
    FontFaceDef {
        id: "noto-sans-sc",
        family: "Noto Sans SC",
        label: "思源黑体",
        roles: &["body"],
        scenarios: &[
            "management-report",
            "academic-research",
            "education-training",
        ],
        sources: &[
            FontSourceDef {
                weight: 400,
                url: "https://cdn.jsdelivr.net/fontsource/fonts/noto-sans-sc@5.3.1/chinese-simplified-400-normal.woff2",
                sha256: "95e3633b6a98f764ba3adfb54504a0cd4799328c009adf9081d6c1850f9c4c78",
                size: 1142552,
                fmt: "woff2",
            },
            FontSourceDef {
                weight: 700,
                url: "https://cdn.jsdelivr.net/fontsource/fonts/noto-sans-sc@5.3.1/chinese-simplified-700-normal.woff2",
                sha256: "e1df51edc00bce27b58044e829fb8ec6accc8a5daece475413de90d52818845c",
                size: 1172244,
                fmt: "woff2",
            },
        ],
        license_id: "ofl-1.1",
        fallback_stack: "sans-serif",
        note: "中性通用正文黑体;因太常见,仅作 fallback 级正文使用。",
    },
    FontFaceDef {
        id: "noto-serif-sc",
        family: "Noto Serif SC",
        label: "思源宋体",
        roles: &["display", "body"],
        scenarios: &["academic-research", "brand-creative"],
        sources: &[
            FontSourceDef {
                weight: 400,
                url: "https://cdn.jsdelivr.net/fontsource/fonts/noto-serif-sc@5.3.1/chinese-simplified-400-normal.woff2",
                sha256: "0d5a3fd4981d7cc03ad357775de336b27d41394158d52c7bdda1ab2c68fa1845",
                size: 1509736,
                fmt: "woff2",
            },
            FontSourceDef {
                weight: 700,
                url: "https://cdn.jsdelivr.net/fontsource/fonts/noto-serif-sc@5.3.1/chinese-simplified-700-normal.woff2",
                sha256: "6fee904c45179102c1176bab222caeea1b5618c8aa2701644d0aacd34ccab533",
                size: 1558272,
                fmt: "woff2",
            },
        ],
        license_id: "ofl-1.1",
        fallback_stack: "sans-serif",
        note: "宋体衬线,文化/学术/正式场合的正文与标题。",
    },
    FontFaceDef {
        id: "smiley-sans",
        family: "Smiley Sans",
        label: "得意黑",
        roles: &["display"],
        scenarios: &["brand-creative", "business-plan"],
        sources: &[FontSourceDef {
            weight: 400,
            url: "https://cdn.jsdelivr.net/npm/@fontpkg/smiley-sans@2.0.4/SmileySans-Oblique.otf.woff2",
            sha256: "4895e7a5b72753b7d4bf090581fbc4375e0ec53484944f369a584588f1eeaf08",
            size: 1361268,
            fmt: "woff2",
        }],
        license_id: "ofl-1.1",
        fallback_stack: "sans-serif",
        note: "窄斜美术黑体,人文感+几何感;创意/品牌页标题(无正体,勿作正文)。",
    },
    FontFaceDef {
        id: "alimama-shuheiti",
        family: "Alimama ShuHeiTi",
        label: "阿里妈妈数黑体",
        roles: &["display"],
        scenarios: &["business-plan", "management-report"],
        sources: &[FontSourceDef {
            weight: 700,
            url: "https://cdn.jsdelivr.net/npm/@fontpkg/alimama-shu-hei-ti@1.0.5/AlimamaShuHeiTi-Bold.woff2",
            sha256: "736cfeb978bbdccd0404f0e56a561174cbff078133214254908e29655a9505e6",
            size: 594404,
            fmt: "woff2",
        }],
        license_id: "alimama-free",
        fallback_stack: "sans-serif",
        note: "几何粗黑,商业感强;电商/营销/商务大标题。",
    },
    FontFaceDef {
        id: "alimama-daoliti",
        family: "Alimama DaoLiTi",
        label: "阿里妈妈刀隶体",
        roles: &["display"],
        scenarios: &["brand-creative"],
        sources: &[FontSourceDef {
            weight: 400,
            url: "https://cdn.jsdelivr.net/npm/@fontpkg/alimama-dao-li-ti@1.0.5/AlimamaDaoLiTi.woff2",
            sha256: "4435a6382d23ee14c7cbc24f9ea553dabe0046140e4dda95e2838c42744666a7",
            size: 3416988,
            fmt: "woff2",
        }],
        license_id: "alimama-free",
        fallback_stack: "sans-serif",
        note: "隶书刀锋,国潮/文化/艺术类封面与章节页标题。",
    },
    FontFaceDef {
        id: "lxgw-wenkai",
        family: "LXGW WenKai",
        label: "霞鹜文楷",
        roles: &["body", "display"],
        scenarios: &["education-training", "brand-creative"],
        sources: &[
            FontSourceDef {
                weight: 400,
                url: "https://cdn.jsdelivr.net/npm/@fontsource/lxgw-wenkai@5.3.0/files/lxgw-wenkai-latin-300-normal.woff2",
                sha256: "73311ce540f4ed6ca41325d28e48037acf0d78e08de0f9f10078cd17ec19eb0f",
                size: 8811960,
                fmt: "woff2",
            },
            FontSourceDef {
                weight: 700,
                url: "https://cdn.jsdelivr.net/npm/@fontsource/lxgw-wenkai@5.3.0/files/lxgw-wenkai-latin-700-normal.woff2",
                sha256: "dc30e882f78e63546ffdda0e0e5d32fd9e12d64aede873d266dea2f89ba39dce",
                size: 7485292,
                fmt: "woff2",
            },
        ],
        license_id: "ofl-1.1",
        fallback_stack: "sans-serif",
        note: "温润楷体,教育/人文/轻叙事正文与标题。",
    },
    FontFaceDef {
        id: "zcool-wenyiti",
        family: "ZCOOL WenYiTi",
        label: "站酷文艺体",
        roles: &["display", "body"],
        scenarios: &["brand-creative", "education-training"],
        sources: &[FontSourceDef {
            weight: 400,
            url: "https://raw.githubusercontent.com/wordshub/free-font/master/assets/font/%E4%B8%AD%E6%96%87/%E7%AB%99%E9%85%B7%E5%AD%97%E4%BD%93%E7%B3%BB%E5%88%97/%E7%AB%99%E9%85%B7%E6%96%87%E8%89%BA%E4%BD%93.ttf",
            sha256: "92f38e2c2cfbfe2760a26a4273c3505c1a1aec41aada725eeba416c15e131fbd",
            size: 3973176,
            fmt: "truetype",
        }],
        license_id: "zcool-free",
        fallback_stack: "sans-serif",
        note: "清新手写感文艺体;轻设计/生活方式题材。",
    },
    FontFaceDef {
        id: "liter",
        family: "Liter",
        label: "Liter",
        roles: &["latin"],
        scenarios: &["tech-engineering", "analysis-decision"],
        sources: &[FontSourceDef {
            weight: 400,
            url: "https://cdn.jsdelivr.net/fontsource/fonts/liter@5.3.0/latin-400-normal.woff2",
            sha256: "fe2a35c3a43761865e0f5d72f44aa40c73de569c0d1990649060a59839d39677",
            size: 17688,
            fmt: "woff2",
        }],
        license_id: "ofl-1.1",
        fallback_stack: "sans-serif",
        note: "现代 neo-grotesque 拉丁体;科技/产品页的西文与数字。",
    },
    FontFaceDef {
        id: "oranienbaum",
        family: "Oranienbaum",
        label: "Oranienbaum",
        roles: &["latin"],
        scenarios: &["brand-creative"],
        sources: &[FontSourceDef {
            weight: 400,
            url: "https://cdn.jsdelivr.net/fontsource/fonts/oranienbaum@5.3.0/latin-400-normal.woff2",
            sha256: "8ab24c8b63edb5f7307d7eb83a0613bbfcec267700d781324d4462ce4ea897f6",
            size: 20504,
            fmt: "woff2",
        }],
        license_id: "ofl-1.1",
        fallback_stack: "sans-serif",
        note: "高对比现代衬线拉丁体;时尚/艺术题材的西文大标题。",
    },
];

pub const FAMILY_ALIASES: &[(&str, &str)] = &[
    ("noto sans cjk sc", "noto-sans-sc"),
    ("source han sans sc", "noto-sans-sc"),
    ("source han sans cn", "noto-sans-sc"),
    ("noto serif cjk sc", "noto-serif-sc"),
    ("source han serif sc", "noto-serif-sc"),
];

pub const PAIRINGS: &[(&str, [&str; 3])] = &[
    ("tech-engineering", ["misans", "misans", "liter"]),
    ("analysis-decision", ["misans", "noto-sans-sc", "liter"]),
    ("business-plan", ["alimama-shuheiti", "misans", "liter"]),
    (
        "management-report",
        ["alimama-shuheiti", "noto-sans-sc", "liter"],
    ),
    (
        "academic-research",
        ["noto-serif-sc", "noto-serif-sc", "oranienbaum"],
    ),
    ("career-interview", ["misans", "noto-sans-sc", "liter"]),
    (
        "education-training",
        ["lxgw-wenkai", "lxgw-wenkai", "liter"],
    ),
    (
        "brand-creative",
        ["smiley-sans", "zcool-wenyiti", "oranienbaum"],
    ),
];

pub fn get_font(font_id: &str) -> Option<&'static FontFaceDef> {
    FONT_REGISTRY.iter().find(|f| f.id == font_id)
}

pub fn resolve_font(value: &str) -> Option<&'static FontFaceDef> {
    let key = value.trim();
    if key.is_empty() {
        return None;
    }
    if let Some(face) = get_font(key) {
        return Some(face);
    }
    let lowered = key.to_lowercase();
    if let Some(face) = FONT_REGISTRY
        .iter()
        .find(|f| f.family.to_lowercase() == lowered)
    {
        return Some(face);
    }
    if let Some((_, target_id)) = FAMILY_ALIASES.iter().find(|(alias, _)| *alias == lowered) {
        return get_font(target_id);
    }
    None
}

pub fn op_catalog() -> CoreUtilsResult<Value> {
    let mut licenses = Map::new();
    for lic in LICENSES {
        licenses.insert(
            lic.id.to_string(),
            json!({
                "name": lic.name,
                "url": lic.url,
                "note": lic.note,
            }),
        );
    }

    let registry: Vec<Value> = FONT_REGISTRY
        .iter()
        .map(|f| {
            let sources: Vec<Value> = f
                .sources
                .iter()
                .map(|s| {
                    json!({
                        "weight": s.weight,
                        "url": s.url,
                        "sha256": s.sha256,
                        "size": s.size,
                        "fmt": s.fmt,
                    })
                })
                .collect();
            json!({
                "id": f.id,
                "family": f.family,
                "label": f.label,
                "roles": f.roles,
                "scenarios": f.scenarios,
                "sources": sources,
                "license_id": f.license_id,
                "fallback_stack": f.fallback_stack,
                "note": f.note,
            })
        })
        .collect();

    let mut aliases = Map::new();
    for (k, v) in FAMILY_ALIASES {
        aliases.insert((*k).to_string(), Value::String((*v).to_string()));
    }

    let mut pairings = Map::new();
    for (scenario, ids) in PAIRINGS {
        pairings.insert((*scenario).to_string(), json!(ids));
    }

    Ok(json!({
        "licenses": Value::Object(licenses),
        "registry": registry,
        "family_aliases": Value::Object(aliases),
        "pairings": Value::Object(pairings),
        "min_font_bytes": MIN_FONT_BYTES,
    }))
}

pub fn op_resolve(payload: &Value) -> CoreUtilsResult<Value> {
    let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
    match resolve_font(value) {
        Some(f) => Ok(Value::String(f.id.to_string())),
        None => Ok(Value::Null),
    }
}

pub fn op_canonical_family(payload: &Value) -> CoreUtilsResult<Value> {
    let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
    let fallback = payload
        .get("fallback")
        .and_then(Value::as_str)
        .unwrap_or("");
    let result = match resolve_font(value) {
        Some(f) => f.family.to_string(),
        None if !value.is_empty() => value.to_string(),
        None => fallback.to_string(),
    };
    Ok(Value::String(result))
}

pub fn op_list(payload: &Value) -> CoreUtilsResult<Value> {
    let scenario = payload
        .get("scenario")
        .and_then(Value::as_str)
        .unwrap_or("");
    let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
    let ids: Vec<&str> = FONT_REGISTRY
        .iter()
        .filter(|f| {
            (scenario.is_empty() || f.scenarios.contains(&scenario))
                && (role.is_empty() || f.roles.contains(&role))
        })
        .map(|f| f.id)
        .collect();
    Ok(json!(ids))
}

pub fn op_pairing(payload: &Value) -> CoreUtilsResult<Value> {
    let scenario = payload
        .get("scenario")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ids = PAIRINGS
        .iter()
        .find(|(s, _)| *s == scenario)
        .map(|(_, ids)| *ids)
        .unwrap_or(["misans", "misans", "liter"]);
    Ok(json!(ids))
}

fn url_suffix(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    let base = without_query
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(without_query);
    match base.rfind('.') {
        Some(pos) if pos > 0 => base[pos..].to_string(),
        _ => ".woff2".to_string(),
    }
}

pub fn op_select_weight(payload: &Value) -> CoreUtilsResult<Value> {
    let font_id = payload.get("font_id").and_then(Value::as_str).unwrap_or("");
    let weight = payload.get("weight").and_then(Value::as_i64).unwrap_or(400);
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sources = payload
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if sources.is_empty() {
        return Ok(json!({"found": false}));
    }

    let exact = sources
        .iter()
        .find(|s| s.get("weight").and_then(Value::as_i64) == Some(weight));
    let chosen = match exact {
        Some(s) => s,
        None => {
            let nearest = sources
                .iter()
                .min_by_key(|s| {
                    s.get("weight")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .abs_diff(weight)
                })
                .ok_or_else(|| CoreUtilsError::value_error("empty font sources"))?;
            let nw = nearest.get("weight").and_then(Value::as_i64).unwrap_or(0);
            if nw.abs_diff(weight) > 200 {
                return Ok(json!({"found": false}));
            }
            nearest
        }
    };

    let src_weight = chosen
        .get("weight")
        .and_then(Value::as_i64)
        .unwrap_or(weight);
    let src_url = chosen.get("url").and_then(Value::as_str).unwrap_or("");
    let suffix = url_suffix(src_url);
    let lib_dir = Path::new(store_dir).join(font_id);
    let cached = lib_dir.join(format!("w{src_weight}{suffix}"));

    Ok(json!({
        "found": true,
        "source": chosen,
        "suffix": suffix,
        "lib_dir": lib_dir.to_string_lossy(),
        "cached": cached.to_string_lossy(),
    }))
}

pub fn op_install_alias(payload: &Value) -> CoreUtilsResult<Value> {
    let store_root = payload
        .get("store_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let store_dir = payload
        .get("store_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let font_id = payload.get("font_id").and_then(Value::as_str).unwrap_or("");
    let weight = payload.get("weight").and_then(Value::as_i64).unwrap_or(400);
    let suffix = payload
        .get("suffix")
        .and_then(Value::as_str)
        .unwrap_or(".woff2");
    let expected_sha256 = payload.get("sha256").and_then(Value::as_str).unwrap_or("");
    let cached_str = payload.get("cached").and_then(Value::as_str).unwrap_or("");
    let data_b64 = payload
        .get("data_b64")
        .and_then(Value::as_str)
        .unwrap_or("");

    let data = base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|e| CoreUtilsError::value_error(format!("invalid font base64: {e}")))?;

    let asset_name = format!("{font_id}-w{weight}{suffix}");
    let subdir = format!("fonts/{font_id}");
    let outcome = match store_bytes_inner(store_root, &data, &asset_name, &subdir, expected_sha256)
    {
        Ok(o) => o,
        Err(e) => {
            return Ok(json!({
                "ok": false,
                "error": e.message,
                "path": "",
            }));
        }
    };

    let lib_dir = Path::new(store_dir).join(font_id);
    if let Err(e) = fs::create_dir_all(&lib_dir) {
        return Ok(json!({
            "ok": false,
            "error": format!("alias dir create failed: {e}"),
            "path": "",
        }));
    }
    let digest20 = &sha256_hex(&data)[..20];
    let stored = lib_dir.join(format!("{digest20}{suffix}"));
    let cached = Path::new(cached_str);
    if stored.is_file() {
        if fs::symlink_metadata(cached).is_ok() {
            let _ = fs::remove_file(cached);
        }
        let link_res =
            fs::hard_link(&stored, cached).or_else(|_| fs::copy(&stored, cached).map(|_| ()));
        match link_res {
            Ok(()) => {
                return Ok(json!({
                    "ok": true,
                    "path": cached_str,
                    "bytes": data.len(),
                    "stored_new": outcome.stored,
                    "asset_name": asset_name,
                }));
            }
            Err(e) => {
                return Ok(json!({
                    "ok": false,
                    "error": format!("alias failed for {font_id} w{weight}: {e}"),
                    "path": "",
                }));
            }
        }
    }
    Ok(json!({
        "ok": false,
        "error": format!("stored font missing at {}", stored.to_string_lossy()),
        "path": "",
    }))
}

pub fn op_face_block(payload: &Value) -> CoreUtilsResult<Value> {
    let faces = payload
        .get("faces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rel_entries = payload
        .get("rel_paths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut rel_map: std::collections::HashMap<(String, i64), String> =
        std::collections::HashMap::new();
    for entry in rel_entries {
        let (Some(fid), Some(w), Some(rel)) = (
            entry.get("font_id").and_then(Value::as_str),
            entry.get("weight").and_then(Value::as_i64),
            entry.get("rel").and_then(Value::as_str),
        ) else {
            continue;
        };
        if !rel.is_empty() {
            rel_map.insert((fid.to_string(), w), rel.to_string());
        }
    }

    let mut blocks: Vec<String> = Vec::new();
    for face in faces {
        let fid = face.get("id").and_then(Value::as_str).unwrap_or("");
        let family = face.get("family").and_then(Value::as_str).unwrap_or("");
        let sources = face
            .get("sources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for src in sources {
            let weight = src.get("weight").and_then(Value::as_i64).unwrap_or(400);
            let fmt = src.get("fmt").and_then(Value::as_str).unwrap_or("");
            if let Some(rel) = rel_map.get(&(fid.to_string(), weight)) {
                blocks.push(format!(
                    "@font-face {{ font-family: '{family}'; src: url('{rel}') format('{fmt}'); font-weight: {weight}; font-style: normal; font-display: block; }}"
                ));
            }
        }
    }
    Ok(Value::String(blocks.join("\n")))
}

pub fn op_registry_summary() -> CoreUtilsResult<Value> {
    let rows: Vec<String> = FONT_REGISTRY
        .iter()
        .map(|f| {
            let weights: Vec<String> = f.sources.iter().map(|s| s.weight.to_string()).collect();
            format!(
                "{:<20} {:<18} w[{}] {}",
                f.id,
                f.family,
                weights.join("/"),
                f.license_id
            )
        })
        .collect();
    Ok(Value::String(rows.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_font_registry_integrity() {
        let mut ids = HashSet::new();
        for f in FONT_REGISTRY {
            assert!(ids.insert(f.id), "duplicate font id {}", f.id);
            assert!(!f.sources.is_empty(), "{} has no sources", f.id);
            assert!(
                LICENSES.iter().any(|l| l.id == f.license_id),
                "unknown license {} on {}",
                f.license_id,
                f.id
            );
            for s in f.sources {
                assert!(s.url.starts_with("https://"));
                assert_eq!(s.sha256.len(), 64);
                assert!(s.size > 8000);
                assert!(matches!(s.fmt, "woff2" | "opentype" | "truetype"));
            }
        }
    }

    #[test]
    fn test_resolve_and_aliases() {
        assert_eq!(resolve_font("misans").unwrap().family, "MiSans");
        assert_eq!(resolve_font("MiSans").unwrap().id, "misans");
        assert_eq!(resolve_font("Noto Sans CJK SC").unwrap().id, "noto-sans-sc");
        assert_eq!(
            resolve_font("Source Han Serif SC").unwrap().id,
            "noto-serif-sc"
        );
        assert!(resolve_font("Comic Sans MS").is_none());
    }

    #[test]
    fn test_font_face_block() {
        let css = op_face_block(&json!({
            "faces": [{
                "id": "misans",
                "family": "MiSans",
                "sources": [{"weight": 400, "fmt": "opentype"}, {"weight": 700, "fmt": "opentype"}]
            }],
            "rel_paths": [{"font_id": "misans", "weight": 400, "rel": "assets/misans-w400.otf"}]
        }))
        .unwrap();
        let s = css.as_str().unwrap();
        assert!(s.contains("font-family: 'MiSans'"));
        assert!(s.contains("url('assets/misans-w400.otf') format('opentype')"));
        assert!(!s.contains("700"));
    }
}
