//! Command output cleanup, progress bar compression, multi-GPU/ordinal ID extraction,
//! and structural line fingerprinting.
//!
//! Pure-Rust port of `lib/project_mod/command_analysis.py` L49–450.

use regex::Regex;
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

fn ansi_esc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;]*[A-Za-z]|\x1b\][^\x07]*\x07|\x1b[()][A-B012]")
            .expect("ansi_esc_re")
    })
}

fn progress_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(.*?)\s*\d+%\|[^|]*\|\s*\d+/\d+\s*\[[^\]]*\](.*)$").expect("progress_re")
    })
}

fn progress_pct_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+)%\|").expect("progress_pct_re"))
}

fn device_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:cuda|gpu|device|rank|worker)[\s:_]*(\d+)").expect("device_re")
    })
}

fn accel_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:cuda|gpu|nvidia|hip|rocm|xpu)[\s:_]*(\d+)").expect("accel_re")
    })
}

fn ordinal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:device|rank|worker|shard|replica)[\s:_]*(\d+)").expect("ordinal_re")
    })
}

fn digits_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+").expect("digits_re"))
}

pub fn extract_progress_label(line: &str) -> Option<String> {
    let caps = progress_re().captures(line)?;
    let label = caps.get(1)?.as_str().trim();
    let trailing = caps.get(2)?.as_str().trim();
    if trailing.chars().count() > 20 {
        return None;
    }
    Some(label.to_owned())
}

pub fn extract_progress_pct(line: &str) -> Option<i64> {
    let caps = progress_pct_re().captures(line)?;
    caps.get(1)?.as_str().parse::<i64>().ok()
}

pub fn extract_device_ids<S: AsRef<str>>(lines: &[S]) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for ln in lines {
        for caps in device_re().captures_iter(ln.as_ref()) {
            if let Some(m) = caps.get(1) {
                if let Ok(v) = m.as_str().parse::<i64>() {
                    ids.insert(v);
                }
            }
        }
    }
    ids.into_iter().collect()
}

pub fn extract_accelerator_ids<S: AsRef<str>>(lines: &[S]) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for ln in lines {
        for caps in accel_re().captures_iter(ln.as_ref()) {
            if let Some(m) = caps.get(1) {
                if let Ok(v) = m.as_str().parse::<i64>() {
                    ids.insert(v);
                }
            }
        }
    }
    ids.into_iter().collect()
}

pub fn extract_ordinal_ids<S: AsRef<str>>(lines: &[S]) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for ln in lines {
        for caps in ordinal_re().captures_iter(ln.as_ref()) {
            if let Some(m) = caps.get(1) {
                if let Ok(v) = m.as_str().parse::<i64>() {
                    ids.insert(v);
                }
            }
        }
    }
    ids.into_iter().collect()
}

pub fn format_cuda_device_range(ids: &[i64]) -> String {
    if ids.is_empty() {
        return String::new();
    }
    if ids.len() == 1 {
        return format!("cuda:{}", ids[0]);
    }
    if ids[ids.len() - 1] - ids[0] + 1 == ids.len() as i64 {
        return format!("cuda:{}-{}", ids[0], ids[ids.len() - 1]);
    }
    let joined: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!("cuda:{}", joined.join(","))
}

pub fn line_fingerprint(line: &str) -> Option<String> {
    let s = line.trim();
    if s.chars().count() < 20 {
        return None;
    }
    Some(digits_re().replace_all(s, "#").into_owned())
}

fn collect_group<F>(lines: &[String], start: usize, match_fn: F) -> (Vec<&str>, usize)
where
    F: Fn(&str) -> bool,
{
    let mut grp = vec![lines[start].as_str()];
    let mut j = start + 1;
    while j < lines.len() {
        if lines[j].trim().is_empty() {
            let mut k = j + 1;
            while k < lines.len() && lines[k].trim().is_empty() {
                k += 1;
            }
            if k < lines.len() && match_fn(&lines[k]) {
                j = k;
                grp.push(lines[j].as_str());
                j += 1;
            } else {
                break;
            }
        } else if match_fn(&lines[j]) {
            grp.push(lines[j].as_str());
            j += 1;
        } else {
            break;
        }
    }
    (grp, j)
}

