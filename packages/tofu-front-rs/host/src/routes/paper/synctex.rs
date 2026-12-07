//! Pure-Rust SyncTeX parser, PDF MediaBox/geometry parser, and LaTeX layout section scanner.

use super::*;

// ── Retained Paper Build SyncTeX + Layout (zero external crates) ─────

const TEX_PT_TO_BP: f64 = 72.0 / 72.27;
const ONE_INCH_PT: f64 = 72.27;
const SP_TO_BP: f64 = (72.0 / 72.27) / 65536.0;
const BODY_BOTTOM_EPS_BP: f64 = 3.0;
pub(super) const MAX_SYNCTEX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
struct SyncTexBox {
    page: i64,
    v: f64,
    h: f64,
    width: f64,
    height: f64,
}

pub(super) struct ParsedSyncTex {
    inputs: HashMap<i64, String>,
    by_line: HashMap<(i64, i64), SyncTexBox>,
    hbox_last_by_line: HashMap<(i64, i64), SyncTexBox>,
    lines_by_tag: HashMap<i64, Vec<i64>>,
    page_bottoms: HashMap<i64, f64>,
    page_box_vs: HashMap<i64, Vec<f64>>,
    pub(super) max_page: i64,
}

fn parse_synctex_box_line(line: &str) -> Option<(i64, i64, i64, i64, i64, i64, i64)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'(' | b'[' | b'h' | b'v') {
        return None;
    }
    let rest = &line[1..];
    let (head, rest2) = rest.split_once(':')?;
    let (tag_s, ln_s) = head.split_once(',')?;
    let (hv_part, whd_part) = rest2.split_once(':')?;
    let (h_s, v_s) = hv_part.split_once(',')?;
    let mut whd_iter = whd_part.split(',');
    let w_s = whd_iter.next()?;
    let ht_s = whd_iter.next()?;
    let d_tail = whd_iter.next()?;
    let d_end = d_tail
        .bytes()
        .enumerate()
        .take_while(|&(i, b)| (i == 0 && b == b'-') || b.is_ascii_digit())
        .last()
        .map(|(i, _)| i + 1)?;
    let d_s = &d_tail[..d_end];
    Some((
        tag_s.parse().ok()?,
        ln_s.parse().ok()?,
        h_s.parse().ok()?,
        v_s.parse().ok()?,
        w_s.parse().ok()?,
        ht_s.parse().ok()?,
        d_s.parse().ok()?,
    ))
}

pub(super) fn parse_synctex_raw(raw: &str) -> ParsedSyncTex {
    let mut inputs: HashMap<i64, String> = HashMap::new();
    let mut by_line: HashMap<(i64, i64), SyncTexBox> = HashMap::new();
    let mut hbox_last_by_line: HashMap<(i64, i64), SyncTexBox> = HashMap::new();
    let mut lines_by_tag: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut page_bottoms: HashMap<i64, f64> = HashMap::new();
    let mut page_box_vs: HashMap<i64, Vec<f64>> = HashMap::new();
    let mut page: Option<i64> = None;
    let mut max_page: i64 = 0;

    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let Some(first) = line.as_bytes().first().copied() else {
            continue;
        };
        match first {
            b'I' => {
                if let Some(rest) = line.strip_prefix("Input:") {
                    if let Some((tag_s, label)) = rest.split_once(':') {
                        if let Ok(tag) = tag_s.parse::<i64>() {
                            inputs.insert(tag, label.trim().to_owned());
                        }
                    }
                }
                continue;
            }
            b'{' => {
                let num = line[1..].trim();
                if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(p) = num.parse::<i64>() {
                        page = Some(p);
                        if p > max_page {
                            max_page = p;
                        }
                    }
                }
                continue;
            }
            b'}' => {
                page = None;
                continue;
            }
            _ => {}
        }
        let Some(cur_page) = page else {
            continue;
        };
        let Some((tag, ln, h_sp, v_sp, w_sp, ht_sp, d_sp)) = parse_synctex_box_line(line) else {
            continue;
        };
        let v_bp = ((v_sp + d_sp) as f64) * SP_TO_BP;
        let rec = SyncTexBox {
            page: cur_page,
            v: v_bp,
            h: (h_sp as f64) * SP_TO_BP,
            width: (w_sp as f64) * SP_TO_BP,
            height: ((ht_sp + d_sp) as f64) * SP_TO_BP,
        };
        let key = (tag, ln);
        if let std::collections::hash_map::Entry::Vacant(e) = by_line.entry(key) {
            e.insert(rec.clone());
            lines_by_tag.entry(tag).or_default().push(ln);
        }
        if first == b'(' || first == b'h' {
            hbox_last_by_line.insert(key, rec);
        }
        if first != b'[' {
            let entry = page_bottoms.entry(cur_page).or_insert(f64::NEG_INFINITY);
            if v_bp > *entry {
                *entry = v_bp;
            }
            page_box_vs.entry(cur_page).or_default().push(v_bp);
        }
    }
    for lines in lines_by_tag.values_mut() {
        lines.sort_unstable();
    }
    ParsedSyncTex {
        inputs,
        by_line,
        hbox_last_by_line,
        lines_by_tag,
        page_bottoms,
        page_box_vs,
        max_page,
    }
}

