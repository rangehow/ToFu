//! Deck-level theme tokens & restyle validation (`packages/tofu-media-studio/src`).

use serde_json::{json, Map, Value};

pub const PALETTE_SLOTS: [&str; 6] = ["bg", "ink", "primary", "accent", "muted", "hairline"];
pub const FONT_STYLE_ROLES: [&str; 4] = ["title", "body", "caption", "bignum"];
const MAX_PALETTE_ENTRIES: usize = 12;

#[derive(Clone, Copy, Debug)]
pub struct CuratedThemePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub tone: &'static str,
    pub scenario: &'static str,
    pub bg: &'static str,
    pub ink: &'static str,
    pub primary: &'static str,
    pub accent: &'static str,
    pub muted: &'static str,
    pub hairline: &'static str,
    pub display_font: &'static str,
    pub body_font: &'static str,
    pub latin_font: &'static str,
}

/// Contrast-verified curated slide theme presets (WCAG AA >= 4.5:1 ink/bg and >= 3:1 accent/bg).
pub const CURATED_THEME_PRESETS: &[CuratedThemePreset] = &[
    CuratedThemePreset {
        id: "editorial_ink",
        label: "Editorial Ink",
        tone: "light",
        scenario: "Executive strategy, consulting, research briefings",
        bg: "#FAF8F5",
        ink: "#161B22",
        primary: "#1D3557",
        accent: "#C84B31",
        muted: "#57606A",
        hairline: "#D8D3C8",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "midnight_tech",
        label: "Midnight Tech",
        tone: "dark",
        scenario: "Product launches, AI/engineering architecture, demos",
        bg: "#0B1220",
        ink: "#F1F5F9",
        primary: "#38BDF8",
        accent: "#F59E0B",
        muted: "#94A3B8",
        hairline: "#243247",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "executive_navy",
        label: "Executive Navy",
        tone: "light",
        scenario: "Board decks, business plans, quarterly reviews",
        bg: "#FFFFFF",
        ink: "#111827",
        primary: "#1B365D",
        accent: "#B45309",
        muted: "#4B5563",
        hairline: "#D1D5DB",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "warm_studio",
        label: "Warm Studio",
        tone: "light",
        scenario: "Brand pitches, design reviews, creative storytelling",
        bg: "#F7F3EC",
        ink: "#231F20",
        primary: "#9A3412",
        accent: "#2F6F4E",
        muted: "#5C544E",
        hairline: "#DDD4C6",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "academic_slate",
        label: "Academic Slate",
        tone: "light",
        scenario: "Papers, conference talks, thesis defenses",
        bg: "#FFFFFF",
        ink: "#1E293B",
        primary: "#1E40AF",
        accent: "#9F1239",
        muted: "#475569",
        hairline: "#CBD5E1",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "botanical_calm",
        label: "Botanical Calm",
        tone: "light",
        scenario: "Training, education, sustainability, workshops",
        bg: "#F3F7F4",
        ink: "#16261F",
        primary: "#1F5E46",
        accent: "#B45309",
        muted: "#4B6358",
        hairline: "#C9DBD0",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "minimal_swiss",
        label: "Minimal Swiss",
        tone: "light",
        scenario: "Data storytelling, modern minimalism, technical specs",
        bg: "#FFFFFF",
        ink: "#0F172A",
        primary: "#0F172A",
        accent: "#DC2626",
        muted: "#475569",
        hairline: "#E2E8F0",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
    CuratedThemePreset {
        id: "obsidian_gold",
        label: "Obsidian Gold",
        tone: "dark",
        scenario: "Keynotes, showcase decks, premium brand unveilings",
        bg: "#111318",
        ink: "#F5F2EB",
        primary: "#E0B354",
        accent: "#60A5FA",
        muted: "#A1A7B3",
        hairline: "#292E3A",
        display_font: "MiSans",
        body_font: "MiSans",
        latin_font: "MiSans",
    },
];

pub fn find_theme_preset(name: &str) -> Option<&'static CuratedThemePreset> {
    let key = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    CURATED_THEME_PRESETS
        .iter()
        .find(|p| p.id == key || p.label.to_ascii_lowercase().replace(' ', "_") == key)
}

