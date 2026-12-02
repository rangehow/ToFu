//! Pure-Rust write-path containment, temp-scratch classification, same-repo
//! worktree detection, and modification attribution (`lib/project_mod/write_tools/_paths.py`).

use serde_json::{json, Value};
use std::fs;
use std::path::Path;

use crate::shlex_compat;

const FORBIDDEN_CREATE_ROOTS: &[&str] = &[
    "/",
    "/etc",
    "/usr",
    "/bin",
    "/sbin",
    "/boot",
    "/sys",
    "/proc",
    "/dev",
    "/var",
    "/lib",
    "/lib32",
    "/lib64",
    "/root",
    "C:\\",
    "C:\\Windows",
    "C:\\Program Files",
    "C:\\Program Files (x86)",
];

const FORBIDDEN_DESCENDANT_ROOTS: &[&str] = &[
    "/etc", "/usr", "/bin", "/sbin", "/boot", "/sys", "/proc", "/dev", "/lib", "/lib32", "/lib64",
];

fn strip_trailing_sep(p: &str) -> &str {
    if p.len() > 1 && !(p.len() == 3 && p.as_bytes()[1] == b':') {
        p.trim_end_matches('/')
    } else {
        p
    }
}

pub fn is_temp_path(abs_path: &str, temp_roots: &[String]) -> bool {
    if abs_path.is_empty() {
        return false;
    }
    let real = shlex_compat::posix_realpath(abs_path);
    for troot in temp_roots {
        let trimmed = troot.trim_end_matches('/');
        if real == *troot || (!trimmed.is_empty() && real.starts_with(&format!("{trimmed}/"))) {
            return true;
        }
    }
    false
}

pub fn is_forbidden_create_path(abs_path: &str, home: Option<&str>) -> bool {
    if abs_path.is_empty() {
        return true;
    }
    let p = if abs_path.starts_with("C:\\") || abs_path.starts_with("c:\\") {
        abs_path.to_owned()
    } else {
        shlex_compat::posix_normpath(abs_path)
    };
    let p_cmp = strip_trailing_sep(&p);
    for &forb in FORBIDDEN_CREATE_ROOTS {
        let forb_cmp = strip_trailing_sep(forb);
        if p_cmp == forb_cmp {
            return true;
        }
        if FORBIDDEN_DESCENDANT_ROOTS.contains(&forb) && p_cmp.starts_with(&format!("{forb}/")) {
            return true;
        }
    }
    if let Some(h) = home.filter(|s| !s.is_empty() && *s != "~") {
        let h_cmp = strip_trailing_sep(h);
        if p_cmp == h_cmp {
            return true;
        }
    }
    false
}

pub fn git_common_dir(checkout_path: &str) -> Option<String> {
    let dot_git = shlex_compat::posix_join(checkout_path, ".git");
    let dp = Path::new(&dot_git);
    if dp.is_dir() {
        return Some(shlex_compat::posix_realpath(checkout_path));
    }
    if !dp.is_file() {
        return None;
    }
    let text = fs::read_to_string(dp).ok()?;
    let line = text.lines().next().unwrap_or("").trim();
    let rest = line.strip_prefix("gitdir:")?.trim();
    let gitdir = if rest.starts_with('/') {
        rest.to_owned()
    } else {
        shlex_compat::posix_normpath(&shlex_compat::posix_join(checkout_path, rest))
    };
    let common_txt = fs::read_to_string(shlex_compat::posix_join(&gitdir, "commondir")).ok()?;
    let common = common_txt.lines().next().unwrap_or("").trim();
    if common.is_empty() {
        return None;
    }
    let main_git = shlex_compat::posix_realpath(&shlex_compat::posix_join(&gitdir, common));
    let backlink_txt = fs::read_to_string(shlex_compat::posix_join(&gitdir, "gitdir")).ok()?;
    let backlink = backlink_txt.lines().next().unwrap_or("").trim();
    if backlink.is_empty()
        || shlex_compat::posix_realpath(backlink) != shlex_compat::posix_realpath(&dot_git)
    {
        return None;
    }
    if !Path::new(&shlex_compat::posix_join(&main_git, "HEAD")).is_file()
        || !Path::new(&shlex_compat::posix_join(&main_git, "objects")).is_dir()
    {
        return None;
    }
    Some(shlex_compat::posix_dirname(&main_git).to_owned())
}

