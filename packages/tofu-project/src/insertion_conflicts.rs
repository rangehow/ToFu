//! Pure conflict resolution math for append-only files, same-place insertions,
//! and agreeing edits during serialized project landings.
//!
//! Pure-Rust port of `lib/project_mod/insertion_conflicts.py`.

use std::collections::{BTreeMap, HashMap};

use crate::difflib_compat::{OpTag, SequenceMatcher};

const GIT_MARKER_SIZE: usize = 7;

pub fn parse_check_attr_append_only(
    paths: &[String],
    stdout_bytes: &[u8],
    returncode: i32,
) -> Vec<String> {
    let mut values: HashMap<String, String> = HashMap::new();
    if returncode == 0 {
        let fields: Vec<&[u8]> = stdout_bytes.split(|&b| b == 0).collect();
        let mut idx = 0;
        while idx + 2 < fields.len() {
            let path = String::from_utf8_lossy(fields[idx]).into_owned();
            let val = String::from_utf8_lossy(fields[idx + 2]).into_owned();
            values.insert(path, val);
            idx += 3;
        }
    }
    paths
        .iter()
        .filter(|path| match values.get(path.as_str()).map(String::as_str) {
            Some("set") => true,
            Some("unspecified") | None => path.as_str() == "JOURNAL.md",
            _ => false,
        })
        .cloned()
        .collect()
}

pub fn parse_stages(path: &str, stdout_bytes: &[u8]) -> BTreeMap<u32, (String, String)> {
    let mut stages = BTreeMap::new();
    for entry in stdout_bytes.split(|&b| b == 0) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = &entry[..tab];
        let name = String::from_utf8_lossy(&entry[tab + 1..]);
        if name != path {
            continue;
        }
        let meta_str = String::from_utf8_lossy(meta);
        let parts: Vec<&str> = meta_str.split(' ').collect();
        if parts.len() == 3 {
            if let Ok(stage) = parts[2].parse::<u32>() {
                stages.insert(stage, (parts[0].to_owned(), parts[1].to_owned()));
            }
        }
    }
    stages
}

pub fn stage_cause(stages: &BTreeMap<u32, (String, String)>) -> &'static str {
    if !stages.contains_key(&1) && stages.contains_key(&2) && stages.contains_key(&3) {
        return "both sides created the file";
    }
    if !stages.contains_key(&2) {
        return "deleted on the branch, changed by this landing";
    }
    "changed on the branch, deleted by this landing"
}

pub fn resolve_mode(stages: &BTreeMap<u32, (String, String)>) -> Option<String> {
    let base = stages.get(&1)?.0.as_str();
    let ours = stages.get(&2)?.0.as_str();
    let theirs = stages.get(&3)?.0.as_str();
    let is_text = |m: &str| matches!(m, "100644" | "100755");
    if !(is_text(base) && is_text(ours) && is_text(theirs)) {
        return None;
    }
    if ours == theirs || theirs == base {
        return Some(ours.to_owned());
    }
    if ours == base {
        Some(theirs.to_owned())
    } else {
        None
    }
}