impl ParsedSyncTex {
    fn box_for_line(&self, tag: i64, line: i64) -> Option<&SyncTexBox> {
        self.hbox_last_by_line
            .get(&(tag, line))
            .or_else(|| self.by_line.get(&(tag, line)))
    }

    pub(super) fn body_bottom_on_page(&self, page: i64, text_bottom: Option<f64>) -> Option<f64> {
        let vs = self.page_box_vs.get(&page)?;
        if vs.is_empty() {
            return self.page_bottoms.get(&page).copied();
        }
        match text_bottom {
            None => vs.iter().copied().reduce(f64::max),
            Some(tb) => vs
                .iter()
                .copied()
                .filter(|&v| v <= tb + BODY_BOTTOM_EPS_BP)
                .reduce(f64::max),
        }
    }

    pub(super) fn tags_for_label(&self, label: &str) -> Vec<i64> {
        let norm = |s: &str| -> String {
            s.replace("/./", "/")
                .trim_start_matches(['.', '/'])
                .to_owned()
        };
        let target = norm(label);
        let mut tags: Vec<i64> = self
            .inputs
            .iter()
            .filter_map(|(&t, p)| (norm(p) == target).then_some(t))
            .collect();
        if tags.is_empty() {
            let base = target.rsplit('/').next().unwrap_or(&target);
            tags = self
                .inputs
                .iter()
                .filter_map(|(&t, p)| {
                    let np = norm(p);
                    (np.rsplit('/').next().unwrap_or(&np) == base).then_some(t)
                })
                .collect();
        }
        tags.sort_unstable();
        tags
    }

    pub(super) fn page_for_line(&self, tags: &[i64], line: i64) -> Option<i64> {
        for &t in tags {
            if let Some(rec) = self.box_for_line(t, line) {
                return Some(rec.page);
            }
        }
        for &t in tags {
            let Some(boxed) = self.lines_by_tag.get(&t) else {
                continue;
            };
            if boxed.is_empty() {
                continue;
            }
            let i = boxed.partition_point(|&x| x < line);
            let mut cands = Vec::with_capacity(2);
            if i < boxed.len() {
                cands.push(boxed[i]);
            }
            if i > 0 {
                cands.push(boxed[i - 1]);
            }
            if let Some(&best) = cands.iter().min_by_key(|&&ln| ((ln - line).abs(), -ln)) {
                if let Some(b) = self.box_for_line(t, best) {
                    return Some(b.page);
                }
            }
        }
        None
    }
}

fn normpath_posix_synctex(label: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let is_abs = label.starts_with('/');
    for seg in label.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && *parts.last().unwrap() != ".." {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        if is_abs {
            "/".to_owned()
        } else {
            ".".to_owned()
        }
    } else if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

pub(super) fn synctex_locate_json(raw: &str, build_id: &str, file: &str, line: i64) -> Value {
    let parsed = parse_synctex_raw(raw);
    let mut best: Option<((i64, i64, i64), &SyncTexBox)> = None;
    for (&tag, label) in &parsed.inputs {
        if normpath_posix_synctex(label).replace('\\', "/") != file {
            continue;
        }
        if let Some(lines) = parsed.lines_by_tag.get(&tag) {
            for &source_line in lines {
                if let Some(b) = parsed.box_for_line(tag, source_line) {
                    let key = ((source_line - line).abs(), -source_line, tag);
                    if best.is_none() || key < best.unwrap().0 {
                        best = Some((key, b));
                    }
                }
            }
        }
    }
    if let Some((_, b)) = best {
        json!({
            "build_id": build_id,
            "file": file,
            "line": line,
            "page": b.page,
            "rects": [{
                "page": b.page,
                "h": b.h.max(0.0),
                "v": (b.v - b.height).max(0.0),
                "width": b.width.max(0.0),
                "height": b.height.max(0.0),
            }],
        })
    } else {
        json!({
            "build_id": build_id,
            "file": file,
            "line": line,
            "page": Value::Null,
            "rects": [],
        })
    }
}

pub(super) fn synctex_inverse_json(raw: &str, build_id: &str, page: i64, h: f64, v: f64) -> Value {
    let parsed = parse_synctex_raw(raw);
    let mut best: Option<((f64, f64, i64), String, i64)> = None;
    for (&(tag, source_line), b) in &parsed.by_line {
        if b.page != page {
            continue;
        }
        let label = parsed.inputs.get(&tag).map(String::as_str).unwrap_or("");
        if label.is_empty() || label.starts_with("@toolchain/") {
            continue;
        }
        let top = b.v - b.height;
        let bottom = b.v;
        let left = b.h;
        let right = b.h + b.width;
        let dy = if top <= v && v <= bottom {
            0.0
        } else {
            (v - top).abs().min((v - bottom).abs())
        };
        let dx = if left <= h && h <= right {
            0.0
        } else {
            (h - left).abs().min((h - right).abs())
        };
        let better = match &best {
            None => true,
            Some(((bdy, bdx, bln), _, _)) => {
                (dy < *bdy)
                    || ((dy - *bdy).abs() == 0.0 && dx < *bdx)
                    || ((dy - *bdy).abs() == 0.0 && (dx - *bdx).abs() == 0.0 && source_line < *bln)
            }
        };
        if better {
            best = Some(((dy, dx, source_line), label.to_owned(), source_line));
        }
    }
    if let Some((_, label, ln)) = best {
        json!({
            "build_id": build_id,
            "page": page,
            "file": label.chars().take(1024).collect::<String>(),
            "line": ln,
        })
    } else {
        json!({
            "build_id": build_id,
            "page": page,
            "file": "",
            "line": Value::Null,
        })
    }
}

pub(super) fn strip_tex_comments_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut cut = bytes.len();
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'%' {
                cut = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
    }
    out
}