pub fn clean_command_output(output: &str) -> String {
    if output.is_empty() || output.chars().count() < 200 {
        return output.to_owned();
    }
    let stripped = ansi_esc_re().replace_all(output, "");
    let lines: Vec<String> = stripped
        .split('\n')
        .map(|raw| {
            if raw.contains('\r') {
                let mut visible = "";
                for p in raw.split('\r') {
                    if !p.trim().is_empty() {
                        visible = p;
                    }
                }
                visible.to_owned()
            } else {
                raw.to_owned()
            }
        })
        .collect();

    let mut result: Vec<String> = Vec::new();
    let mut i = 0;
    let mut total_compressed = 0usize;

    while i < lines.len() {
        let line = &lines[i];
        if line.trim().is_empty() {
            result.push(line.clone());
            i += 1;
            continue;
        }

        if let Some(pb_label) = extract_progress_label(line) {
            let (group, j) = collect_group(&lines, i, |ln| {
                extract_progress_label(ln).as_deref() == Some(pb_label.as_str())
            });
            let n = group.len();
            if n <= 3 {
                result.extend(group.into_iter().map(str::to_owned));
            } else {
                let valid: Vec<(i64, &str)> = group
                    .iter()
                    .filter_map(|&g| extract_progress_pct(g).map(|p| (p, g)))
                    .collect();
                let mut stream_count = 1usize;
                if !valid.is_empty() {
                    let mut freq: HashMap<i64, usize> = HashMap::new();
                    for &(p, _) in &valid {
                        let c = freq.entry(p).or_insert(0);
                        *c += 1;
                        if *c > stream_count {
                            stream_count = *c;
                        }
                    }
                }
                let accel_ids = extract_accelerator_ids(&group);
                let device_note = if accel_ids.len() > 1 {
                    format!(
                        ", ×{} devices on {}",
                        accel_ids.len(),
                        format_cuda_device_range(&accel_ids)
                    )
                } else if stream_count > 1 {
                    format!(", ×{stream_count} parallel streams")
                } else {
                    String::new()
                };

                if !valid.is_empty() {
                    let mut by_pct = valid.clone();
                    by_pct.sort_by_key(|&(p, _)| p);
                    let first_line = by_pct[0].1;
                    let last_line = by_pct[by_pct.len() - 1].1;
                    let pct_mid = (by_pct[0].0 + by_pct[by_pct.len() - 1].0).div_euclid(2);
                    let mid_entry = valid
                        .iter()
                        .min_by_key(|&&(p, _)| (p - pct_mid).abs())
                        .expect("non-empty valid");
                    let mid_line = mid_entry.1;

                    result.push(first_line.to_owned());
                    let has_mid = mid_line != first_line && mid_line != last_line;
                    let skipped = n - if has_mid { 3 } else { 2 };
                    result.push(format!(
                        "  … ({skipped} more progress updates{device_note}) …"
                    ));
                    if has_mid {
                        result.push(mid_line.to_owned());
                    }
                    result.push(last_line.to_owned());
                    total_compressed += skipped;
                } else {
                    result.push(group[0].to_owned());
                    result.push(format!(
                        "  … ({} more progress updates{device_note}) …",
                        n - 2
                    ));
                    result.push(group[n - 1].to_owned());
                    total_compressed += n - 2;
                }
            }
            i = j;
            continue;
        }

        if let Some(fp) = line_fingerprint(line) {
            let (group, j) = collect_group(&lines, i, |ln| {
                line_fingerprint(ln).as_deref() == Some(fp.as_str())
            });
            let n = group.len();
            if n <= 2 {
                result.extend(group.into_iter().map(str::to_owned));
            } else {
                result.push(group[0].to_owned());
                let accel_ids = extract_accelerator_ids(&group);
                let ord_ids = extract_ordinal_ids(&group);
                if accel_ids.len() > 1 {
                    let dev_range = format_cuda_device_range(&accel_ids);
                    result.push(format!(
                        "  … (+{} lines folded, ×{} devices on {dev_range}) …",
                        n - 1,
                        accel_ids.len()
                    ));
                } else if ord_ids.len() > 1 {
                    result.push(format!(
                        "  … (+{} lines folded, {} numbered variants) …",
                        n - 1,
                        ord_ids.len()
                    ));
                } else {
                    result.push(format!(
                        "  … (+{} lines folded: same structure, differing values) …",
                        n - 1
                    ));
                }
                total_compressed += n - 1;
            }
            i = j;
            continue;
        }

        result.push(line.clone());
        i += 1;
    }

    let mut cleaned = result.join("\n");
    if total_compressed > 0 {
        let kept = cleaned.matches('\n').count() + 1;
        cleaned.push_str(&format!(
            "\n[output folded: {total_compressed} of {} lines omitted, {kept} shown — consecutive lines sharing a structural fingerprint were grouped]",
            lines.len()
        ));
    }
    cleaned
}
