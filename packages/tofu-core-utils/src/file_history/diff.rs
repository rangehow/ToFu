//! Pure-Rust unified diff renderer for `fh_diff_text`.

use std::fmt::Write as _;

const CONTEXT_LINES: usize = 3;
const MAX_MYERS_EDIT_DISTANCE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpTag {
    Equal,
    Delete,
    Insert,
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpCode {
    tag: OpTag,
    i1: usize,
    i2: usize,
    j1: usize,
    j2: usize,
}

/// Split text into lines retaining trailing line endings (`\r\n`, `\n`, `\r`),
/// matching Python's `str.splitlines(keepends=True)` for standard line breaks.
pub fn split_lines_keepends(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&s[start..=i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    lines.push(&s[start..=i + 1]);
                    i += 2;
                } else {
                    lines.push(&s[start..=i]);
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&s[start..]);
    }
    lines
}

fn myers_ops(a: &[&str], b: &[&str]) -> Vec<OpCode> {
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    if n == 0 {
        return vec![OpCode {
            tag: OpTag::Insert,
            i1: 0,
            i2: 0,
            j1: 0,
            j2: m,
        }];
    }
    if m == 0 {
        return vec![OpCode {
            tag: OpTag::Delete,
            i1: 0,
            i2: n,
            j1: 0,
            j2: 0,
        }];
    }

    let max_d = (n + m).min(MAX_MYERS_EDIT_DISTANCE);
    let offset = max_d as isize;
    let mut v = vec![0usize; 2 * max_d + 1];
    let mut trace: Vec<Vec<usize>> = Vec::new();

    let mut found_d = None;
    for d in 0..=max_d {
        trace.push(v.clone());
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x == n && y == m {
                found_d = Some(d);
                break;
            }
            k += 2;
        }
        if found_d.is_some() {
            break;
        }
    }

    let Some(final_d) = found_d else {
        return vec![OpCode {
            tag: OpTag::Replace,
            i1: 0,
            i2: n,
            j1: 0,
            j2: m,
        }];
    };

    // Backtrack edit steps into reversed (tag, i1, i2, j1, j2) unit steps.
    let mut steps: Vec<(OpTag, usize, usize)> = Vec::new();
    let mut x = n;
    let mut y = m;
    for d in (1..=final_d).rev() {
        let prev_v = &trace[d];
        let d_i = d as isize;
        let k = x as isize - y as isize;
        let idx = (k + offset) as usize;
        let prev_k = if k == -d_i || (k != d_i && prev_v[idx - 1] < prev_v[idx + 1]) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = prev_v[(prev_k + offset) as usize];
        let prev_y = (prev_x as isize - prev_k) as usize;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            steps.push((OpTag::Equal, x, y));
        }
        if x == prev_x {
            y -= 1;
            steps.push((OpTag::Insert, x, y));
        } else {
            x -= 1;
            steps.push((OpTag::Delete, x, y));
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        steps.push((OpTag::Equal, x, y));
    }
    steps.reverse();

    // Coalesce contiguous same-tag steps into OpCodes.
    let mut ops: Vec<OpCode> = Vec::new();
    for (tag, i, j) in steps {
        let (di, dj) = match tag {
            OpTag::Equal => (1, 1),
            OpTag::Delete => (1, 0),
            OpTag::Insert => (0, 1),
            OpTag::Replace => (1, 1),
        };
        if let Some(last) = ops.last_mut() {
            if last.tag == tag && last.i2 == i && last.j2 == j {
                last.i2 += di;
                last.j2 += dj;
                continue;
            }
            if last.tag == OpTag::Delete && tag == OpTag::Insert && last.i2 == i && last.j2 == j {
                last.tag = OpTag::Replace;
                last.j2 += dj;
                continue;
            }
            if last.tag == OpTag::Replace && tag == OpTag::Insert && last.i2 == i && last.j2 == j {
                last.j2 += dj;
                continue;
            }
        }
        ops.push(OpCode {
            tag,
            i1: i,
            i2: i + di,
            j1: j,
            j2: j + dj,
        });
    }
    ops
}

