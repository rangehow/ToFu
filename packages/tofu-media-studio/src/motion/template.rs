use crate::common::{html_escape, py_float_str, py_round, py_str_or_empty};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

pub const TEMPLATE_MARKER: &str = "data-tofu-composition=\"template-fallback\"";
pub const FONT_PX_STEPS: &[i64] = &[120, 96, 76, 60, 46];
pub const MIN_FONT_PX: i64 = 46;
pub const CAPTION_FONT_PX: i64 = 76;

const HEADLINE_WIDTH_SHARE: f64 = 0.84;
const HEADLINE_HEIGHT_SHARE: f64 = 0.62;
const LINE_HEIGHT: f64 = 1.4;

const GRADIENTS: &[&str] = &[
    "linear-gradient(160deg, #0b0f14 0%, #14243a 60%, #1d3a5f 100%)",
    "linear-gradient(160deg, #140b12 0%, #2a1430 60%, #3f1d4d 100%)",
    "linear-gradient(160deg, #0b1410 0%, #14301f 60%, #1d4d33 100%)",
    "linear-gradient(160deg, #14120b 0%, #302714 60%, #4d3d1d 100%)",
];

fn gsap_runtime_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:https?://[^"'<>\s]*gsap[^"'<>\s]*?\.js|assets/gsap-[0-9.]+\.min\.js)"#)
            .expect("valid regex")
    })
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("valid regex"))
}

pub fn is_template_composition(html: &str) -> bool {
    html.contains(TEMPLATE_MARKER)
}

pub fn normalise_for_compare(html: &str) -> String {
    let dropped = html.replace(TEMPLATE_MARKER, "");
    let norm_gsap = gsap_runtime_re().replace_all(&dropped, "__TOFU_GSAP_RUNTIME__");
    ws_re().replace_all(&norm_gsap, " ").trim().to_string()
}

pub fn on_screen_capacity(width: i64, height: i64, font_px: i64) -> i64 {
    let fp = font_px.max(1) as f64;
    let cols = (((width as f64) * HEADLINE_WIDTH_SHARE) / fp).floor() as i64;
    let lines = (((height as f64) * HEADLINE_HEIGHT_SHARE) / (fp * LINE_HEIGHT)).floor() as i64;
    (cols * lines).max(0)
}

pub fn fit_font_px(text: &str, width: i64, height: i64) -> i64 {
    let n = text.chars().count() as i64;
    for &px in FONT_PX_STEPS {
        if n <= on_screen_capacity(width, height, px) {
            return px;
        }
    }
    MIN_FONT_PX
}

pub fn scene_on_screen(scene: &Value) -> String {
    if !scene.is_object() {
        return String::new();
    }
    let caption = py_str_or_empty(scene.get("on_screen")).trim().to_string();
    if !caption.is_empty() {
        return caption;
    }
    py_str_or_empty(scene.get("text")).trim().to_string()
}

