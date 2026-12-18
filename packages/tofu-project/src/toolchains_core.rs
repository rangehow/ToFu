//! Pure-Rust persistent toolchain registry validation, loading, PATH application,
//! and status probing (`packages/tofu-project/src`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use crate::error::{ProjectError, ProjectResult};
use crate::shlex_compat;

pub const REGISTRY_FILENAME: &str = "tofu.toolchains.json";
const FIELDS: &[&str] = &[
    "description",
    "location",
    "path",
    "path_append",
    "env",
    "provides",
    "install",
];
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "VIRTUAL_ENV",
    "PYTHONHOME",
    "TOFU_DATA_DIR",
    "TOFU_TOOLCHAINS",
    "TOFU_TOOLCHAINS_MISSING",
];

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$").expect("tc name"))
}

fn env_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("tc env name"))
}

fn fail<T>(source: &str, message: &str) -> ProjectResult<T> {
    Err(ProjectError::ToolchainRegistry(format!(
        "{source}: {message}. Fix {REGISTRY_FILENAME} (see docs/PROJECT_TOOLCHAINS.md); \
         commands of this project refuse to start until it is valid."
    )))
}

fn py_repr(s: &str) -> String {
    if !s.contains('\'') {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("'{escaped}'")
    } else {
        format!("{s:?}")
    }
}

fn py_list_repr(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_repr(s)).collect();
    format!("[{}]", inner.join(", "))
}

pub fn is_temporary_location(path: &str, tmp_roots: &[String]) -> bool {
    let resolved = shlex_compat::posix_realpath(path);
    for root in tmp_roots {
        let r = root.trim_end_matches('/');
        if resolved == *root || (!r.is_empty() && resolved.starts_with(&format!("{r}/"))) {
            return true;
        }
    }
    false
}

fn relative_dirs(
    source: &str,
    name: &str,
    field: &str,
    value: &Value,
) -> ProjectResult<Vec<String>> {
    let Some(arr) = value.as_array() else {
        return fail(
            source,
            &format!("toolchain {name}: {field} must be a list of directory names under location"),
        );
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return fail(
                source,
                &format!(
                    "toolchain {name}: {field} must be a list of directory names under location"
                ),
            );
        };
        if s.trim().is_empty() {
            return fail(
                source,
                &format!(
                    "toolchain {name}: {field} must be a list of directory names under location"
                ),
            );
        }
        if s.starts_with('/') || s.replace('\\', "/").split('/').any(|p| p == "..") {
            return fail(
                source,
                &format!(
                    "toolchain {name}: {field} entry {} must be relative to location and stay inside it",
                    py_repr(s)
                ),
            );
        }
        out.push(s.trim().to_owned());
    }
    Ok(out)
}

