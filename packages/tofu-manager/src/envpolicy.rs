//! Launch-environment admission shared with `server_manager`.
//!
//! `.env` parsing and atomic updates follow `tofu_dotenv`; the production guard
//! follows `production_server_environment_error`. The allow-list of forwardable
//! keys (`SERVER_ENV_KEYS`) is defined alongside the resource contract in
//! [`crate::resource_policy`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

pub type Env = BTreeMap<String, String>;

pub const DEFAULT_SERVER_PORT: u16 = 15000;
const MAX_DOTENV_BYTES: u64 = 256 * 1024;
const DATA_LOCATION_ENV_KEYS: [&str; 3] = ["TOFU_DATA_DIR", "XDG_DATA_HOME", "LOCALAPPDATA"];
const PYTEST_CONTEXT_ENV_KEYS: [&str; 2] = ["PYTEST_CURRENT_TEST", "TOFU_PYTEST_RUN_ROOT"];

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `tofu_dotenv.parse_dotenv`.
pub fn parse_dotenv(text: &str) -> Env {
    let mut values = Env::new();
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if !valid_name(name) {
            continue;
        }
        let value = value.trim().trim_matches('"').trim_matches('\'');
        values.insert(name.to_owned(), value.to_owned());
    }
    values
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DotenvWitness {
    dev: u64,
    ino: u64,
    size: u64,
    modified: SystemTime,
}

fn dotenv_witness(metadata: &fs::Metadata) -> Option<DotenvWitness> {
    #[cfg(unix)]
    let (dev, ino) = (metadata.dev(), metadata.ino());
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    Some(DotenvWitness {
        dev,
        ino,
        size: metadata.len(),
        modified: metadata.modified().ok()?,
    })
}

fn dotenv_cache() -> &'static Mutex<HashMap<PathBuf, (DotenvWitness, Env)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (DotenvWitness, Env)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn invalidate_dotenv_cache(path: &Path) {
    dotenv_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
}

/// `tofu_dotenv.read_dotenv_values`; `Err` carries the warning text.
/// Cached by exact file witness `(dev, ino, size, mtime)` so periodic 5s
/// reconciliation ticks never re-open or re-parse an unchanged `.env`.
pub fn read_dotenv(path: &Path) -> Result<Env, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            invalidate_dotenv_cache(path);
            return Ok(Env::new());
        }
        Err(error) => return Err(error.to_string()),
    };
    if metadata.file_type().is_symlink() {
        invalidate_dotenv_cache(path);
        return Err(format!(
            "{}: refusing to read symlinked .env",
            path.display()
        ));
    }
    if !metadata.file_type().is_file() {
        invalidate_dotenv_cache(path);
        return Err(format!("{}: .env is not a regular file", path.display()));
    }
    if metadata.len() > MAX_DOTENV_BYTES {
        invalidate_dotenv_cache(path);
        return Err(format!(
            "{}: .env exceeds the {MAX_DOTENV_BYTES}-byte limit",
            path.display()
        ));
    }
    if let Some(w) = dotenv_witness(&metadata) {
        let guard = dotenv_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_witness, cached_env)) = guard.get(path) {
            if *cached_witness == w {
                return Ok(cached_env.clone());
            }
        }
    }
    let (bytes, _file, opened_metadata) =
        match crate::json::read_regular_nofollow_bounded_file(path, MAX_DOTENV_BYTES) {
            Ok(result) => result,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                invalidate_dotenv_cache(path);
                return Ok(Env::new());
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                invalidate_dotenv_cache(path);
                return Err(format!(
                    "{}: .env exceeds the {MAX_DOTENV_BYTES}-byte limit",
                    path.display()
                ));
            }
            Err(error) => {
                invalidate_dotenv_cache(path);
                return Err(error.to_string());
            }
        };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{}: .env must be valid UTF-8", path.display()))?;
    let parsed = parse_dotenv(&text);
    if let Some(w) = dotenv_witness(&opened_metadata) {
        dotenv_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), (w, parsed.clone()));
    }
    Ok(parsed)
}

