//! Download target resolution script generator, client selection, and error classification
//! (`lib/browser/download_target.py`).

use serde_json::{json, Value};

use crate::error::BrowserError;
use crate::media::MEDIA_ELEMENT_JS;
use crate::url_util::{char_len, is_valid_positive_owner, val_to_str, PyUrlSplit};

pub fn link_reader_script(selector: &str, exact: bool) -> String {
    let selector_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_owned());
    let ambiguity = if exact {
        "\n      if (roots.length > 1) return {error: 'selector_ambiguous', count: roots.length};"
    } else {
        ""
    };
    format!(
        r#"(() => {{{MEDIA_ELEMENT_JS}
      const roots = document.querySelectorAll({selector_json});
      if (!roots.length) return {{error: 'element_not_found'}};{ambiguity}
      const root = roots[0];
      const fromMedia = (media) => {{
        const resource = displayedResource(media);
        return resource.source === 'http'
          ? {{url: resource.url, tag: media.localName, media: true}}
          : {{error: 'media_not_addressable', source: resource.source}};
      }};
      const mediaRoot = (element) => {{
        if (mediaKind(element)) return element;
        if (element.localName === 'picture') return element.querySelector('img');
        if (element.localName !== 'source') return null;
        if (reflectedSrc(element)) return element;
        const parent = element.parentElement;
        if (!parent) return null;
        return parent.localName === 'picture' ? parent.querySelector('img')
          : mediaKind(parent) ? parent : null;
      }};
      const media = mediaRoot(root);
      if (media) return fromMedia(media);
      const link = root.matches('a[href], area[href]')
        ? root
        : (root.closest('a[href], area[href]') || root.querySelector('a[href], area[href]'));
      const candidates = [
        link && link.href,
        root.getAttribute('data-download-url'),
        root.getAttribute('data-href'),
        root.getAttribute('data-url')
      ].filter(Boolean);
      if (!candidates.length) {{
        // An action control is never a media container: its icon is not a file.
        if (root.matches('button, [role="button"]')) return {{error: 'no_download_url'}};
        const listed = Array.from(root.querySelectorAll('img, video, audio'))
          .filter((element) => listedMedia(element));
        if (listed.length === 1) return fromMedia(listed[0]);
        if (listed.length > 1) return {{error: 'media_ambiguous', count: listed.length}};
        return {{error: 'no_download_url'}};
      }}
      try {{
        const resolved = new URL(candidates[0], document.baseURI);
        if (!['http:', 'https:'].includes(resolved.protocol))
          return {{error: 'unsupported_scheme'}};
        return {{
          url: resolved.href,
          tag: root.tagName.toLowerCase(),
          text: (root.innerText || root.textContent || '').trim().slice(0, 120)
        }};
      }} catch (_error) {{
        return {{error: 'invalid_download_url'}};
      }}
    }})()"#
    )
}

pub fn select_owned_client(
    clients: &[Value],
    requested_client_id: &str,
) -> Result<String, BrowserError> {
    let req = requested_client_id.trim();
    if !req.is_empty() {
        let found = clients
            .iter()
            .any(|row| val_to_str(row.get("client_id")) == req);
        if !found {
            return Err(BrowserError::download_target(
                "browser_download_client_unavailable",
                "The selected browser is not connected for this user.",
                true,
                "Reconnect that browser or choose a connected browser, then retry.",
            ));
        }
        return Ok(req.to_owned());
    }
    if clients.is_empty() {
        return Err(BrowserError::download_target(
            "browser_download_browser_offline",
            "No browser extension is connected for this user.",
            true,
            "Connect the browser extension, keep the download page open, and retry.",
        ));
    }
    let compatible: Vec<&Value> = clients
        .iter()
        .filter(|row| {
            row.get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("file_export")))
        })
        .collect();
    let pool: Vec<&Value> = if !compatible.is_empty() {
        compatible
    } else {
        clients.iter().collect()
    };
    let best = pool
        .into_iter()
        .max_by(|a, b| {
            let la = a.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
            let lb = b.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
            la.total_cmp(&lb)
        })
        .unwrap();
    Ok(val_to_str(best.get("client_id")))
}