pub fn same_repo_checkout_root(anchor: Option<&str>, roots_snapshot: &[String]) -> Option<String> {
    let mut d = anchor?.to_owned();
    while !d.is_empty() && Path::new(&d).is_dir() {
        if let Some(common) = git_common_dir(&d) {
            for root_path in roots_snapshot {
                if let Some(root_common) = git_common_dir(root_path) {
                    if root_common == common {
                        return Some(d);
                    }
                }
            }
            return None;
        }
        let parent = shlex_compat::posix_dirname(&d).to_owned();
        if parent == d {
            break;
        }
        d = parent;
    }
    None
}

pub fn nearest_existing_dir(abs_path: &str) -> Option<String> {
    let mut d = shlex_compat::posix_dirname(abs_path).to_owned();
    while !d.is_empty() && !Path::new(&d).is_dir() {
        let parent = shlex_compat::posix_dirname(&d).to_owned();
        if parent == d {
            return None;
        }
        d = parent;
    }
    if d.is_empty() {
        None
    } else {
        Some(d)
    }
}

fn norm_root(root_path: &str) -> String {
    let norm = shlex_compat::posix_normpath(root_path);
    let trimmed = norm.trim_end_matches('/');
    if trimmed.is_empty() {
        norm
    } else {
        trimmed.to_owned()
    }
}

fn is_under(path: &str, root: &str) -> bool {
    if root == "/" {
        return path.starts_with('/');
    }
    path == root || path.starts_with(&format!("{root}/"))
}

pub fn classify_abs_write(
    abs_path: &str,
    roots_snapshot: &[String],
    temp_roots: &[String],
    home: Option<&str>,
) -> Value {
    for root_path in roots_snapshot {
        let nr = norm_root(root_path);
        if is_under(abs_path, &nr) {
            return json!({"kind": "in_root"});
        }
    }
    let anchor = nearest_existing_dir(abs_path);
    let checkout_root = same_repo_checkout_root(anchor.as_deref(), roots_snapshot);
    if is_temp_path(abs_path, temp_roots) && checkout_root.is_none() {
        return json!({"kind": "temp_scratch"});
    }
    let parent_dir = shlex_compat::posix_dirname(abs_path);
    if is_forbidden_create_path(abs_path, home) || is_forbidden_create_path(&parent_dir, home) {
        return json!({"kind": "forbidden"});
    }
    let eff_anchor = checkout_root.clone().or(anchor);
    if let Some(anc) = eff_anchor {
        if !is_forbidden_create_path(&anc, home) {
            if checkout_root.is_none() {
                return json!({"kind": "outside", "anchor": anc});
            }
            return json!({"kind": "worktree_register", "anchor": anc});
        }
    }
    json!({"kind": "unresolvable"})
}

pub fn mod_attribution(
    abs_target: &str,
    base: &str,
    rel_path: &str,
    roots_snapshot: &[String],
) -> (String, String) {
    let mut best_path: Option<String> = None;
    for root_path in roots_snapshot {
        let nr = norm_root(root_path);
        if is_under(abs_target, &nr)
            && best_path
                .as_ref()
                .map(|b| nr.len() > b.len())
                .unwrap_or(true)
        {
            best_path = Some(nr);
        }
    }
    if best_path.is_none() {
        best_path =
            same_repo_checkout_root(nearest_existing_dir(abs_target).as_deref(), roots_snapshot);
    }
    let Some(bp) = best_path else {
        return (base.to_owned(), rel_path.to_owned());
    };
    let rel = if abs_target == bp {
        ".".to_owned()
    } else if bp == "/" {
        abs_target.trim_start_matches('/').to_owned()
    } else if let Some(rest) = abs_target.strip_prefix(&format!("{bp}/")) {
        rest.to_owned()
    } else {
        // Fallback relative computation
        rel_path.to_owned()
    };
    (bp, rel)
}

pub fn should_record_modification(
    abs_target: &str,
    roots_snapshot: &[String],
    temp_roots: &[String],
) -> bool {
    if !is_temp_path(abs_target, temp_roots) {
        return true;
    }
    for root_path in roots_snapshot {
        let nr = norm_root(root_path);
        if is_under(abs_target, &nr) {
            return true;
        }
    }
    false
}