fn has_forbidden_dotenv_char(value: &str) -> bool {
    value.chars().any(|ch| {
        matches!(
            ch,
            '\0' | '\r'
                | '\n'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    })
}

/// Exact port of `tofu_dotenv.update_dotenv_file`.
pub fn update_dotenv_file(path: &Path, updates: &Env, remove: &[&str]) -> Result<(), String> {
    for (name, value) in updates {
        if !valid_name(name)
            || has_forbidden_dotenv_char(value)
            || parse_dotenv(&format!("{name}={value}")).get(name) != Some(value)
        {
            return Err("Configuration value cannot round-trip through dotenv".into());
        }
    }
    let (raw, existing_file) =
        match crate::json::read_regular_nofollow_bounded_file(path, MAX_DOTENV_BYTES) {
            Ok((bytes, file, _metadata)) => (bytes, Some(file)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                return Err(".env exceeds its size budget".into());
            }
            Err(err) if crate::json::is_symlink_open_error(&err) => {
                return Err("Refusing to rewrite a symlinked .env".into());
            }
            Err(err) => return Err(err.to_string()),
        };
    let existing = String::from_utf8(raw.clone())
        .map_err(|_| format!("{}: .env must be valid UTF-8", path.display()))?;
    let mut keys: BTreeSet<&str> = updates.keys().map(String::as_str).collect();
    for key in remove {
        keys.insert(*key);
    }
    let mut text = String::new();
    for line in existing.split_inclusive('\n') {
        let parsed = parse_dotenv(line);
        if parsed.keys().any(|k| keys.contains(k.as_str())) {
            continue;
        }
        text.push_str(line);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for (name, value) in updates {
        text.push_str(name);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    let encoded = text.into_bytes();
    if encoded.len() as u64 > MAX_DOTENV_BYTES {
        return Err(".env exceeds its size budget".into());
    }
    if encoded == raw {
        if let Some(file) = existing_file {
            #[cfg(unix)]
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            #[cfg(not(unix))]
            let _ = file;
            return Ok(());
        }
    }
    drop(existing_file);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (mut file, temporary) =
        crate::json::create_unique_temp_file(parent, "env", 0o600).map_err(|e| e.to_string())?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(&encoded)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&temporary);
    } else {
        invalidate_dotenv_cache(path);
    }
    write_res.map_err(|e| e.to_string())
}

fn lexical_absolute(project: &Path, raw: &str) -> PathBuf {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest)
    } else {
        PathBuf::from(raw)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        project.join(expanded)
    };
    std::fs::canonicalize(&joined)
        .map(crate::win32::normalize_path)
        .unwrap_or_else(|_| {
            let mut out = PathBuf::new();
            for component in joined.components() {
                match component {
                    Component::ParentDir => {
                        out.pop();
                    }
                    Component::CurDir => {}
                    other => out.push(other),
                }
            }
            out
        })
}

/// `_path_is_pytest_owned`.
pub fn path_is_pytest_owned(raw: &str, project: &Path) -> bool {
    let value = raw.trim();
    if value.is_empty() {
        return false;
    }
    let resolved = lexical_absolute(project, value);
    resolved.components().any(|component| {
        let part = component.as_os_str().to_string_lossy();
        part.starts_with("tofu-pytest-runs-")
            || part.starts_with("tofu-test-data-")
            || part.starts_with("tofu-test-storage-")
            || part.starts_with("pytest-of-")
            || (part.starts_with("pytest-")
                && part.len() > 7
                && part[7..].chars().all(|c| c.is_ascii_digit()))
            || (part.starts_with("popen-gw")
                && part.len() > 8
                && part[8..].chars().all(|c| c.is_ascii_digit()))
    })
}

/// `production_server_environment_error`.
pub fn production_environment_error(project: &Path, environment: &Env) -> String {
    if path_is_pytest_owned(&project.to_string_lossy(), project) {
        return String::new();
    }
    for key in DATA_LOCATION_ENV_KEYS {
        if path_is_pytest_owned(
            environment.get(key).map(String::as_str).unwrap_or(""),
            project,
        ) {
            return format!(
                "production lifecycle refused: {key} points into pytest-owned temporary storage"
            );
        }
    }
    for key in PYTEST_CONTEXT_ENV_KEYS {
        if !environment
            .get(key)
            .map(|v| v.trim())
            .unwrap_or("")
            .is_empty()
        {
            return format!("production lifecycle refused: inherited pytest context ({key})");
        }
    }
    if environment.get("TOFU_TESTING").map(|v| v.trim()) == Some("1") {
        return "production lifecycle refused: inherited pytest context (TOFU_TESTING)".to_owned();
    }
    String::new()
}

