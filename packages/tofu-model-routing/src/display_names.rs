//! Model display-name policy, ported from `lib/model_routing/display_names.py`.
//!
//! A Model's `display_name` is presentation, never identity: the wire id stays
//! exactly as the provider spells it. The native path accepts ASCII catalog
//! text; the Python owner keeps handling non-ASCII input and price-card data.

const BRAND_CASING: [(&str, &str); 19] = [
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("deepseek", "DeepSeek"),
    ("gemini", "Gemini"),
    ("glm", "GLM"),
    ("gpt", "GPT"),
    ("grok", "Grok"),
    ("hunyuan", "Hunyuan"),
    ("kimi", "Kimi"),
    ("longcat", "LongCat"),
    ("lyria", "Lyria"),
    ("minimax", "MiniMax"),
    ("mimo", "MiMo"),
    ("mistral", "Mistral"),
    ("muse", "Muse"),
    ("openai", "OpenAI"),
    ("qwen", "Qwen"),
    ("tts", "TTS"),
    ("veo", "Veo"),
];

const SPLIT_BRAND_VERSION_MIN: usize = 3;

fn brand_casing(word: &str) -> Option<&'static str> {
    let lower = word.to_ascii_lowercase();
    BRAND_CASING
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, casing)| *casing)
}

fn is_separator(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}' | '_' | '/' | '-'
    )
}

fn is_spelling_separator(c: char) -> bool {
    is_separator(c) || c == '.'
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(word.len());
    out.push(first.to_ascii_uppercase());
    out.push_str(chars.as_str());
    out
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn version_body(token: &str) -> Option<&str> {
    let body = token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))?;
    if body.is_empty() {
        return None;
    }
    for part in body.split('.') {
        if !digits(part) {
            return None;
        }
    }
    Some(body)
}

fn alpha_with_version(token: &str) -> Option<(&str, &str)> {
    let mut split = 0;
    for (index, c) in token.char_indices() {
        if c.is_ascii_alphabetic() {
            split = index + c.len_utf8();
        } else {
            break;
        }
    }
    if split == 0 || split == token.len() {
        return None;
    }
    let rest = &token[split..];
    rest.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_digit())
        .then(|| (&token[..split], rest))
}

fn canonical_token(token: &str) -> String {
    if let Some(body) = version_body(token) {
        return format!("V{body}");
    }
    if digits(token) {
        return token.to_owned();
    }
    if let Some((word, rest)) = alpha_with_version(token) {
        if let Some(casing) = brand_casing(word) {
            if word.len() >= SPLIT_BRAND_VERSION_MIN
                && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
            {
                return format!("{casing} {rest}");
            }
            return format!("{casing}{rest}");
        }
        return format!("{}{rest}", capitalize(word));
    }
    match brand_casing(token) {
        Some(casing) => casing.to_owned(),
        None => capitalize(token),
    }
}

fn join_trailing_version(tokens: Vec<String>) -> Vec<String> {
    let mut split = tokens.len();
    while split > 0 {
        let token = &tokens[split - 1];
        if !digits(token) || token.len() > 3 {
            break;
        }
        split -= 1;
    }
    let parts = &tokens[split..];
    if parts.len() < 2 || split == 0 {
        return tokens;
    }
    let mut joined = tokens[..split].to_vec();
    joined.push(parts.join("."));
    joined
}

pub fn canonical_display_name(value: &str) -> String {
    let mut spaced = String::with_capacity(value.len());
    let mut pending_space = false;
    for c in value.trim().chars() {
        if is_separator(c) {
            pending_space = true;
        } else {
            if pending_space && !spaced.is_empty() {
                spaced.push(' ');
            }
            pending_space = false;
            spaced.push(c);
        }
    }
    let tokens = spaced
        .split_whitespace()
        .map(canonical_token)
        .collect::<Vec<_>>();
    join_trailing_version(tokens).join(" ")
}