pub fn validate_target_inputs(
    owner_user_id: &str,
    text: &str,
    selector: &str,
) -> Result<Value, BrowserError> {
    let owner = owner_user_id.trim();
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::download_target(
            "browser_download_invalid_owner",
            "An authenticated owner is required for browser download resolution.",
            false,
            "Retry from an authenticated conversation.",
        ));
    }
    let chosen_selector = selector.trim();
    let query = text.trim();
    if char_len(chosen_selector) > 2048 || char_len(query) > 500 {
        return Err(BrowserError::download_target(
            "browser_download_target_too_long",
            "The browser element target exceeds its bounded input size.",
            false,
            "Use a shorter visible text label or CSS selector.",
        ));
    }
    if chosen_selector.is_empty() && query.is_empty() {
        return Err(BrowserError::download_target(
            "browser_download_target_missing",
            "Pass url, text, or selector to identify the remote file.",
            true,
            "Use browser_read_page(mode=\"elements\") to identify the link.",
        ));
    }
    Ok(json!({
        "owner": owner,
        "selector": chosen_selector,
        "exact_selector": !chosen_selector.is_empty(),
        "query": query,
    }))
}

pub fn check_resolved_element_for_download(
    element: &Value,
    query: &str,
) -> Result<String, BrowserError> {
    let tag = val_to_str(element.get("tag")).trim().to_ascii_lowercase();
    let role = val_to_str(element.get("role")).trim().to_ascii_lowercase();
    let has_href = !val_to_str(element.get("href")).is_empty();
    if tag == "button" || (role == "button" && !has_href) {
        let lbl_t = val_to_str(element.get("text"));
        let lbl_a = val_to_str(element.get("ariaLabel"));
        let label = if !lbl_t.trim().is_empty() {
            lbl_t.trim().to_owned()
        } else if !lbl_a.trim().is_empty() {
            lbl_a.trim().to_owned()
        } else {
            query.trim().to_owned()
        };
        let label_repr = format!("{label:?}").replace('"', "'");
        return Err(BrowserError::download_target(
            "browser_download_target_is_action",
            format!("{label_repr} is an action button, not a file download link — it opens a dialog or triggers an in-page action and has no HTTP(S) URL to stage."),
            false,
            format!("Call browser_click with text={label_repr} to perform the action. browser_download_url_to_server only stages <a href> / data-download-url file links and <img>/<video>/<audio> media."),
        ));
    }
    Ok(val_to_str(element.get("selector")))
}

