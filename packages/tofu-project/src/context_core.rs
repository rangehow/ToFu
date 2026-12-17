//! Pure-Rust project context assembly, `.gitignore` maintenance, and guidance
//! rendering (`packages/tofu-project/src`, `packages/tofu-project/src`).

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

use crate::error::{ProjectError, ProjectResult};
use crate::shlex_compat;

pub const MAX_GUIDANCE_BYTES: usize = 1024 * 1024;
pub const MAX_GUIDANCE_FILES: usize = 128;

pub fn within_git_tree(path: &str) -> bool {
    let cur_path = Path::new(path);
    let mut cur = if cur_path.is_absolute() {
        shlex_compat::posix_normpath(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        shlex_compat::posix_normpath(&shlex_compat::posix_join(&cwd.to_string_lossy(), path))
    } else {
        return false;
    };
    for _ in 0..40 {
        let dot_git = shlex_compat::posix_join(&cur, ".git");
        if Path::new(&dot_git).exists() {
            return true;
        }
        let parent = shlex_compat::posix_dirname(&cur).to_owned();
        if parent == cur {
            break;
        }
        cur = parent;
    }
    false
}

pub fn gitignore_has_entry(existing_lines: &HashSet<String>, entry: &str) -> bool {
    let core = entry.trim().trim_matches('/');
    if core.is_empty() {
        return true;
    }
    existing_lines.contains(core)
        || existing_lines.contains(&format!("{core}/"))
        || existing_lines.contains(&format!("/{core}"))
        || existing_lines.contains(&format!("/{core}/"))
}

pub fn ensure_gitignored(root: &str, entries: &[String], header: &str) -> Option<Vec<String>> {
    let gitignore = shlex_compat::posix_join(root, ".gitignore");
    let gi_path = Path::new(&gitignore);
    let existing =
        match crate::fs_compat::read_regular_nofollow_bounded(gi_path, MAX_GUIDANCE_BYTES as u64) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !within_git_tree(root) {
                    return None;
                }
                String::new()
            }
            Err(_) => return None,
        };
    let existing_lines: HashSet<String> = existing.lines().map(|l| l.trim().to_owned()).collect();
    let missing: Vec<String> = entries
        .iter()
        .filter(|e| !gitignore_has_entry(&existing_lines, e))
        .cloned()
        .collect();
    if missing.is_empty() {
        return None;
    }
    let mut block = format!("# {header}\n{}\n", missing.join("\n"));
    if !existing.is_empty() && !existing.ends_with('\n') {
        block.insert(0, '\n');
    }
    let mut f = match crate::fs_compat::open_append_nofollow(gi_path) {
        Ok(f) => f,
        Err(_) => return None,
    };
    if f.write_all(block.as_bytes()).is_err() {
        return None;
    }
    Some(missing)
}

