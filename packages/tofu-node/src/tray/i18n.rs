//! Bilingual tray UI strings (embedded from `contracts/desktop_ui_strings_v1.json`)
//! and locale detection delegated to `tofu-desktop-shell`.

include!(concat!(env!("OUT_DIR"), "/tray_strings.rs"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
}

/// Missing key -> the key; missing translation -> English.
pub fn t(key: &str, lang: Lang) -> String {
    match STRINGS.iter().find(|(k, _, _)| *k == key) {
        None => key.to_string(),
        Some((_, en, zh)) => match lang {
            Lang::Zh if !zh.is_empty() => zh.to_string(),
            _ => en.to_string(),
        },
    }
}

pub(super) fn fill(key: &str, lang: Lang, fields: &[(&str, &str)]) -> String {
    let mut text = t(key, lang);
    for (name, value) in fields {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

#[cfg(test)]
pub(super) fn lang_of(value: &str) -> Option<Lang> {
    tofu_desktop_shell::lang_of(value).map(|lang| match lang {
        tofu_desktop_shell::DesktopLang::Zh => Lang::Zh,
        tofu_desktop_shell::DesktopLang::En => Lang::En,
    })
}

/// Detect the active tray UI language (`TOFU_LANG` -> OS locale -> POSIX -> EN).
pub fn detect_lang() -> Lang {
    match tofu_desktop_shell::detect_lang() {
        tofu_desktop_shell::DesktopLang::Zh => Lang::Zh,
        tofu_desktop_shell::DesktopLang::En => Lang::En,
    }
}

fn reason_text(token: &str, lang: Lang) -> String {
    if let Some(code) = token.strip_prefix("http_") {
        return fill("desktop.reason.http", lang, &[("code", code)]);
    }
    let key = match token {
        "unreachable" => "desktop.reason.unreachable",
        "timeout" => "desktop.reason.timeout",
        "error" => "desktop.reason.error",
        "not_tofu" => "desktop.reason.notTofu",
        "bad_response" => "desktop.reason.badResponse",
        other => return other.to_string(),
    };
    t(key, lang)
}

/// Human-readable bilingual error string for a coded join refusal.
pub fn join_error_text(code: &str, lang: Lang) -> String {
    let key = match code {
        "not_a_pairing_link" | "bad_secret" | "too_many_parts" => "desktop.join.errNotALink",
        "missing_parts" => "desktop.join.errMissingParts",
        "bad_url" => "desktop.join.errBadUrl",
        "invalid_code" => "desktop.join.errInvalidCode",
        "rate_limited" => "desktop.join.errRateLimited",
        "browser_unavailable" => "desktop.join.errBrowserUnavailable",
        "" => return String::new(),
        other => {
            return fill(
                "desktop.join.errUnreachable",
                lang,
                &[("reason", &reason_text(other, lang))],
            )
        }
    };
    t(key, lang)
}
