//! Default `AGENTS.md` renderer for managed repositories.
//!
//! Pure-Rust port of `lib/project_mod/managed_repository_guidance.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

const MAX_LAYOUT: usize = 20;
const MAX_SHARED: usize = 15;
const MAX_READMES: usize = 5;
const README_NAMES: &[&str] = &["readme", "readme.md", "readme.txt", "readme.rst"];

fn code_span(path: &str) -> String {
    let text = path.replace('\r', "\\r").replace('\n', "\\n");
    if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}

fn format_commas(n: usize) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        let rem = bytes.len() - idx;
        if idx > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{} {noun}", format_commas(count))
    } else {
        format!("{} {noun}s", format_commas(count))
    }
}

pub fn render_default_guidance(
    folder_name: &str,
    versioned: &[String],
    shared: &BTreeMap<String, String>,
    environments: &[String],
) -> String {
    let mut lines: Vec<String> = vec![
        "# Agent guide for this project".into(),
        String::new(),
        format!(
            "Tofu generated this file when it prepared {} for isolated project",
            code_span(folder_name)
        ),
        "workers. It is ordinary project guidance: edit or replace it freely. Tofu never".into(),
        "overwrites it.".into(),
        String::new(),
        "## Version control is handled by Tofu".into(),
        String::new(),
        "- Tofu created and maintains the Git repository in this folder so project workers run"
            .into(),
        "  in isolated checkouts. Nobody needs to run Git commands here.".into(),
        "- Do not run `git init`, `git commit`, `git checkout`, `git reset`, `git stash`,".into(),
        "  `git clean` or branch commands, and do not edit `.git/`. Tofu snapshots, reviews and"
            .into(),
        "  publishes worker changes itself; a worker's edits reach this folder only after".into(),
        "  publication.".into(),
    ];

    let mut files_per_entry: HashMap<&str, usize> = HashMap::new();
    let mut top_files: BTreeSet<&str> = BTreeSet::new();
    for path in versioned {
        if let Some((head, _)) = path.split_once('/') {
            *files_per_entry.entry(head).or_insert(0) += 1;
        } else {
            top_files.insert(path.as_str());
        }
    }
    let holds_shared: BTreeSet<&str> = shared
        .keys()
        .map(|path| path.split_once('/').map_or(path.as_str(), |(h, _)| h))
        .collect();
    let mut entries: BTreeSet<&str> = BTreeSet::new();
    entries.extend(files_per_entry.keys().copied());
    entries.extend(holds_shared.iter().copied());
    entries.extend(top_files.iter().copied());
    let entries_vec: Vec<&str> = entries.into_iter().collect();

    if !entries_vec.is_empty() {
        lines.push(String::new());
        lines.push("## Layout".into());
        lines.push(String::new());
        for &name in entries_vec.iter().take(MAX_LAYOUT) {
            if let Some(desc) = shared.get(name) {
                lines.push(format!("- {} — shared data ({desc})", code_span(name)));
            } else if let Some(&count) = files_per_entry.get(name) {
                let mut detail = plural(count, "versioned file");
                if holds_shared.contains(name) {
                    detail.push_str("; contains shared data");
                }
                lines.push(format!("- {} — {detail}", code_span(&format!("{name}/"))));
            } else {
                lines.push(format!("- {}", code_span(name)));
            }
        }
        if entries_vec.len() > MAX_LAYOUT {
            lines.push(format!(
                "- … and {} more top-level entries",
                format_commas(entries_vec.len() - MAX_LAYOUT)
            ));
        }
    }

    let mut readmes: Vec<&str> = versioned
        .iter()
        .map(String::as_str)
        .filter(|path| {
            let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
            README_NAMES.contains(&base.as_str()) && path.matches('/').count() <= 2
        })
        .collect();
    readmes.sort_by(|a, b| (a.matches('/').count(), *a).cmp(&(b.matches('/').count(), *b)));
    readmes.truncate(MAX_READMES);
    if !readmes.is_empty() {
        let joined: Vec<String> = readmes.into_iter().map(code_span).collect();
        lines.push(String::new());
        lines.push(format!("Start with {}.", joined.join(", ")));
    }

    if !shared.is_empty() {
        lines.push(String::new());
        lines.push("## Shared data".into());
        lines.push(String::new());
        lines.push(
            "These paths stay in this folder and are not versioned. In worker checkouts they"
                .into(),
        );
        lines.push("are links to this folder:".into());
        lines.push(String::new());
        for (path, desc) in shared.iter().take(MAX_SHARED) {
            lines.push(format!("- {} — {desc}", code_span(path)));
        }
        if shared.len() > MAX_SHARED {
            lines.push(format!(
                "- … and {} more shared paths",
                format_commas(shared.len() - MAX_SHARED)
            ));
        }
        lines.push(String::new());
        lines.push(
            "Read them in place and treat them as read-only: Tofu file tools refuse writes".into(),
        );
        lines.push(
            "through these links, and a program that writes through one changes this folder".into(),
        );
        lines.push(
            "directly, without review. Project search skips links, so list or read them by".into(),
        );
        lines.push("explicit path. Write new results to a versioned location instead.".into());
    }

    let mut notes: Vec<&str> = Vec::new();
    if environments.iter().any(|e| e == ".venv") {
        notes.push(
            "- Python virtual environment `.venv/`: run `.venv/bin/python`. Worker checkouts get a private\n  environment that reads its packages; installs there stay local.",
        );
    }
    if environments.iter().any(|e| e == "node_modules") {
        notes.push(
            "- Node dependencies in `node_modules/`: worker checkouts link the installed packages.",
        );
    }
    if !notes.is_empty() {
        lines.push(String::new());
        lines.push("## Environment".into());
        lines.push(String::new());
        for note in notes {
            lines.push(note.into());
        }
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_layout_and_shared() {
        let mut shared = BTreeMap::new();
        shared.insert("data".into(), "dataset".into());
        let text = render_default_guidance(
            "demo",
            &["README.md".into(), "src/a.py".into()],
            &shared,
            &[".venv".into()],
        );
        assert!(text.contains("prepared `demo`"));
        assert!(text.contains("`src/` — 1 versioned file"));
        assert!(text.contains("Start with `README.md`."));
        assert!(text.contains("## Environment"));
    }
}
