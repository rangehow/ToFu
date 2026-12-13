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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_and_font_role_validators_reject_invalid_slots_and_non_hex_colors() {
        assert!(valid_palette_value(Some(&json!("#16283C"))));
        assert!(valid_palette_value(Some(&json!("#16283CFF"))));
        assert!(!valid_palette_value(Some(&json!("#123"))));
        assert!(!valid_palette_value(Some(&json!("16283C"))));
        assert!(!valid_palette_value(Some(&json!("#GGGGGG"))));
        assert!(!valid_palette_value(Some(&json!(123456))));

        assert!(
            validate_palette_colors(Some(&json!({"bg": "#FFFFFF", "ink": "#111111"})), true)
                .is_empty()
        );
        assert_eq!(
            validate_palette_colors(Some(&json!({})), true),
            vec!["colors must be a non-empty object"]
        );
        let unknown_slot = validate_palette_colors(Some(&json!({"neon": "#FF00FF"})), true);
        assert_eq!(unknown_slot.len(), 1);
        assert!(
            unknown_slot[0].contains("unknown palette slots ['neon']"),
            "{}",
            unknown_slot[0]
        );

        let bad_hex = validate_palette_colors(Some(&json!({"accent": "red"})), true);
        assert_eq!(
            bad_hex,
            vec!["palette values must be #RRGGBB[AA] hex; invalid: ['accent']"]
        );

        assert!(
            validate_font_roles(Some(&json!({"title": "Inter", "body": "MiSans"})), true)
                .is_empty()
        );
        assert_eq!(
            validate_font_roles(Some(&json!({})), true),
            vec!["fonts must be a non-empty object"]
        );
        let bad_role = validate_font_roles(Some(&json!({"sidebar": "Inter"})), false);
        assert_eq!(bad_role.len(), 1);
        assert!(
            bad_role[0].contains("unknown font roles ['sidebar']"),
            "{}",
            bad_role[0]
        );
    }

    #[test]
    fn build_theme_tokens_and_apply_manifest_theme_mutation_update_slots_cleanly() {
        let mut colors = Map::new();
        colors.insert("bg".into(), json!("#F8F7F4"));
        colors.insert("ink".into(), json!("#1B2430"));
        colors.insert("primary".into(), json!("#16283C"));
        colors.insert("accent".into(), json!("#C0652B"));
        colors.insert("muted".into(), json!("#6B7280"));
        colors.insert("hairline".into(), json!("#D8D5CE"));

        let tokens = build_theme_tokens(&colors, "Playfair", "", "JetBrains Mono");
        assert_eq!(
            tokens["textStyles"]["title"]["fontFamily"],
            json!("Playfair")
        );
        assert_eq!(tokens["textStyles"]["body"]["fontFamily"], json!("MiSans"));
        assert_eq!(
            tokens["textStyles"]["bignum"]["fontFamily"],
            json!("JetBrains Mono")
        );
        assert_eq!(
            tokens["tableStyles"]["default"]["firstRowStyle"]["color"],
            json!("#F8F7F4")
        );

        let mut color_override = Map::new();
        color_override.insert("accent".into(), json!("  #0055FF "));
        let mut font_override = Map::new();
        font_override.insert("body".into(), json!("Inter"));

        let mutated = apply_manifest_theme_mutation(
            &json!({"version": "v2"}),
            Some(&tokens),
            Some(&color_override),
            Some(&font_override),
        );
        assert_eq!(mutated["theme"]["colors"]["accent"], json!("#0055FF"));
        assert_eq!(mutated["theme"]["colors"]["primary"], json!("#16283C"));
        assert_eq!(
            mutated["theme"]["textStyles"]["body"]["fontFamily"],
            json!("Inter")
        );
        assert_eq!(
            mutated["theme"]["textStyles"]["title"]["fontFamily"],
            json!("Playfair")
        );
    }
}
