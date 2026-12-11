//! Deck-level theme tokens & restyle validation (`packages/tofu-media-studio/src`).

use serde_json::{json, Map, Value};

pub const PALETTE_SLOTS: [&str; 6] = ["bg", "ink", "primary", "accent", "muted", "hairline"];
pub const FONT_STYLE_ROLES: [&str; 4] = ["title", "body", "caption", "bignum"];
const MAX_PALETTE_ENTRIES: usize = 12;

pub fn valid_palette_value(value: Option<&Value>) -> bool {
    let Some(Value::String(s)) = value else {
        return false;
    };
    let bytes = s.as_bytes();
    (bytes.len() == 7 || bytes.len() == 9)
        && bytes[0] == b'#'
        && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

pub fn build_theme_tokens(
    colors: &Map<String, Value>,
    display_family: &str,
    body_family: &str,
    latin_family: &str,
) -> Value {
    let get_c = |k: &str| {
        colors
            .get(k)
            .cloned()
            .unwrap_or(Value::String(String::new()))
    };
    let bg = get_c("bg");
    let df = if display_family.is_empty() {
        "MiSans"
    } else {
        display_family
    };
    let bf = if body_family.is_empty() {
        "MiSans"
    } else {
        body_family
    };
    let lf = if latin_family.is_empty() {
        "MiSans"
    } else {
        latin_family
    };
    json!({
        "colors": {
            "bg": bg,
            "ink": get_c("ink"),
            "primary": get_c("primary"),
            "accent": get_c("accent"),
            "muted": get_c("muted"),
            "hairline": get_c("hairline"),
        },
        "textStyles": {
            "title": {
                "fontSize": 40,
                "color": "$primary",
                "bold": true,
                "fontFamily": df,
                "lineHeight": 1.2,
            },
            "body": {
                "fontSize": 18,
                "color": "$ink",
                "fontFamily": bf,
                "lineHeight": 1.5,
            },
            "caption": {
                "fontSize": 14,
                "color": "$muted",
                "fontFamily": bf,
            },
            "bignum": {
                "fontSize": 88,
                "color": "$accent",
                "bold": true,
                "fontFamily": lf,
            },
        },
        "tableStyles": {
            "default": {
                "firstRowStyle": {
                    "fill": { "type": "solid", "color": "$primary" },
                    "color": get_c("bg"),
                    "bold": true,
                },
                "cellStyle": {
                    "border": { "style": "solid", "width": 1, "color": "$hairline" },
                    "align": ["left", "middle"],
                },
                "bodyStyles": [],
            },
        },
    })
}

pub fn validate_palette_colors(colors: Option<&Value>, enforce_max: bool) -> Vec<String> {
    let Some(Value::Object(map)) = colors else {
        return vec![if enforce_max {
            "colors must be a non-empty object".to_owned()
        } else {
            "colors must be an object".to_owned()
        }];
    };
    if enforce_max && map.is_empty() {
        return vec!["colors must be a non-empty object".to_owned()];
    }
    if enforce_max && map.len() > MAX_PALETTE_ENTRIES {
        return vec![format!("colors exceeds {MAX_PALETTE_ENTRIES} entries")];
    }
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|k| !PALETTE_SLOTS.contains(&k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        let mut allowed: Vec<&str> = PALETTE_SLOTS.to_vec();
        allowed.sort();
        return vec![format!(
            "unknown palette slots {}; allowed: {}",
            py_list_repr(&unknown),
            py_str_list_repr(&allowed)
        )];
    }
    let bad: Vec<String> = map
        .iter()
        .filter(|(_, v)| !valid_palette_value(Some(v)))
        .map(|(k, _)| k.clone())
        .collect();
    if !bad.is_empty() {
        return vec![format!(
            "palette values must be #RRGGBB[AA] hex; invalid: {}",
            py_list_repr(&bad)
        )];
    }
    Vec::new()
}

pub fn validate_font_roles(fonts: Option<&Value>, require_non_empty: bool) -> Vec<String> {
    let Some(Value::Object(map)) = fonts else {
        return vec![if require_non_empty {
            "fonts must be a non-empty object".to_owned()
        } else {
            "fonts must be an object".to_owned()
        }];
    };
    if require_non_empty && map.is_empty() {
        return vec!["fonts must be a non-empty object".to_owned()];
    }
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|k| !FONT_STYLE_ROLES.contains(&k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        let mut allowed: Vec<&str> = FONT_STYLE_ROLES.to_vec();
        allowed.sort();
        return vec![format!(
            "unknown font roles {}; allowed: {}",
            py_list_repr(&unknown),
            py_str_list_repr(&allowed)
        )];
    }
    Vec::new()
}

pub fn apply_manifest_theme_mutation(
    manifest: &Value,
    theme_tokens: Option<&Value>,
    colors: Option<&Map<String, Value>>,
    resolved_fonts: Option<&Map<String, Value>>,
) -> Value {
    let mut data = manifest.as_object().cloned().unwrap_or_default();
    if let Some(tokens) = theme_tokens {
        if !tokens.is_null() {
            data.insert("theme".into(), tokens.clone());
        }
    }
    if let Some(cmap) = colors {
        if !cmap.is_empty() {
            let theme = data
                .entry("theme")
                .or_insert_with(|| Value::Object(Map::new()));
            if !theme.is_object() {
                *theme = Value::Object(Map::new());
            }
            let palette = theme
                .as_object_mut()
                .unwrap()
                .entry("colors")
                .or_insert_with(|| Value::Object(Map::new()));
            if !palette.is_object() {
                *palette = Value::Object(Map::new());
            }
            let pmap = palette.as_object_mut().unwrap();
            for (k, v) in cmap {
                if let Some(s) = v.as_str() {
                    pmap.insert(k.clone(), Value::String(s.trim().to_owned()));
                }
            }
        }
    }
    if let Some(fmap) = resolved_fonts {
        if !fmap.is_empty() {
            let theme = data
                .entry("theme")
                .or_insert_with(|| Value::Object(Map::new()));
            if !theme.is_object() {
                *theme = Value::Object(Map::new());
            }
            let styles = theme
                .as_object_mut()
                .unwrap()
                .entry("textStyles")
                .or_insert_with(|| Value::Object(Map::new()));
            if !styles.is_object() {
                *styles = Value::Object(Map::new());
            }
            let smap = styles.as_object_mut().unwrap();
            for (role, family) in fmap {
                let entry = smap
                    .entry(role.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !entry.is_object() {
                    *entry = Value::Object(Map::new());
                }
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("fontFamily".into(), family.clone());
            }
        }
    }
    Value::Object(data)
}

fn py_list_repr(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

fn py_str_list_repr(items: &[&str]) -> String {
    let inner = items
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}