/// The keys `_identity_error` reads from a live worker's environment.
pub fn identity_environment_keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = DATA_LOCATION_ENV_KEYS.to_vec();
    keys.extend(PYTEST_CONTEXT_ENV_KEYS);
    keys.push("TOFU_TESTING");
    keys
}

pub fn valid_port(raw: &str) -> Option<u16> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|port| (1..=65535).contains(port))
        .map(|p| p as u16)
}

/// The final native listener overrides legacy flags in `server_binary::serve_argv`.
/// Keep its position so adoption can update the same argument for the next restart.
pub(crate) fn native_listener(args: &[String]) -> Option<(usize, SocketAddr)> {
    let index = args.iter().rposition(|arg| arg == "--listen")? + 1;
    let address = args.get(index)?.trim().parse::<SocketAddr>().ok()?;
    // Port zero requests an ephemeral bind and doesn't identify a live port.
    (address.port() != 0).then_some((index, address))
}

/// As in server_binary::listen, a later legacy port supersedes an earlier one.
pub(crate) fn legacy_port(args: &[String]) -> Option<(usize, u16)> {
    args.iter().enumerate().rev().find_map(|(index, arg)| {
        let value = if arg == "--port" {
            args.get(index + 1)?.as_str()
        } else {
            arg.strip_prefix("--port=")?
        };
        Some((index, valid_port(value)?))
    })
}

pub fn explicit_server_port(args: &[String]) -> Option<u16> {
    native_listener(args)
        .map(|(_, address)| address.port())
        .or_else(|| legacy_port(args).map(|(_, port)| port))
}

/// `_server_port`.
pub fn server_port(args: &[String], environment: &Env) -> u16 {
    explicit_server_port(args)
        .or_else(|| environment.get("PORT").and_then(|value| valid_port(value)))
        .unwrap_or(DEFAULT_SERVER_PORT)
}

/// `_operator_overrides`.
pub fn operator_overrides(server_env: &Env, project_environment: &Env) -> Env {
    server_env
        .iter()
        .filter(|(key, value)| project_environment.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

const FNM_MULTISHELLS_SEGMENT: &str = "fnm_multishells";

/// Non-secret toolchain directory env vars consulted when repairing an
/// inherited daemon `PATH` (matches `packages/tofu-agent-runtime/src/process.rs`).
pub const TOOLCHAIN_ENV_VARS: &[&str] = &[
    "XDG_DATA_HOME",
    "FNM_DIR",
    "NVM_DIR",
    "PNPM_HOME",
    "VOLTA_HOME",
    "BUN_INSTALL",
];

fn env_dir<'a>(env: &'a Env, key: &str) -> Option<&'a Path> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(Path::new)
}

fn stable_toolchain_bin_dirs(env: &Env) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let home = env_dir(env, "HOME");
    let xdg_data = env_dir(env, "XDG_DATA_HOME");
    if let Some(h) = home {
        candidates.push(h.join(".local/bin"));
    }
    if let Some(fnm) = env_dir(env, "FNM_DIR") {
        candidates.push(fnm.join("aliases/default/bin"));
    }
    if let Some(xdg) = xdg_data {
        candidates.push(xdg.join("fnm/aliases/default/bin"));
    }
    if let Some(h) = home {
        candidates.push(h.join(".local/share/fnm/aliases/default/bin"));
        candidates.push(h.join(".fnm/aliases/default/bin"));
    }
    if let Some(pnpm) = env_dir(env, "PNPM_HOME") {
        candidates.push(pnpm.to_path_buf());
    }
    if let Some(xdg) = xdg_data {
        candidates.push(xdg.join("pnpm"));
    }
    if let Some(h) = home {
        candidates.push(h.join(".local/share/pnpm"));
    }
    if let Some(nvm) = env_dir(env, "NVM_DIR") {
        candidates.push(nvm.join("current/bin"));
    } else if let Some(h) = home {
        candidates.push(h.join(".nvm/current/bin"));
    }
    if let Some(volta) = env_dir(env, "VOLTA_HOME") {
        candidates.push(volta.join("bin"));
    } else if let Some(h) = home {
        candidates.push(h.join(".volta/bin"));
    }
    if let Some(h) = home {
        candidates.push(h.join(".npm-global/bin"));
        candidates.push(h.join(".opencode/bin"));
    }
    if let Some(bun) = env_dir(env, "BUN_INSTALL") {
        candidates.push(bun.join("bin"));
    } else if let Some(h) = home {
        candidates.push(h.join(".bun/bin"));
    }
    candidates
}