pub fn preset_to_theme_tokens(preset: &CuratedThemePreset) -> Value {
    let mut colors = Map::new();
    colors.insert("bg".into(), json!(preset.bg));
    colors.insert("ink".into(), json!(preset.ink));
    colors.insert("primary".into(), json!(preset.primary));
    colors.insert("accent".into(), json!(preset.accent));
    colors.insert("muted".into(), json!(preset.muted));
    colors.insert("hairline".into(), json!(preset.hairline));
    let mut tokens = build_theme_tokens(
        &colors,
        preset.display_font,
        preset.body_font,
        preset.latin_font,
    );
    if let Some(obj) = tokens.as_object_mut() {
        obj.insert("preset".into(), json!(preset.id));
        obj.insert("label".into(), json!(preset.label));
        obj.insert("tone".into(), json!(preset.tone));
    }
    tokens
}

pub fn list_theme_presets() -> Vec<Value> {
    CURATED_THEME_PRESETS
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "label": p.label,
                "tone": p.tone,
                "scenario": p.scenario,
                "colors": {
                    "bg": p.bg,
                    "ink": p.ink,
                    "primary": p.primary,
                    "accent": p.accent,
                    "muted": p.muted,
                    "hairline": p.hairline,
                }
            })
        })
        .collect()
}

/// Resolve a deck theme from an optional theme object/string and optional preset hint,
/// always returning a complete token tree (`colors`, `textStyles`, `tableStyles`) and
/// the resolved curated preset id when one was applied.
pub fn resolve_deck_theme(
    theme_val: Option<&Value>,
    preset_hint: Option<&str>,
) -> (Value, Option<String>) {
    let explicit_preset = preset_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            theme_val.and_then(|v| {
                v.as_str().or_else(|| {
                    v.get("preset")
                        .or_else(|| v.get("theme_preset"))
                        .or_else(|| v.get("id"))
                        .and_then(Value::as_str)
                })
            })
        });

    let base_preset = explicit_preset
        .and_then(find_theme_preset)
        .unwrap_or(&CURATED_THEME_PRESETS[0]);
    let mut base = preset_to_theme_tokens(base_preset);
    let mut resolved_id = Some(base_preset.id.to_owned());

    if let Some(Value::Object(obj)) = theme_val {
        let mut custom_colors: Option<Map<String, Value>> = None;
        if let Some(Value::Object(cmap)) = obj.get("colors") {
            let mut valid = Map::new();
            for (k, v) in cmap {
                if valid_palette_value(Some(v)) {
                    valid.insert(k.clone(), v.clone());
                }
            }
            if !valid.is_empty() {
                if explicit_preset.is_none() {
                    resolved_id = None;
                }
                custom_colors = Some(valid);
            }
        }
        if let Some(cmap) = custom_colors {
            if let Some(base_colors) = base.get_mut("colors").and_then(Value::as_object_mut) {
                for (k, v) in cmap {
                    base_colors.insert(k, v);
                }
                // Keep default table first-row ink synced with `$bg`
                if let Some(bg) = base_colors.get("bg").cloned() {
                    if let Some(first_row) = base
                        .get_mut("tableStyles")
                        .and_then(|ts| ts.get_mut("default"))
                        .and_then(|d| d.get_mut("firstRowStyle"))
                        .and_then(Value::as_object_mut)
                    {
                        first_row.insert("color".into(), bg);
                    }
                }
            }
        }
        if let Some(Value::Object(tstyles)) = obj.get("textStyles") {
            if let Some(base_ts) = base.get_mut("textStyles").and_then(Value::as_object_mut) {
                for (role, style) in tstyles {
                    if let Some(style_obj) = style.as_object() {
                        let entry = base_ts
                            .entry(role.clone())
                            .or_insert_with(|| Value::Object(Map::new()));
                        if let Some(em) = entry.as_object_mut() {
                            for (sk, sv) in style_obj {
                                em.insert(sk.clone(), sv.clone());
                            }
                        }
                    }
                }
            }
        }
        if let Some(Value::Object(tbl_styles)) = obj.get("tableStyles") {
            if let Some(base_tbl) = base.get_mut("tableStyles").and_then(Value::as_object_mut) {
                for (k, v) in tbl_styles {
                    base_tbl.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(Value::Object(fonts)) = obj.get("fonts") {
            if let Some(base_ts) = base.get_mut("textStyles").and_then(Value::as_object_mut) {
                for (role, fam) in fonts {
                    if let Some(fstr) = fam.as_str().filter(|s| !s.trim().is_empty()) {
                        let entry = base_ts
                            .entry(role.clone())
                            .or_insert_with(|| Value::Object(Map::new()));
                        if let Some(em) = entry.as_object_mut() {
                            em.insert("fontFamily".into(), json!(fstr.trim()));
                        }
                    }
                }
            }
        }
    }

    (base, resolved_id)
}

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