pub fn build_context_prompt(
    path: &str,
    primary_name: &str,
    primary_is_ro: bool,
    extra_roots: &[(String, String, bool)], // (name, path, is_ro)
    latency_class: Option<&str>,
    timeout_multiplier: Option<f64>,
    rendered_guidance: &str,
    journal_file: &str,
) -> String {
    let mut ctx = format!("[PROJECT CO-PILOT MODE]\nProject: {path}\n\n");
    if let Some(lat) = latency_class {
        if lat == "slow" || lat == "very_slow" {
            let mult = timeout_multiplier.unwrap_or(1.0);
            ctx.push_str(&format!(
                "CROSS-DATACENTER PROJECT \u{2014} This project is on a remote DolphinFS cluster.\n\
                 File I/O latency is {} (~{:.0}x normal).\n\
                 Timeouts are auto-adjusted but operations may still be slow.\n\
                 Optimize by: batching reads, using targeted grep paths, avoiding deep tree walks.\n\n",
                lat.replace('_', " "),
                mult
            ));
        }
    }
    if !extra_roots.is_empty() {
        let any_ro = primary_is_ro || extra_roots.iter().any(|(_, _, ro)| *ro);
        let first_extra_name = &extra_roots[0].0;
        let first_extra_path = &extra_roots[0].1;
        let sep = "=".repeat(50);
        ctx.push_str(&format!(
            "\n{sep}\nMULTI-ROOT WORKSPACE \u{2014} {} roots active\n{sep}\n\
             This session spans several project roots:\n  {path}  (PRIMARY{})\n",
            1 + extra_roots.len(),
            if primary_is_ro { ", READ-ONLY" } else { "" }
        ));
        for (_, rpath, ro) in extra_roots {
            let tag = if *ro { "  (READ-ONLY)" } else { "" };
            ctx.push_str(&format!("  {rpath}{tag}\n"));
        }
        if any_ro {
            ctx.push_str(
                "\nREAD-ONLY roots are attached for reference only: you may \
                 read / search / list them, but file-writing tools and \
                 file-modifying commands targeting a read-only root will be REFUSED. \
                 Make your edits in a writable root.\n",
            );
        }
        ctx.push_str(&format!(
            "\nHow to address a file in any root \u{2014} two equivalent ways:\n\n\
               1. ABSOLUTE path (simplest, most reliable \u{2014} works for reads AND writes,\n\
                  including creating new files):\n\
                    {first_extra_path}/src/main.py\n\
                  Use the live tool schema for names, arguments, and write authorization.\n\n\
               2. 'rootname:rel' shorthand (optional convenience \u{2014} the names below):\n\
                    Root names:  {primary_name}: \u{2192} {path} (PRIMARY)\n"
        ));
        for (rn, rpath, _) in extra_roots {
            ctx.push_str(&format!("                    {rn}: \u{2192} {rpath}\n"));
        }
        ctx.push_str(&format!(
            "       write_file(path='{first_extra_name}:src/new_file.py', ...)\n\
                  Commands take the absolute path:\n\
                    run_command(command='cd {first_extra_path} && npm test')\n\n\
             A BARE relative path (no '/' prefix, no 'rootname:') resolves under the\n\
             PRIMARY root ({primary_name}). To create or edit a file in another root,\n\
             give its absolute path or the 'rootname:' prefix \u{2014} a bare relative path\n\
             will land in the PRIMARY root.\n\n\
             Tip: if you read a file by its absolute path, write it back with the SAME\n\
             absolute path \u{2014} no need to translate it into a 'rootname:' prefix.\n"
        ));
    }
    if !rendered_guidance.is_empty() {
        ctx.push_str(rendered_guidance);
    }
    let journal_path = shlex_compat::posix_join(path, journal_file);
    ctx.push_str(&format!(
        "\nProject Journal \u{2014} {journal_file}\n\
         Location: {journal_path}\n\
         Historical evidence, NOT current project rules. Read relevant entries \
         only when needed for this task; verify claims against current code/tests.\n"
    ));
    if primary_is_ro {
        ctx.push_str("READ-ONLY primary root: do not create or update its journal.\n");
    }
    ctx
}

pub fn skipped_rule_row(path: &str, root: &str, scope: &str, kind: &str, reason: &str) -> Value {
    let mut hasher = Sha256::new();
    hasher.update(format!("skipped\0{path}\0{kind}\0{reason}").as_bytes());
    let digest = hex::encode(hasher.finalize());
    json!({
        "path": path,
        "root": root,
        "scope": scope,
        "content": "",
        "skipped": kind,
        "reason": reason,
        "hash": digest,
    })
}

pub fn check_guidance_bounds(rows: &[Value]) -> ProjectResult<()> {
    let total_bytes: usize = rows
        .iter()
        .map(|r| {
            r.get("content")
                .and_then(Value::as_str)
                .map(str::len)
                .unwrap_or(0)
        })
        .sum();
    if rows.len() > MAX_GUIDANCE_FILES || total_bytes > MAX_GUIDANCE_BYTES {
        return Err(ProjectError::Value(
            "Applicable project guidance exceeds the acquisition bound; nothing was omitted".into(),
        ));
    }
    Ok(())
}

pub fn skip_notice(row: &Value) -> String {
    let path = row.get("path").and_then(Value::as_str).unwrap_or("");
    let skipped = row.get("skipped").and_then(Value::as_str).unwrap_or("");
    let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
    let scope = row.get("scope").and_then(Value::as_str).unwrap_or("");
    format!("project rule file {path} skipped: {skipped} ({reason}); none of its rules for {scope} were read.")
}