pub fn parse_registry(
    document: &Value,
    source: &str,
    tmp_roots: &[String],
) -> ProjectResult<Value> {
    let Some(obj) = document.as_object() else {
        return fail(source, "the document must be an object with \"version\": 1");
    };
    let version_ok = obj
        .get("version")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        == Some(1);
    if !version_ok {
        return fail(source, "the document must be an object with \"version\": 1");
    }
    let unknown_top: Vec<String> = obj
        .keys()
        .filter(|k| k.as_str() != "version" && k.as_str() != "toolchains")
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !unknown_top.is_empty() {
        return fail(
            source,
            &format!("unknown top-level fields {}", py_list_repr(&unknown_top)),
        );
    }
    let Some(toolchains) = obj.get("toolchains").and_then(Value::as_object) else {
        return fail(
            source,
            "\"toolchains\" must be an object of name -> toolchain",
        );
    };
    let mut parsed = Map::new();
    for (name, spec_val) in toolchains {
        if !name_re().is_match(name) {
            return fail(
                source,
                &format!(
                    "toolchain name {} must match ^[A-Za-z0-9][A-Za-z0-9._-]{{0,63}}$",
                    py_repr(name)
                ),
            );
        }
        let Some(spec) = spec_val.as_object() else {
            return fail(source, &format!("toolchain {name} must be an object"));
        };
        let unknown: Vec<String> = spec
            .keys()
            .filter(|k| !FIELDS.contains(&k.as_str()))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !unknown.is_empty() {
            return fail(
                source,
                &format!(
                    "toolchain {name}: unknown fields {}",
                    py_list_repr(&unknown)
                ),
            );
        }
        let Some(raw_loc) = spec.get("location").and_then(Value::as_str) else {
            return fail(
                source,
                &format!(
                    "toolchain {name}: location must be an absolute path on persistent storage"
                ),
            );
        };
        if !raw_loc.starts_with('/') {
            return fail(
                source,
                &format!(
                    "toolchain {name}: location must be an absolute path on persistent storage"
                ),
            );
        }
        let location = shlex_compat::posix_normpath(raw_loc);
        if is_temporary_location(&location, tmp_roots) {
            return fail(
                source,
                &format!(
                    "toolchain {name}: location {location} is under a temporary root ({}), \
                     which is erased between hosts and tasks; install it on persistent storage instead",
                    tmp_roots.join(", ")
                ),
            );
        }
        let Some(install) = spec.get("install").and_then(Value::as_str) else {
            return fail(
                source,
                &format!(
                    "toolchain {name}: install must be the shell recipe that recreates location"
                ),
            );
        };
        if install.trim().is_empty() {
            return fail(
                source,
                &format!(
                    "toolchain {name}: install must be the shell recipe that recreates location"
                ),
            );
        }
        let default_env = json!({});
        let env_val = spec.get("env").unwrap_or(&default_env);
        let Some(env_obj) = env_val.as_object() else {
            return fail(
                source,
                &format!("toolchain {name}: env must map variable names to strings"),
            );
        };
        let mut resolved_env = Map::new();
        let mut reserved: BTreeSet<String> = BTreeSet::new();
        for (k, v) in env_obj {
            if !env_name_re().is_match(k) {
                return fail(
                    source,
                    &format!("toolchain {name}: env must map variable names to strings"),
                );
            }
            let Some(vs) = v.as_str() else {
                return fail(
                    source,
                    &format!("toolchain {name}: env must map variable names to strings"),
                );
            };
            if vs.contains('\0') {
                return fail(
                    source,
                    &format!("toolchain {name}: env must map variable names to strings"),
                );
            }
            if RESERVED_ENV.contains(&k.as_str()) {
                reserved.insert(k.clone());
            }
            resolved_env.insert(
                k.clone(),
                Value::String(vs.replace("{location}", &location)),
            );
        }
        if !reserved.is_empty() {
            let res_list: Vec<String> = reserved.into_iter().collect();
            return fail(
                source,
                &format!(
                    "toolchain {name}: env may not set {} (use path/path_append for PATH)",
                    py_list_repr(&res_list)
                ),
            );
        }
        let default_arr = json!([]);
        let prov_val = spec.get("provides").unwrap_or(&default_arr);
        let Some(prov_arr) = prov_val.as_array() else {
            return fail(
                source,
                &format!("toolchain {name}: provides must list executable names"),
            );
        };
        let mut provides = Vec::with_capacity(prov_arr.len());
        for item in prov_arr {
            let Some(s) = item.as_str() else {
                return fail(
                    source,
                    &format!("toolchain {name}: provides must list executable names"),
                );
            };
            if s.is_empty() || s.contains('/') {
                return fail(
                    source,
                    &format!("toolchain {name}: provides must list executable names"),
                );
            }
            provides.push(s.to_owned());
        }
        let description = match spec.get("description") {
            None => String::new(),
            Some(v) => match v.as_str() {
                Some(s) => s.to_owned(),
                None => {
                    return fail(
                        source,
                        &format!("toolchain {name}: description must be a string"),
                    )
                }
            },
        };
        let path_dirs = relative_dirs(
            source,
            name,
            "path",
            spec.get("path").unwrap_or(&default_arr),
        )?;
        let path_append_dirs = relative_dirs(
            source,
            name,
            "path_append",
            spec.get("path_append").unwrap_or(&default_arr),
        )?;
        parsed.insert(
            name.clone(),
            json!({
                "description": description,
                "location": location,
                "path": path_dirs,
                "path_append": path_append_dirs,
                "env": resolved_env,
                "provides": provides,
                "install": install,
            }),
        );
    }
    Ok(Value::Object(parsed))
}