/// Sanitize a `PATH` string against `env`:
/// - drops any segment containing `fnm_multishells` whose path does not exist,
/// - preserves live/other segments while deduplicating in first-seen order,
/// - appends standard stable user/toolchain `bin` directories (derived strictly
///   from `HOME` and [`TOOLCHAIN_ENV_VARS`]) only when they exist as directories.
pub fn sanitize_path(raw_path: Option<&str>, env: &Env) -> Option<String> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    if let Some(raw) = raw_path {
        for segment in std::env::split_paths(raw) {
            if segment.as_os_str().is_empty() {
                continue;
            }
            if segment.to_string_lossy().contains(FNM_MULTISHELLS_SEGMENT) && !segment.exists() {
                continue;
            }
            if seen.insert(segment.clone()) {
                out.push(segment);
            }
        }
    }
    for dir in stable_toolchain_bin_dirs(env) {
        if dir.is_dir() && seen.insert(dir.clone()) {
            out.push(dir);
        }
    }
    if raw_path.is_none() && out.is_empty() {
        return None;
    }
    std::env::join_paths(&out)
        .ok()
        .map(|joined| joined.to_string_lossy().into_owned())
}

pub fn sanitize_environment_path(env: &mut Env) {
    let sanitized = sanitize_path(env.get("PATH").map(String::as_str), env);
    if let Some(path) = sanitized {
        env.insert("PATH".to_owned(), path);
    }
}