pub fn spelling_key(value: &str) -> String {
    value
        .chars()
        .filter(|c| !is_spelling_separator(*c))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

pub fn is_placeholder(name: &str, model_id: &str) -> bool {
    name.trim().is_empty() || spelling_key(name) == spelling_key(model_id)
}

pub fn resolve_display_name(model_id: &str, declared: Option<&str>, price: Option<&str>) -> String {
    if let Some(declared) = declared {
        if !is_placeholder(declared, model_id) {
            return canonical_display_name(declared);
        }
    }
    if let Some(price) = price {
        if spelling_key(price) == spelling_key(model_id) {
            return canonical_display_name(price);
        }
    }
    canonical_display_name(model_id)
}

pub fn is_derived_display_name(name: &str, model_id: &str, price: Option<&str>) -> bool {
    if is_placeholder(name, model_id) {
        return true;
    }
    price.is_some_and(|price| spelling_key(name) == spelling_key(price))
}

pub fn display_name_issues(name: &str, model_id: &str) -> Vec<String> {
    if name.trim().is_empty() {
        return vec!["display_name.empty".to_owned()];
    }
    let mut issues = Vec::new();
    if name == model_id {
        issues.push("display_name.is_bare_wire_id".to_owned());
    }
    if name.contains('-') || name.contains('_') {
        issues.push("display_name.separator".to_owned());
    }
    if canonical_display_name(name) != name {
        issues.push("display_name.not_canonical".to_owned());
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_ids_normalize_mechanically() {
        for (wire, expected) in [
            ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
            ("gemini-4-carbon", "Gemini 4 Carbon"),
            ("GLM-5.3-Flash", "GLM 5.3 Flash"),
            ("qwen3.7-plus", "Qwen 3.7 Plus"),
            ("MiniMax-M2.5-highspeed", "MiniMax M2.5 Highspeed"),
            ("claude-fable-5-1", "Claude Fable 5.1"),
            ("deepseek-v4.1-flash-1017", "DeepSeek V4.1 Flash 1017"),
            ("Hy4 preview", "Hy4 Preview"),
        ] {
            assert_eq!(canonical_display_name(wire), expected, "{wire}");
            assert_eq!(canonical_display_name(expected), expected, "{expected}");
        }
    }

    #[test]
    fn placeholders_and_owner_edits_are_distinguished() {
        assert!(is_derived_display_name(
            "gemini-4-carbon",
            "gemini-4-carbon",
            None
        ));
        assert!(is_derived_display_name("GLM-5.3", "glm-5.3", None));
        assert!(is_derived_display_name(
            "GPT-5.6 Luna",
            "gpt-5.6-luna",
            Some("GPT 5.6 Luna")
        ));
        assert!(!is_derived_display_name(
            "My House Model",
            "gemini-4-carbon",
            None
        ));
    }

    #[test]
    fn declared_names_win_and_price_aliases_do_not_rename() {
        assert_eq!(
            resolve_display_name("mistral-large-4-0", Some("Mistral Large 4"), None),
            "Mistral Large 4"
        );
        assert_eq!(
            resolve_display_name("gpt-5.6-luna", Some("GPT-5.6 Luna"), None),
            "GPT 5.6 Luna"
        );
        assert_eq!(
            resolve_display_name("deepseek-flash", None, Some("DeepSeek V4 Flash")),
            "DeepSeek Flash"
        );
    }

    #[test]
    fn issues_report_empty_bare_separator_and_noncanonical_names() {
        assert_eq!(
            display_name_issues("", "wire"),
            vec!["display_name.empty".to_owned()]
        );
        assert_eq!(
            display_name_issues("wire", "wire"),
            vec![
                "display_name.is_bare_wire_id".to_owned(),
                "display_name.not_canonical".to_owned()
            ]
        );
        assert!(display_name_issues("GLM-5.3-Flash", "wire")
            .contains(&"display_name.separator".to_owned()));
        assert!(display_name_issues("deepseek v3.2", "wire")
            .contains(&"display_name.not_canonical".to_owned()));
        assert!(display_name_issues("DeepSeek V4.1 Flash", "wire").is_empty());
    }
}