fn compute_opcodes(a: &[&str], b: &[&str]) -> Vec<OpCode> {
    let prefix = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    let max_suffix = (a.len() - prefix).min(b.len() - prefix);
    let suffix = a[a.len() - max_suffix..]
        .iter()
        .rev()
        .zip(b[b.len() - max_suffix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mut ops = Vec::new();
    if prefix > 0 {
        ops.push(OpCode {
            tag: OpTag::Equal,
            i1: 0,
            i2: prefix,
            j1: 0,
            j2: prefix,
        });
    }
    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    for mut op in myers_ops(a_mid, b_mid) {
        op.i1 += prefix;
        op.i2 += prefix;
        op.j1 += prefix;
        op.j2 += prefix;
        ops.push(op);
    }
    if suffix > 0 {
        ops.push(OpCode {
            tag: OpTag::Equal,
            i1: a.len() - suffix,
            i2: a.len(),
            j1: b.len() - suffix,
            j2: b.len(),
        });
    }
    ops
}

fn group_opcodes(mut codes: Vec<OpCode>, n: usize) -> Vec<Vec<OpCode>> {
    if codes.is_empty() || (codes.len() == 1 && codes[0].tag == OpTag::Equal) {
        return Vec::new();
    }
    if let Some(first) = codes.first_mut() {
        if first.tag == OpTag::Equal {
            first.i1 = first.i1.max(first.i2.saturating_sub(n));
            first.j1 = first.j1.max(first.j2.saturating_sub(n));
        }
    }
    if let Some(last) = codes.last_mut() {
        if last.tag == OpTag::Equal {
            last.i2 = last.i2.min(last.i1 + n);
            last.j2 = last.j2.min(last.j1 + n);
        }
    }

    let nn = n + n;
    let mut groups: Vec<Vec<OpCode>> = Vec::new();
    let mut group: Vec<OpCode> = Vec::new();
    for code in codes {
        if code.tag == OpTag::Equal && code.i2 - code.i1 > nn {
            group.push(OpCode {
                tag: OpTag::Equal,
                i1: code.i1,
                i2: code.i2.min(code.i1 + n),
                j1: code.j1,
                j2: code.j2.min(code.j1 + n),
            });
            groups.push(group);
            group = Vec::new();
            let new_i1 = code.i1.max(code.i2.saturating_sub(n));
            let new_j1 = code.j1.max(code.j2.saturating_sub(n));
            group.push(OpCode {
                tag: OpTag::Equal,
                i1: new_i1,
                i2: code.i2,
                j1: new_j1,
                j2: code.j2,
            });
        } else {
            group.push(code);
        }
    }
    if !group.is_empty() && !(group.len() == 1 && group[0].tag == OpTag::Equal) {
        groups.push(group);
    }
    groups
}

fn format_range_unified(start: usize, stop: usize) -> String {
    let mut beginning = start + 1;
    let length = stop - start;
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        beginning = beginning.saturating_sub(1);
    }
    format!("{beginning},{length}")
}

/// Render a unified diff between `a_text` and `b_text`, or `None` if identical.
pub fn unified_diff(a_text: &str, b_text: &str, fromfile: &str, tofile: &str) -> Option<String> {
    let a = split_lines_keepends(a_text);
    let b = split_lines_keepends(b_text);
    let groups = group_opcodes(compute_opcodes(&a, &b), CONTEXT_LINES);
    if groups.is_empty() {
        return None;
    }
    let mut out = String::new();
    let _ = writeln!(out, "--- {fromfile}");
    let _ = writeln!(out, "+++ {tofile}");
    for group in groups {
        let (Some(&first), Some(&last)) = (group.first(), group.last()) else {
            continue;
        };
        let _ = writeln!(
            out,
            "@@ -{} +{} @@",
            format_range_unified(first.i1, last.i2),
            format_range_unified(first.j1, last.j2),
        );
        for code in group {
            match code.tag {
                OpTag::Equal => {
                    for line in &a[code.i1..code.i2] {
                        out.push(' ');
                        out.push_str(line);
                    }
                }
                OpTag::Delete | OpTag::Replace => {
                    for line in &a[code.i1..code.i2] {
                        out.push('-');
                        out.push_str(line);
                    }
                    if code.tag == OpTag::Replace {
                        for line in &b[code.j1..code.j2] {
                            out.push('+');
                            out.push_str(line);
                        }
                    }
                }
                OpTag::Insert => {
                    for line in &b[code.j1..code.j2] {
                        out.push('+');
                        out.push_str(line);
                    }
                }
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_inputs_return_none() {
        assert!(unified_diff("a\nb\n", "a\nb\n", "a/f.txt", "b/f.txt").is_none());
    }

    #[test]
    fn basic_replacement_diff() {
        let d = unified_diff("a\nb\nc\n", "a\nB\nc\n", "a/f.txt", "b/f.txt").unwrap();
        assert_eq!(
            d,
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n"
        );
    }

    #[test]
    fn insertion_from_empty() {
        let d = unified_diff("", "hello\n", "a/new.txt", "b/new.txt").unwrap();
        assert_eq!(d, "--- a/new.txt\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n");
    }

    #[test]
    fn deletion_to_empty() {
        let d = unified_diff("bye\n", "", "a/old.txt", "b/old.txt").unwrap();
        assert_eq!(d, "--- a/old.txt\n+++ b/old.txt\n@@ -1 +0,0 @@\n-bye\n");
    }
}