pub(super) fn scan_build_layout_sections(stripped: &str) -> Vec<(i64, &'static str, String)> {
    const LEVELS: &[&str] = &[
        "subsubsection",
        "subsection",
        "section",
        "paragraph",
        "chapter",
        "part",
    ];
    let bytes = stripped.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line_no: i64 = 1;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            line_no += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            let mut matched_level: Option<&'static str> = None;
            for &lvl in LEVELS {
                if stripped[i + 1..].starts_with(lvl) {
                    let after = i + 1 + lvl.len();
                    if !bytes.get(after).is_some_and(|b| b.is_ascii_alphabetic()) {
                        matched_level = Some(lvl);
                        break;
                    }
                }
            }
            if let Some(level) = matched_level {
                let mut j = i + 1 + level.len();
                if bytes.get(j) == Some(&b'*') {
                    j += 1;
                }
                while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'[') {
                    let start_opt = j + 1;
                    if let Some(rel_close) = stripped[start_opt..].find(']') {
                        if rel_close <= 300 {
                            j = start_opt + rel_close + 1;
                            while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
                                j += 1;
                            }
                        }
                    }
                }
                if bytes.get(j) == Some(&b'{') {
                    let body_start = j + 1;
                    let mut k = body_start;
                    let mut valid = false;
                    while k < bytes.len() && k - body_start <= 300 {
                        if bytes[k] == b'{' {
                            break;
                        }
                        if bytes[k] == b'}' {
                            valid = k > body_start;
                            break;
                        }
                        k += 1;
                    }
                    if valid {
                        let title: String =
                            stripped[body_start..k].trim().chars().take(160).collect();
                        out.push((line_no, level, title));
                    }
                }
            }
        }
        i += 1;
    }
    out
}

pub(super) fn parse_pdf_mediabox_height(pdf_bytes: &[u8]) -> Option<f64> {
    let needle = b"/MediaBox";
    let mut pos = 0usize;
    while pos + needle.len() < pdf_bytes.len() {
        let Some(rel) = pdf_bytes[pos..]
            .windows(needle.len())
            .position(|w| w == needle)
        else {
            break;
        };
        let mut i = pos + rel + needle.len();
        while i < pdf_bytes.len() && pdf_bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if pdf_bytes.get(i) == Some(&b'[') {
            i += 1;
            let start = i;
            while i < pdf_bytes.len() && pdf_bytes[i] != b']' && i - start < 128 {
                i += 1;
            }
            if pdf_bytes.get(i) == Some(&b']') {
                if let Ok(inner) = std::str::from_utf8(&pdf_bytes[start..i]) {
                    let nums: Vec<f64> = inner
                        .split_whitespace()
                        .filter_map(|t| t.parse::<f64>().ok())
                        .collect();
                    if nums.len() == 4 {
                        let h = (nums[3] - nums[1]).abs();
                        if h > 0.0 {
                            return Some(h);
                        }
                    }
                }
            }
        }
        pos += rel + needle.len();
    }
    None
}

pub(super) fn parse_geometry_text_bottom_bp(log_text: &str) -> Option<f64> {
    let mut fields: HashMap<String, f64> = HashMap::new();
    for line in log_text.split('\n') {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix('*') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('\\') else {
            continue;
        };
        let name_end = rest.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if name_end == 0 {
            continue;
        }
        let name = &rest[..name_end];
        let after = rest[name_end..].trim_start();
        let Some(after) = after.strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        if let Some(pt_pos) = after.find("pt") {
            if let Ok(val) = after[..pt_pos].trim().parse::<f64>() {
                fields.insert(name.to_owned(), val);
            }
        }
    }
    let textheight = *fields.get("textheight")?;
    let topmargin = *fields.get("topmargin")?;
    let headheight = *fields.get("headheight")?;
    let headsep = *fields.get("headsep")?;
    let voffset = fields.get("voffset").copied().unwrap_or(0.0);
    let top_pt = ONE_INCH_PT + voffset + topmargin + headheight + headsep;
    Some((top_pt + textheight) * TEX_PT_TO_BP)
}