pub fn load_registry(root: Option<&str>, tmp_roots: &[String]) -> ProjectResult<Option<Value>> {
    let Some(root) = root.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = shlex_compat::posix_join(root, REGISTRY_FILENAME);
    let text = match crate::fs_compat::read_regular_nofollow_bounded(
        Path::new(&path),
        tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES as u64,
    ) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                return Err(ProjectError::ToolchainRegistry(format!(
                    "{path}: cannot be read ({error})"
                )))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(ProjectError::ToolchainRegistry(format!(
                "{path}: cannot be read ({e})"
            )))
        }
    };
    let document: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return fail(&path, &format!("invalid JSON ({e})")),
    };
    Ok(Some(parse_registry(&document, &path, tmp_roots)?))
}

pub fn apply_project_toolchains(
    existing_path: Option<&str>,
    defpath: &str,
    root: Option<&str>,
    tmp_roots: &[String],
) -> ProjectResult<Option<Value>> {
    let Some(reg_val) = load_registry(root, tmp_roots)? else {
        return Ok(None);
    };
    let Some(reg) = reg_val.as_object() else {
        return Ok(None);
    };
    if reg.is_empty() {
        return Ok(None);
    }
    let mut prepend: Vec<String> = Vec::new();
    let mut append: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut env_updates = Map::new();
    for (name, spec_val) in reg {
        let loc = spec_val["location"].as_str().unwrap_or("");
        if !Path::new(loc).is_dir() {
            missing.push(name.clone());
            continue;
        }
        applied.push(name.clone());
        if let Some(arr) = spec_val["path"].as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    prepend.push(shlex_compat::posix_join(loc, s));
                }
            }
        }
        if let Some(arr) = spec_val["path_append"].as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    append.push(shlex_compat::posix_join(loc, s));
                }
            }
        }
        if let Some(env_obj) = spec_val["env"].as_object() {
            for (k, v) in env_obj {
                env_updates.insert(k.clone(), v.clone());
            }
        }
    }
    let existing = existing_path.unwrap_or(defpath);
    let mut seen: HashSet<String> = HashSet::new();
    let mut combined: Vec<String> = Vec::new();
    for item in prepend
        .into_iter()
        .chain(existing.split(':').map(|s| s.to_owned()))
        .chain(append)
    {
        if seen.insert(item.clone()) {
            combined.push(item);
        }
    }
    env_updates.insert("PATH".into(), Value::String(combined.join(":")));
    env_updates.insert("TOFU_TOOLCHAINS".into(), Value::String(applied.join(",")));
    let remove_missing = missing.is_empty();
    if !missing.is_empty() {
        env_updates.insert(
            "TOFU_TOOLCHAINS_MISSING".into(),
            Value::String(missing.join(",")),
        );
    }
    Ok(Some(json!({
        "env_updates": env_updates,
        "remove_missing": remove_missing,
        "missing": missing,
    })))
}

pub fn missing_toolchain_notices(missing_names: Option<&str>, exit_code: i64) -> Vec<String> {
    if exit_code != 127 {
        return Vec::new();
    }
    let Some(names) = missing_names.filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    names
        .split(',')
        .map(|name| {
            format!(
                "toolchain {name} declared in {REGISTRY_FILENAME} is not installed at its location, so its \
                 programs are not on PATH; run its toolchains.{name}.install recipe from that file with \
                 TOOLCHAIN_LOCATION set to its location (on persistent storage, never /tmp), then rerun"
            )
        })
        .collect()
}