pub fn render_rule(row: &Value) -> String {
    let path = row.get("path").and_then(Value::as_str).unwrap_or("");
    if row
        .get("skipped")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return format!("Source: {path}\n{}", skip_notice(row));
    }
    let content = row.get("content").and_then(Value::as_str).unwrap_or("");
    if content.trim().is_empty() {
        return String::new();
    }
    let name = shlex_compat::posix_basename(path);
    let scope = row.get("scope").and_then(Value::as_str).unwrap_or("");
    format!(
        "Project Intelligence \u{2014} {name}\nSource: {path}\nApplies only within: {scope}\n\
         Nested AGENTS.md specializes its subtree; guidance does not grant access.\n\n{}",
        content.trim()
    )
}

pub fn render_guidance(rows: &[Value]) -> ProjectResult<(String, Vec<String>)> {
    check_guidance_bounds(rows)?;
    let mut warnings = Vec::new();
    let mut sections = Vec::new();
    for row in rows {
        if row
            .get("skipped")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            warnings.push(skip_notice(row));
        }
        let text = render_rule(row);
        if !text.is_empty() {
            sections.push(format!("\n{text}"));
        }
    }
    Ok((sections.join("\n"), warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;
    use std::fs;

    #[test]
    fn ensure_gitignored_appends_idempotently_and_rejects_oversized() {
        let dir = TempDirGuard::new("tofu-ctx-gi-").expect("tempdir");
        let root = dir.path();
        let root_str = root.to_str().expect("utf8 path");
        let entries = vec![".tofu-cache/".to_owned()];

        fs::create_dir(root.join(".git")).expect("mkdir .git");
        let added = ensure_gitignored(root_str, &entries, "Tofu").expect("create .gitignore");
        assert_eq!(added, entries);
        let first = fs::read_to_string(root.join(".gitignore")).expect("read .gitignore");
        assert_eq!(first, "# Tofu\n.tofu-cache/\n");

        assert_eq!(ensure_gitignored(root_str, &entries, "Tofu"), None);
        assert_eq!(
            fs::read_to_string(root.join(".gitignore")).expect("read .gitignore"),
            first
        );

        let oversized = vec![b'a'; MAX_GUIDANCE_BYTES + 1];
        fs::write(root.join(".gitignore"), &oversized).expect("write oversized .gitignore");
        assert_eq!(
            ensure_gitignored(root_str, &[".other/".to_owned()], "Tofu"),
            None,
            "oversized .gitignore must be rejected"
        );
        assert_eq!(
            fs::metadata(root.join(".gitignore")).expect("meta").len() as usize,
            MAX_GUIDANCE_BYTES + 1
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_gitignored_rejects_symlink_and_dangling_symlink() {
        let dir = TempDirGuard::new("tofu-ctx-sym-").expect("tempdir");
        let root = dir.path();
        let root_str = root.to_str().expect("utf8 path");
        fs::create_dir(root.join(".git")).expect("mkdir .git");
        let entries = vec![".tofu-cache/".to_owned()];

        let target = root.join("outside.txt");
        fs::write(&target, "keep\n").expect("write target");
        let gi = root.join(".gitignore");
        std::os::unix::fs::symlink(&target, &gi).expect("symlink .gitignore");
        assert_eq!(
            ensure_gitignored(root_str, &entries, "Tofu"),
            None,
            "symlink .gitignore must be rejected"
        );
        assert_eq!(fs::read_to_string(&target).expect("read target"), "keep\n");

        fs::remove_file(&gi).expect("remove symlink");
        let missing = root.join("never-created.txt");
        std::os::unix::fs::symlink(&missing, &gi).expect("dangling symlink");
        assert_eq!(
            ensure_gitignored(root_str, &entries, "Tofu"),
            None,
            "dangling symlink .gitignore must be rejected"
        );
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_gitignored_rejects_fifo_without_blocking() {
        let dir = TempDirGuard::new("tofu-ctx-fifo-").expect("tempdir");
        let root = dir.path();
        let root_str = root.to_str().expect("utf8 path");
        fs::create_dir(root.join(".git")).expect("mkdir .git");
        crate::fs_compat::make_fifo(&root.join(".gitignore"));
        assert_eq!(
            ensure_gitignored(root_str, &[".tofu-cache/".to_owned()], "Tofu"),
            None,
            "FIFO .gitignore must be rejected without blocking"
        );
    }
}