pub fn marker_size(blobs: &[&[u8]]) -> usize {
    let mut longest = 0usize;
    for blob in blobs {
        for line in blob.split(|&b| b == b'\n') {
            if let Some(&first) = line.first() {
                if matches!(first, b'<' | b'|' | b'=' | b'>') {
                    let run = line.iter().take_while(|&&b| b == first).count();
                    longest = longest.max(run);
                }
            }
        }
    }
    GIT_MARKER_SIZE.max(longest + 1)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn resolve_appended(ours: &[u8], base: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    if !(ours.starts_with(base) && theirs.starts_with(base)) {
        return None;
    }
    let mut added = &theirs[base.len()..];
    if contains_subslice(&ours[base.len()..], added) {
        return Some(ours.to_vec());
    }
    let mut out = ours.to_vec();
    if !base.is_empty()
        && !base.ends_with(b"\n")
        && added.starts_with(b"\n")
        && ours.ends_with(b"\n")
    {
        added = &added[1..];
    } else if !ours.is_empty() && !ours.ends_with(b"\n") && !added.starts_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(added);
    Some(out)
}

type LineEdit = (usize, usize, Vec<Vec<u8>>);

fn line_edits(base: &[Vec<u8>], side: &[Vec<u8>]) -> Vec<LineEdit> {
    SequenceMatcher::new(base, side)
        .get_opcodes()
        .into_iter()
        .filter(|op| op.tag != OpTag::Equal)
        .map(|op| (op.i1, op.i2, side[op.j1..op.j2].to_vec()))
        .collect()
}

fn interfere(left: &LineEdit, right: &LineEdit) -> bool {
    let (s1, e1) = (left.0, left.1);
    let (s2, e2) = (right.0, right.1);
    if s1 == e1 && e1 == s2 && s2 == e2 {
        return false;
    }
    s1 <= e2 && s2 <= e1
}

fn contains_lines(lines: &[Vec<u8>], part: &[Vec<u8>]) -> bool {
    !part.is_empty() && lines.windows(part.len()).any(|w| w == part)
}

fn insert_both(ours: &[Vec<u8>], theirs: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if contains_lines(ours, theirs) {
        return ours.to_vec();
    }
    if contains_lines(theirs, ours) {
        return theirs.to_vec();
    }
    let mut out = Vec::with_capacity(ours.len() + theirs.len());
    out.extend_from_slice(ours);
    out.extend_from_slice(theirs);
    out
}

#[allow(clippy::type_complexity)]
fn merge_hunk(
    ours: &[Vec<u8>],
    base: &[Vec<u8>],
    theirs: &[Vec<u8>],
) -> (Option<Vec<Vec<u8>>>, Vec<(usize, usize)>) {
    if base.is_empty() {
        return (Some(insert_both(ours, theirs)), Vec::new());
    }
    let mut kept = line_edits(base, ours);
    let mine = kept.clone();
    let mut conflicts: Vec<(usize, usize)> = Vec::new();
    for edit in line_edits(base, theirs) {
        if mine.contains(&edit) {
            continue;
        }
        if let Some(other) = mine
            .iter()
            .find(|other| other.0 == other.1 && other.1 == edit.0 && edit.0 == edit.1)
        {
            if let Some(pos) = kept.iter().position(|item| item == other) {
                kept[pos] = (edit.0, edit.1, insert_both(&other.2, &edit.2));
            }
            continue;
        }
        let clash: Vec<&LineEdit> = mine
            .iter()
            .filter(|other| interfere(other, &edit))
            .collect();
        if clash.is_empty() {
            kept.push(edit);
            continue;
        }
        if clash.len() == 1 && (clash[0].0, clash[0].1) == (edit.0, edit.1) {
            if contains_lines(&clash[0].2, &edit.2) {
                continue;
            }
            if contains_lines(&edit.2, &clash[0].2) {
                if let Some(pos) = kept.iter().position(|item| item == clash[0]) {
                    kept[pos] = edit;
                }
                continue;
            }
        }
        let min_start = clash.iter().map(|o| o.0).fold(edit.0, |acc, v| acc.min(v));
        let max_end = clash.iter().map(|o| o.1).fold(edit.1, |acc, v| acc.max(v));
        conflicts.push((min_start, max_end));
    }
    if !conflicts.is_empty() {
        return (None, conflicts);
    }
    kept.sort_by_key(|item| (item.0, item.0 != item.1));
    let mut merged: Vec<Vec<u8>> = Vec::new();
    let mut position = 0usize;
    for (start, end, lines) in kept {
        if position < start {
            merged.extend_from_slice(&base[position..start]);
        }
        merged.extend(lines);
        position = position.max(end);
    }
    if position < base.len() {
        merged.extend_from_slice(&base[position..]);
    }
    (Some(merged), Vec::new())
}

fn splitlines_keepends(data: &[u8]) -> Vec<Vec<u8>> {
    // Match Python's `bytes.splitlines(keepends=True)`: splits on \n, \r\n, \r.
    let mut out = Vec::new();
    let n = data.len();
    let mut i = 0;
    while i < n {
        let start = i;
        while i < n && data[i] != b'\n' && data[i] != b'\r' {
            i += 1;
        }
        if i < n {
            if data[i] == b'\r' && i + 1 < n && data[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        }
        out.push(data[start..i].to_vec());
    }
    out
}

fn strip_crlf(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && (line[end - 1] == b'\r' || line[end - 1] == b'\n') {
        end -= 1;
    }
    &line[..end]
}

fn base_lines_locate(
    base_lines: &[Vec<u8>],
    block: &[Vec<u8>],
    ranges: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let whole: Vec<&[u8]> = base_lines.iter().map(|l| strip_crlf(l)).collect();
    let wanted: Vec<&[u8]> = block.iter().map(|l| strip_crlf(l)).collect();
    let found: Vec<usize> = if wanted.is_empty() {
        (0..=whole.len()).collect()
    } else if wanted.len() > whole.len() {
        Vec::new()
    } else {
        (0..=whole.len() - wanted.len())
            .filter(|&i| whole[i..i + wanted.len()] == wanted[..])
            .collect()
    };
    if found.len() != 1 {
        return Vec::new();
    }
    let offset = found[0];
    ranges
        .iter()
        .map(|&(start, end)| (offset + start + 1, offset + end))
        .collect()
}

pub fn merge_hunks(merged: &[u8], size: usize, base_blob: &[u8]) -> (Option<Vec<u8>>, String) {
    let start_marker = vec![b'<'; size];
    let base_marker = vec![b'|'; size];
    let mid_marker = vec![b'='; size];
    let end_marker = vec![b'>'; size];

    let mut start_sp = start_marker.clone();
    start_sp.push(b' ');
    let mut base_sp = base_marker.clone();
    base_sp.push(b' ');
    let mut end_sp = end_marker.clone();
    end_sp.push(b' ');

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Ours,
        Base,
        Theirs,
    }

    let mut resolved: Vec<Vec<u8>> = Vec::new();
    let mut section: Option<Section> = None;
    let mut hunk_ours: Vec<Vec<u8>> = Vec::new();
    let mut hunk_base: Vec<Vec<u8>> = Vec::new();
    let mut hunk_theirs: Vec<Vec<u8>> = Vec::new();
    let mut overlaps = 0usize;
    let mut located: Vec<Option<(usize, usize)>> = Vec::new();
    let base_lines = splitlines_keepends(base_blob);

    for line in splitlines_keepends(merged) {
        let bare = strip_crlf(&line);
        if section.is_none() && (bare.starts_with(&start_sp) || bare == start_marker.as_slice()) {
            section = Some(Section::Ours);
            hunk_ours.clear();
            hunk_base.clear();
            hunk_theirs.clear();
        } else if section == Some(Section::Ours)
            && (bare.starts_with(&base_sp) || bare == base_marker.as_slice())
        {
            section = Some(Section::Base);
        } else if matches!(section, Some(Section::Ours) | Some(Section::Base))
            && bare == mid_marker.as_slice()
        {
            section = Some(Section::Theirs);
        } else if section == Some(Section::Theirs)
            && (bare.starts_with(&end_sp) || bare == end_marker.as_slice())
        {
            let (lines, conflicts) = merge_hunk(&hunk_ours, &hunk_base, &hunk_theirs);
            match lines {
                None => {
                    overlaps += 1;
                    let locs = base_lines_locate(&base_lines, &hunk_base, &conflicts);
                    if locs.is_empty() {
                        located.push(None);
                    } else {
                        located.extend(locs.into_iter().map(Some));
                    }
                }
                Some(ok_lines) => resolved.extend(ok_lines),
            }
            section = None;
        } else {
            match section {
                None => resolved.push(line),
                Some(Section::Ours) => hunk_ours.push(line),
                Some(Section::Base) => hunk_base.push(line),
                Some(Section::Theirs) => hunk_theirs.push(line),
            }
        }
    }

    if section.is_some() {
        return (None, "unreadable merge result".into());
    }
    if overlaps == 0 {
        let mut out = Vec::new();
        for line in resolved {
            out.extend(line);
        }
        return (Some(out), String::new());
    }
    let spans: Vec<String> = located
        .iter()
        .flatten()
        .map(|&(first, last)| {
            if first == last {
                format!("{first}")
            } else {
                format!("{first}-{last}")
            }
        })
        .collect();
    if spans.is_empty() {
        return (None, "both sides changed the same lines".into());
    }
    let unlocated = located.iter().filter(|x| x.is_none()).count();
    let plural = if spans.len() > 1 || spans[0].contains('-') {
        "s"
    } else {
        ""
    };
    let mut cause = format!("both sides changed line{plural} {}", spans.join(", "));
    if unlocated > 0 {
        let more_plural = if unlocated > 1 { "s" } else { "" };
        cause.push_str(&format!(" and {unlocated} more place{more_plural}"));
    }
    (None, cause)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appended_journal_merges_cleanly() {
        let base = b"# Journal\nold";
        let ours = b"# Journal\nold\n\n## A\n";
        let theirs = b"# Journal\nold\n\n## B\n";
        let res = resolve_appended(ours, base, theirs).unwrap();
        assert_eq!(res, b"# Journal\nold\n\n## A\n\n## B\n");
    }
}