fn which_in_dirs(program: &str, dirs: &[String]) -> Option<String> {
    for dir in dirs {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(program);
        if crate::fs_compat::is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
        #[cfg(windows)]
        if candidate.extension().is_none() {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with_ext = candidate.with_extension(ext);
                if crate::fs_compat::is_executable_file(&with_ext) {
                    return Some(with_ext.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

pub fn status(root: &str, tmp_roots: &[String]) -> ProjectResult<Vec<Value>> {
    let reg_val = load_registry(Some(root), tmp_roots)?.unwrap_or_else(|| json!({}));
    let Some(reg) = reg_val.as_object() else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for (name, spec) in reg {
        let loc = spec["location"].as_str().unwrap_or("");
        let mut dirs = Vec::new();
        for field in ["path", "path_append"] {
            if let Some(arr) = spec[field].as_array() {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        dirs.push(shlex_compat::posix_join(loc, s));
                    }
                }
            }
        }
        let mut provides = Map::new();
        if let Some(arr) = spec["provides"].as_array() {
            for item in arr {
                if let Some(prog) = item.as_str() {
                    let found = which_in_dirs(prog, &dirs)
                        .map(Value::String)
                        .unwrap_or(Value::Null);
                    provides.insert(prog.to_owned(), found);
                }
            }
        }
        rows.push(json!({
            "name": name,
            "location": loc,
            "installed": Path::new(loc).is_dir(),
            "provides": provides,
        }));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn validates_toolchain_registry() {
        let doc = json!({
            "version": 1,
            "toolchains": {
                "texlive": {
                    "location": "/opt/texlive",
                    "path": ["bin/x86_64-linux"],
                    "env": {"TEXBIN": "{location}/bin"},
                    "provides": ["pdflatex"],
                    "install": "echo install"
                }
            }
        });
        let parsed = parse_registry(&doc, "tofu.toolchains.json", &["/tmp".into()]).unwrap();
        assert_eq!(parsed["texlive"]["env"]["TEXBIN"], "/opt/texlive/bin");

        let bad = json!({
            "version": 1,
            "toolchains": {
                "bad": {"location": "/tmp/tc", "install": "true"}
            }
        });
        let bad_err = parse_registry(&bad, "tofu.toolchains.json", &["/tmp".into()])
            .expect_err("toolchain inside disallowed /tmp root must be rejected");
        assert!(
            matches!(bad_err, ProjectError::ToolchainRegistry(ref msg) if !msg.is_empty()),
            "unexpected error: {bad_err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn registry_loader_rejects_symlink_fifo_and_oversize_files() {
        use crate::fs_compat::make_fifo;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;
        use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

        fn run_without_blocking<T: Send + 'static>(
            label: &str,
            fifo: &Path,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(f());
            });
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(value) => value,
                Err(_) => {
                    let _ = fs::OpenOptions::new().write(true).open(fifo);
                    panic!("{label} blocked on FIFO {}", fifo.display());
                }
            }
        }

        let dir = crate::tempdir_guard::TempDirGuard::new("tofu-toolchains-nofollow-").unwrap();
        let root = dir.path();
        let root_str = root.to_str().unwrap();
        let registry = root.join(REGISTRY_FILENAME);
        let valid = br#"{"version":1,"toolchains":{}}"#;
        let target = dir.path().join("valid-registry.json");
        fs::write(&target, valid).unwrap();

        symlink(&target, &registry).unwrap();
        let err = load_registry(Some(root_str), &[])
            .expect_err("symlinked toolchain registry must be rejected");
        assert!(
            matches!(err, ProjectError::ToolchainRegistry(ref msg) if msg.contains("cannot be read")),
            "{err:?}"
        );
        fs::remove_file(&registry).unwrap();

        make_fifo(&registry);
        let root_fifo = root_str.to_owned();
        let fifo_path = registry.clone();
        let result = run_without_blocking("toolchain registry FIFO", &fifo_path, move || {
            load_registry(Some(&root_fifo), &[]).is_err()
        });
        assert!(result);
        fs::remove_file(&registry).unwrap();

        let file = fs::File::create(&registry).unwrap();
        file.set_len(MAX_FRAME_BODY_BYTES as u64 + 1).unwrap();
        drop(file);
        let err = load_registry(Some(root_str), &[])
            .expect_err("oversized toolchain registry must be rejected");
        assert!(
            matches!(err, ProjectError::ToolchainRegistry(ref msg) if msg.contains("exceeds maximum size")),
            "{err:?}"
        );
        fs::remove_file(&registry).unwrap();

        fs::write(&registry, valid).unwrap();
        let loaded = load_registry(Some(root_str), &[]).expect("valid registry loads");
        assert!(loaded.is_some());
    }
}
