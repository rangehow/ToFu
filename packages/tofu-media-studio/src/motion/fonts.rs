use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

use super::gates::visible_text;

pub const CJK_SANS_FAMILY: &str = "Tofu Sans SC";

const SAFE_FAMILIES: &[&str] = &[
    "inter",
    "roboto",
    "open sans",
    "lato",
    "montserrat",
    "poppins",
    "source sans 3",
    "noto sans",
    "noto sans jp",
    "sans-serif",
    "serif",
    "monospace",
    "system-ui",
    "ui-sans-serif",
    "ui-serif",
    "ui-monospace",
    "cursive",
    "fantasy",
    "inherit",
    "initial",
    "unset",
    "revert",
    "emoji",
    "math",
];

fn face_family_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)@font-face\s*\{[^}]*?font-family\s*:\s*([^;}"']*(?:"[^"]*"|'[^']*')?[^;}"']*)"#,
        )
        .expect("valid regex")
    })
}

fn use_family_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let atom = r#"(?:'[^']*'|"[^"]*"|[^;}"'>,]+)"#;
        let pat = format!(r"(?i)\bfont-family\s*:\s*((?:{atom}\s*,\s*)*{atom})");
        Regex::new(&pat).expect("valid regex")
    })
}

fn split_families(blob: &str) -> Vec<String> {
    blob.split(',')
        .filter_map(|part| {
            let fam = part.trim().trim_matches(&['\'', '"'][..]).trim();
            if fam.is_empty() {
                None
            } else {
                Some(fam.to_string())
            }
        })
        .collect()
}

pub fn parse_fc_list_families(stdout: &str) -> Vec<String> {
    let mut fams = Vec::new();
    for line in stdout.lines() {
        for part in line.split(',') {
            let fam = part.trim();
            if !fam.is_empty() && !fams.iter().any(|f| f == fam) {
                fams.push(fam.to_string());
            }
        }
    }
    fams
}

pub fn has_cjk_sans_in_families(families: &[String]) -> bool {
    families.iter().any(|f| {
        let low = f.to_ascii_lowercase();
        !low.contains("serif")
            && ["sans", "hei", "gothic", "yahei", "pingfang"]
                .iter()
                .any(|k| low.contains(k))
    })
}

pub fn font_face_css(rel_path: &str, family: &str) -> String {
    let fmt = if rel_path.to_ascii_lowercase().ends_with(".woff2") {
        "woff2"
    } else {
        "opentype"
    };
    format!(
        "@font-face {{ font-family: '{family}'; src: url('{rel_path}') format('{fmt}'); font-weight: 400; font-style: normal; font-display: block; }}"
    )
}

pub fn declared_font_families(html: &str) -> Vec<String> {
    let mut fams: HashSet<String> = HashSet::new();
    for cap in face_family_re().captures_iter(html) {
        for fam in split_families(&cap[1]) {
            fams.insert(fam);
        }
    }
    let mut out: Vec<String> = fams.into_iter().collect();
    out.sort();
    out
}

pub fn undeclared_font_families(html: &str) -> Vec<String> {
    let declared: HashSet<String> = declared_font_families(html)
        .into_iter()
        .map(|f| f.to_ascii_lowercase())
        .collect();
    let faces: Vec<&str> = face_family_re()
        .find_iter(html)
        .map(|m| m.as_str())
        .collect();
    let bytes = html.as_bytes();
    let mut bad: Vec<String> = Vec::new();
    for cap in use_family_re().captures_iter(html) {
        let m0 = cap.get(0).unwrap();
        // Negative lookbehind (?<!-)
        if m0.start() > 0 && bytes[m0.start() - 1] == b'-' {
            continue;
        }
        let full = m0.as_str();
        if faces.iter().any(|f| f.contains(full)) {
            continue;
        }
        for fam in split_families(&cap[1]) {
            let low = fam.to_ascii_lowercase();
            if SAFE_FAMILIES.contains(&low.as_str()) || declared.contains(&low) {
                continue;
            }
            if low.starts_with("var(") || low.starts_with("--") {
                continue;
            }
            if !bad.contains(&fam) {
                bad.push(fam);
            }
        }
    }
    bad
}

pub fn has_cjk_text(html: &str) -> bool {
    visible_text(html)
        .iter()
        .any(|s| s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)))
}

pub fn self_supplied_cjk_families(html: &str) -> Vec<String> {
    declared_font_families(html)
        .into_iter()
        .filter(|f| !f.is_empty())
        .collect()
}

pub fn cjk_fallback_findings(html: &str) -> Vec<String> {
    if !has_cjk_text(html) {
        return Vec::new();
    }
    if !self_supplied_cjk_families(html).is_empty() {
        return Vec::new();
    }
    vec![format!(
        "this scene draws Chinese text but ships no font of its own, so the face is chosen by whatever the RENDER HOST happens to have (here: a serif). The glyphs do render — this is not a missing-glyph bug — but the composition has no say in its own typography and the same file renders differently on another host. Declare the staged CJK face with an @font-face and set it on your text: font-family: '{CJK_SANS_FAMILY}', Inter, sans-serif."
    )]
}