pub fn classify_link_reader_result(
    result: &Value,
    error: Option<&str>,
) -> Result<String, BrowserError> {
    if let Some(err) = error {
        if !err.is_empty() {
            return Err(BrowserError::download_target(
                "browser_download_target_read_failed",
                format!("The browser could not read the download element: {err}"),
                true,
                "Refresh the page, then retry the same text or selector.",
            ));
        }
    }
    if let Some(m) = result.as_object() {
        let err_code = m.get("error").and_then(Value::as_str).unwrap_or("");
        if err_code == "media_not_addressable" {
            let src = m.get("source").and_then(Value::as_str).unwrap_or("none");
            let source = if matches!(src, "blob" | "data" | "stream") {
                src
            } else {
                "none"
            };
            return Err(BrowserError::download_target(
                "browser_download_media_not_addressable",
                format!("The selected media element has no fetchable HTTP(S) URL (source: {source})."),
                false,
                "blob:, data: and MediaStream/MediaSource (stream-only) media, or media without a loaded source, cannot be staged by URL. Use browser_screenshot to capture a visual frame instead.",
            ));
        }
        if err_code == "selector_ambiguous" {
            let count = match m.get("count") {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "several".to_owned()),
                _ => "several".to_owned(),
            };
            return Err(BrowserError::download_target(
                "browser_download_target_ambiguous",
                format!("The selector now matches {count} elements; exactly one is required."),
                true,
                "The page changed or the selector is too broad. Call browser_read_page(mode=\"media\") again and use the url or selector it shows now, or pass a narrower selector that matches one element.",
            ));
        }
        if err_code == "media_ambiguous" {
            let count = match m.get("count") {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "several".to_owned()),
                _ => "several".to_owned(),
            };
            return Err(BrowserError::download_target(
                "browser_download_target_ambiguous",
                format!("The selected container holds {count} listed media elements and no link; one media element is required."),
                true,
                "Call browser_read_page(mode=\"media\") and stage exactly one listed item by the url or selector it shows.",
            ));
        }
        if !err_code.is_empty()
            || m.get("__error")
                .is_some_and(|v| !v.is_null() && v != &json!(false))
        {
            let reason = if !err_code.is_empty() {
                err_code.to_owned()
            } else {
                let msg = val_to_str(m.get("message"));
                if msg.is_empty() {
                    "no_download_url".to_owned()
                } else {
                    msg
                }
            };
            return Err(BrowserError::download_target(
                "browser_download_link_unavailable",
                format!("The selected element does not expose a safe HTTP(S) download link ({reason})."),
                false,
                "This element is an action button, not a file link. To open the dialog or trigger the action, call browser_click with the same text/selector. Only use this download tool for an <a href> or data-download-url element that points at a file, or an <img>/<video>/<audio> element. Form submissions and click-triggered downloads are not guessed.",
            ));
        }
        let target_url = val_to_str(m.get("url")).trim().to_owned();
        if let Ok(parsed) = PyUrlSplit::parse(&target_url) {
            if matches!(parsed.scheme.as_str(), "http" | "https") && parsed.hostname().is_some() {
                return Ok(target_url);
            }
        }
        return Err(BrowserError::download_target(
            "browser_download_link_invalid",
            "The selected element resolved to an invalid remote URL.",
            false,
            "Choose a link whose destination is an HTTP(S) file.",
        ));
    }
    Err(BrowserError::download_target(
        "browser_download_link_unavailable",
        "The selected element does not expose a safe HTTP(S) download link (invalid_result).",
        false,
        "This element is an action button, not a file link. To open the dialog or trigger the action, call browser_click with the same text/selector. Only use this download tool for an <a href> or data-download-url element that points at a file, or an <img>/<video>/<audio> element. Form submissions and click-triggered downloads are not guessed.",
    ))
}

pub fn download_stage_error(
    stage: &str,
    query: &str,
    note: &str,
    candidates: &[String],
) -> BrowserError {
    match stage {
        "tab_unavailable" => BrowserError::download_target(
            "browser_download_tab_unavailable",
            "No browser tab is available for the download element.",
            true,
            "Open the download page or pass a tab_id from browser_list_tabs.",
        ),
        "access_denied" => BrowserError::download_target(
            "browser_download_access_denied",
            "Browser read access is denied for the download page.",
            false,
            "Grant read access for that site or provide an allowed direct URL.",
        ),
        _ => {
            let detail = candidates
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let q_repr = format!("{query:?}").replace('"', "'");
            let mut message = format!("Could not resolve download text {q_repr}: {note}.");
            if !detail.is_empty() {
                message.push_str(&format!(" Closest elements:\n{detail}"));
            }
            BrowserError::download_target(
                "browser_download_target_ambiguous",
                message,
                true,
                "If this target is an action button that opens a dialog or submits a form, stop using this tool and call browser_click with the same text instead — buttons expose no download link. Only retry here (with a more specific text or an exact selector) when the element is a real <a href> / data-download-url link to a file.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_download_stage_error() {
        let e = download_stage_error("target_ambiguous", "Download", "ambiguous", &["a".into()]);
        assert_eq!(e.error_type, "BrowserDownloadTargetError");
        assert!(e.message.contains("Closest elements:\na"));
    }
}