#[allow(clippy::too_many_arguments)]
pub fn render_scene_html(
    scene: &Value,
    width: i64,
    height: i64,
    duration: Option<f64>,
    scene_index: usize,
    total_scenes: usize,
    theme_colors: Option<&Value>,
) -> String {
    let caption = scene_on_screen(scene);
    let headline = if caption.is_empty() {
        "…".to_string()
    } else {
        html_escape(&caption, true)
    };
    let raw_dur = match duration {
        Some(d) if d > 0.0 => d,
        _ => {
            let end = scene.get("end").and_then(Value::as_f64).unwrap_or(0.0);
            let start = scene.get("start").and_then(Value::as_f64).unwrap_or(0.0);
            end - start
        }
    };
    let dur = py_round(raw_dur, 3).max(0.5);
    let sid_raw = py_str_or_empty(scene.get("id"));
    let scene_id = if sid_raw.is_empty() {
        format!("scene-{scene_index:03}")
    } else {
        sid_raw
    };
    let font_px = fit_font_px(&caption, width, height);
    let (background, ink, muted, accent) = if let Some(c) = theme_colors.and_then(Value::as_object)
    {
        (
            py_str_or_empty(c.get("bg")),
            py_str_or_empty(c.get("ink")),
            py_str_or_empty(c.get("muted")),
            py_str_or_empty(c.get("accent")),
        )
    } else {
        let gidx = (scene_index.saturating_sub(1)) % GRADIENTS.len();
        (
            GRADIENTS[gidx].to_string(),
            "#fff".to_string(),
            "rgba(255,255,255,.55)".to_string(),
            "rgba(255,255,255,.0)".to_string(),
        )
    };
    let max_width = ((width as f64) * HEADLINE_WIDTH_SHARE) as i64;
    let tag = html_escape(&format!("{scene_index:02} / {total_scenes:02}"), true);
    let dur_s = py_float_str(dur);
    let sid_esc = html_escape(&scene_id, true);

    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
  <head>\n\
    <meta charset=\"UTF-8\" />\n\
    <meta name=\"viewport\" content=\"width={width}, height={height}\" />\n\
    <title>{sid_esc}</title>\n\
    <script src=\"assets/gsap-3.14.2.min.js\"></script>\n\
    <style>\n\
      * {{ margin: 0; padding: 0; box-sizing: border-box; }}\n\
      html, body {{ margin: 0; width: {width}px; height: {height}px; overflow: hidden; background: #000; }}\n\
      /* Only fonts the renderer auto-resolves may be NAMED here: naming an\n\
         absent face (PingFang SC / Noto Sans CJK SC) does not get you that\n\
         face, it gets a silent fallback to whatever fontconfig has — on a\n\
         host whose only CJK face is a SERIF, this sans stack rendered serif.\n\
         CJK coverage therefore comes from fontconfig fallback. */\n\
      body {{ font-family: Inter, system-ui, sans-serif; }}\n\
      #root {{ position: relative; width: {width}px; height: {height}px; overflow: hidden; }}\n\
      .bgfill {{ position: absolute; inset: 0; background: {background}; }}\n\
      .clip {{ position: absolute; inset: 0; display: grid; place-items: center; }}\n\
      .headline {{\n\
        font-size: {font_px}px; font-weight: 800; color: {ink}; letter-spacing: -1px;\n\
        max-width: {max_width}px; text-align: center; line-height: 1.4;\n\
        text-shadow: 0 4px 32px rgba(0,0,0,.45);\n\
      }}\n\
      .tag {{\n\
        position: absolute; top: 48px; left: 56px;\n\
        font-size: 30px; font-weight: 600; color: {muted};\n\
        letter-spacing: 4px;\n\
      }}\n\
      .accentrule {{\n\
        position: absolute; top: 96px; left: 56px; width: 64px; height: 6px;\n\
        background: {accent};\n\
      }}\n\
    </style>\n\
  </head>\n\
  <body>\n\
    <div\n\
      id=\"root\"\n\
      data-composition-id=\"main\"\n\
      data-tofu-composition=\"template-fallback\"\n\
      data-start=\"0\"\n\
      data-duration=\"{dur_s}\"\n\
      data-width=\"{width}\"\n\
      data-height=\"{height}\"\n\
    >\n\
      <div class=\"bgfill\"></div>\n\
      <section id=\"card-1\" class=\"clip\" data-start=\"0\" data-duration=\"{dur_s}\" data-track-index=\"1\">\n\
        <div class=\"tag\" id=\"scenetag\">{tag}</div>\n\
        <div class=\"accentrule\"></div>\n\
        <h1 class=\"headline\" id=\"headline\">{headline}</h1>\n\
      </section>\n\
    </div>\n\
    <script>\n\
      window.__timelines = window.__timelines || {{}};\n\
      const tl = gsap.timeline({{ paused: true }});\n\
      tl.from('#headline', {{ y: 56, opacity: 0, duration: 0.7, ease: 'power3.out' }}, 0.15);\n\
      tl.from('#scenetag', {{ opacity: 0, duration: 0.5, ease: 'power2.out' }}, 0.1);\n\
      window.__timelines['main'] = tl;\n\
    </script>\n\
  </body>\n\
</html>\n"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn matches_template(
    html: &str,
    scene: &Value,
    width: i64,
    height: i64,
    duration: Option<f64>,
    scene_index: usize,
    total_scenes: usize,
    theme_colors: Option<&Value>,
) -> bool {
    if html.is_empty() {
        return false;
    }
    if is_template_composition(html) {
        return true;
    }
    let rebuilt = render_scene_html(
        scene,
        width,
        height,
        duration,
        scene_index,
        total_scenes,
        theme_colors,
    );
    normalise_for_compare(html) == normalise_for_compare(&rebuilt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_scene_html_escapes_headline_and_matches_template_across_gsap_url_variants() {
        let scene =
            json!({"id": "s\"1", "start": 0.0, "end": 4.0, "on_screen": "Gain <50%> & \"fast\""});
        let html = render_scene_html(&scene, 1080, 1440, None, 1, 3, None);
        assert!(is_template_composition(&html));
        assert!(
            html.contains("Gain &lt;50%&gt; &amp; &quot;fast&quot;"),
            "{html}"
        );
        assert!(super::super::gates::check_composition_html(&html).is_empty());

        // Even with marker stripped and CDN gsap URL swapped in, matches_template recognizes it.
        let disguised = html.replace(TEMPLATE_MARKER, "").replace(
            "assets/gsap-3.14.2.min.js",
            "https://cdn.example.com/gsap.min.js",
        );
        assert!(matches_template(
            &disguised, &scene, 1080, 1440, None, 1, 3, None
        ));
        assert!(!matches_template(
            "<div>custom authored</div>",
            &scene,
            1080,
            1440,
            None,
            1,
            3,
            None
        ));
    }
}