pub fn process_environment() -> Env {
    let mut env: Env = std::env::vars_os()
        .map(|(key, value)| {
            let mut key = key.to_string_lossy().into_owned();
            // Windows environment names are case-insensitive; store one
            // canonical uppercase key so map lookups below (`PATH`,
            // `LOCALAPPDATA`, `TOFU_*`) see values such as `Path`.
            if cfg!(windows) {
                key.make_ascii_uppercase();
            }
            (key, value.to_string_lossy().into_owned())
        })
        .collect();
    sanitize_environment_path(&mut env);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_follows_the_canonical_parser() {
        let parsed =
            parse_dotenv("\u{feff}A=1\n# c\nB = \"two\" \nbad-name=3\nC='x#y'\nnoassign\nA=4\n");
        assert_eq!(parsed.get("A").unwrap(), "4");
        assert_eq!(parsed.get("B").unwrap(), "two");
        assert_eq!(parsed.get("C").unwrap(), "x#y");
        assert!(!parsed.contains_key("bad-name"));
    }

    #[test]
    fn production_checkout_refuses_pytest_storage_and_context() {
        let project = Path::new("/srv/tofu");
        let mut env = Env::new();
        assert_eq!(production_environment_error(project, &env), "");
        env.insert(
            "TOFU_DATA_DIR".into(),
            "/tmp/pytest-of-me/pytest-3/data".into(),
        );
        assert!(production_environment_error(project, &env).contains("TOFU_DATA_DIR points into"));
        let mut env = Env::new();
        env.insert("PYTEST_CURRENT_TEST".into(), "x".into());
        assert!(production_environment_error(project, &env).contains("PYTEST_CURRENT_TEST"));
        let test_project = Path::new("/tmp/pytest-of-me/pytest-3/project");
        assert_eq!(production_environment_error(test_project, &env), "");
    }

    #[test]
    fn port_precedence_is_argument_then_environment_then_default() {
        let mut env = Env::new();
        env.insert("PORT".into(), "16000".into());
        assert_eq!(server_port(&["--port".into(), "17000".into()], &env), 17000);
        assert_eq!(server_port(&["--port=18000".into()], &env), 18000);
        for address in ["127.0.0.1:0", "bad-address"] {
            assert_eq!(
                explicit_server_port(&["--listen".into(), address.into()]),
                None
            );
        }
        assert_eq!(server_port(&[], &env), 16000);
        assert_eq!(server_port(&[], &Env::new()), DEFAULT_SERVER_PORT);
    }

    #[test]
    fn read_dotenv_caches_by_exact_file_witness_and_invalidates_on_change_or_delete() {
        let dir =
            std::env::temp_dir().join(format!("tofu-dotenv-witness-cache-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let env_path = dir.join(".env");
        fs::write(&env_path, "PORT=15100\n").unwrap();

        let first = read_dotenv(&env_path).unwrap();
        assert_eq!(first.get("PORT").map(String::as_str), Some("15100"));
        assert!(dotenv_cache().lock().unwrap().contains_key(&env_path));

        // Update via atomic helper invalidates immediately (even within the same mtime tick).
        let mut updates = Env::new();
        updates.insert("PORT".into(), "15200".into());
        update_dotenv_file(&env_path, &updates, &[]).unwrap();
        let second = read_dotenv(&env_path).unwrap();
        assert_eq!(second.get("PORT").map(String::as_str), Some("15200"));

        // Deleting .env invalidates the cache and returns empty Env.
        fs::remove_file(&env_path).unwrap();
        let third = read_dotenv(&env_path).unwrap();
        assert!(third.is_empty());
        assert!(!dotenv_cache().lock().unwrap().contains_key(&env_path));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_path_drops_dead_fnm_multishells_preserves_live_dedupes_and_appends_existing_stable_dirs(
    ) {
        let root = std::env::temp_dir().join(format!("tofu-sanitize-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let fnm_dir = root.join("custom-fnm");
        let live_multishell = root.join("run/fnm_multishells/live_123/bin");
        let dead_multishell = root.join("run/fnm_multishells/dead_999/bin");
        let custom_bin = root.join("custom/bin");
        let local_bin = home.join(".local/bin");
        let fnm_default = fnm_dir.join("aliases/default/bin");
        let pnpm_bin = home.join(".local/share/pnpm");
        let opencode_bin = home.join(".opencode/bin");
        let bun_bin = home.join(".bun/bin");

        for dir in [
            &live_multishell,
            &custom_bin,
            &local_bin,
            &fnm_default,
            &pnpm_bin,
            &opencode_bin,
            &bun_bin,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        // Leave dead_multishell, .nvm/current/bin, .volta/bin, .npm-global/bin absent.

        let mut env = Env::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());
        env.insert("FNM_DIR".into(), fnm_dir.to_string_lossy().into_owned());
        let raw = std::env::join_paths([
            &dead_multishell,
            &custom_bin,
            &local_bin,
            &custom_bin,
            &live_multishell,
            &dead_multishell,
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();
        env.insert("PATH".into(), raw);

        sanitize_environment_path(&mut env);
        let result: Vec<PathBuf> = std::env::split_paths(env.get("PATH").unwrap()).collect();

        assert!(!result.contains(&dead_multishell));
        assert_eq!(result[0], custom_bin);
        assert_eq!(result[1], local_bin);
        assert_eq!(result[2], live_multishell);
        assert_eq!(result.iter().filter(|p| *p == &custom_bin).count(), 1);
        assert_eq!(result.iter().filter(|p| *p == &local_bin).count(), 1);
        assert!(result.contains(&fnm_default));
        assert!(result.contains(&pnpm_bin));
        assert!(result.contains(&opencode_bin));
        assert!(result.contains(&bun_bin));
        assert!(!result.contains(&home.join(".nvm/current/bin")));
        assert!(!result.contains(&home.join(".volta/bin")));
        assert!(!result.contains(&home.join(".npm-global/bin")));

        // Missing PATH with no existing toolchain dirs stays None.
        let mut empty_env = Env::new();
        empty_env.insert(
            "HOME".into(),
            root.join("no-home").to_string_lossy().into_owned(),
        );
        assert_eq!(sanitize_path(None, &empty_env), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
    }

    #[cfg(unix)]
    fn run_without_blocking<T, F>(fifo: &Path, work: F) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(err) => {
                let _ = std::fs::OpenOptions::new().write(true).open(fifo);
                let _ = handle.join();
                panic!("operation blocked on FIFO {}: {err}", fifo.display());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_and_update_dotenv_reject_symlink_fifo_oversized_and_cached_symlink_swap() {
        let dir =
            std::env::temp_dir().join(format!("tofu-dotenv-hardening-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Cache miss on symlink is rejected.
        let secret = dir.join("secret.env");
        fs::write(&secret, "SECRET=top\n").unwrap();
        let link = dir.join("link.env");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert!(read_dotenv(&link).is_err());

        // update_dotenv_file rejects symlink without modifying target.
        let mut updates = Env::new();
        updates.insert("A".into(), "1".into());
        assert_eq!(
            update_dotenv_file(&link, &updates, &[]).unwrap_err(),
            "Refusing to rewrite a symlinked .env"
        );
        assert_eq!(fs::read_to_string(&secret).unwrap(), "SECRET=top\n");

        // Cache hit fast path rejects a cached file moved aside and replaced with a symlink
        // pointing at the exact same inode.
        let cached = dir.join("cached.env");
        let relocated = dir.join("relocated.env");
        fs::write(&cached, "PORT=15000\n").unwrap();
        assert_eq!(
            read_dotenv(&cached)
                .unwrap()
                .get("PORT")
                .map(String::as_str),
            Some("15000")
        );
        fs::rename(&cached, &relocated).unwrap();
        std::os::unix::fs::symlink(&relocated, &cached).unwrap();
        assert!(read_dotenv(&cached).is_err());
        assert!(!dotenv_cache().lock().unwrap().contains_key(&cached));

        // FIFO is rejected without blocking for both read and update.
        let fifo = dir.join("pipe.env");
        make_fifo(&fifo);
        let fifo_read = fifo.clone();
        assert!(run_without_blocking(&fifo, move || read_dotenv(&fifo_read)).is_err());
        let fifo_update = fifo.clone();
        assert!(run_without_blocking(&fifo, move || update_dotenv_file(
            &fifo_update,
            &Env::new(),
            &[]
        ))
        .is_err());

        // Directory is rejected for both read and update.
        let subdir = dir.join("dir.env");
        fs::create_dir(&subdir).unwrap();
        assert!(read_dotenv(&subdir).is_err());
        assert!(update_dotenv_file(&subdir, &Env::new(), &[]).is_err());

        // Oversized (> MAX_DOTENV_BYTES) is rejected; exact limit is readable.
        let oversized = dir.join("big.env");
        let mut big = vec![b'#'; MAX_DOTENV_BYTES as usize];
        big.push(b'\n');
        fs::write(&oversized, &big).unwrap();
        assert!(read_dotenv(&oversized).unwrap_err().contains("limit"));
        assert_eq!(
            update_dotenv_file(&oversized, &updates, &[]).unwrap_err(),
            ".env exceeds its size budget"
        );

        let exact = dir.join("exact.env");
        let mut exact_bytes = b"OK=yes\n".to_vec();
        exact_bytes.resize(MAX_DOTENV_BYTES as usize, b' ');
        fs::write(&exact, &exact_bytes).unwrap();
        assert_eq!(
            read_dotenv(&exact).unwrap().get("OK").map(String::as_str),
            Some("yes")
        );

        // Normal update and no-op update tightening mode to 0o600.
        let normal = dir.join("normal.env");
        assert!(read_dotenv(&normal).unwrap().is_empty());
        update_dotenv_file(&normal, &updates, &[]).unwrap();
        assert_eq!(fs::read_to_string(&normal).unwrap(), "A=1\n");
        assert_eq!(
            fs::symlink_metadata(&normal).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&normal, fs::Permissions::from_mode(0o644)).unwrap();
        update_dotenv_file(&normal, &updates, &[]).unwrap();
        assert_eq!(
            fs::symlink_metadata(&normal).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
