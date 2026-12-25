use crate::write_executable;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::config::*;
use super::quiescence_policy::*;
use super::quiescence_probe::*;
use super::reload::*;
use super::wire::*;

use super::*;

#[test]
fn supervisor_port_parses_the_effective_environment_value() {
    assert_eq!(parse_supervisor_port(None), DEFAULT_PORT);
    assert_eq!(parse_supervisor_port(Some("")), DEFAULT_PORT);
    assert_eq!(parse_supervisor_port(Some("0")), DEFAULT_PORT);
    assert_eq!(parse_supervisor_port(Some("not-a-port")), DEFAULT_PORT);
    assert_eq!(parse_supervisor_port(Some(" 18001 ")), 18001);
}

#[test]
fn reload_notices_a_new_binary_even_when_source_fingerprint_is_unchanged() {
    let root =
        std::env::temp_dir().join(format!("tofu-manager-reload-image-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let config = Config {
        source_root: root.clone(),
        allowlist: BTreeSet::new(),
        host: "127.0.0.1".into(),
        port: 0,
        owner_pid: None,
    };
    let mut server = Server::new(config).unwrap();
    let instance = Arc::get_mut(&mut server).unwrap();
    instance.executable = root.join("tofu-manager");
    std::fs::write(&instance.executable, b"loaded image").unwrap();
    instance.binary_sha256 = crate::certification::sha256_file(&instance.executable).unwrap();
    let payload = json!({"expectedFingerprint": instance.source_fingerprint});
    let (status, unchanged) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 200);
    assert_eq!(unchanged["reloading"], false);
    let write_candidate = |digest: &str| {
        write_executable(
            &server.executable,
            &format!("#!/bin/sh\nprintf '%s\\n' '{digest}'\n"),
        );
    };
    write_candidate(&"0".repeat(64));
    let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 409, "{refused}");
    assert!(server.reload_request().is_none());
    write_candidate(&server.source_fingerprint);
    let (status, changed) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 202);
    assert_eq!(changed["reloading"], true);
    assert_ne!(changed["binarySha256"], unchanged["binarySha256"]);
    assert_eq!(
        server.reload_request().unwrap()["binarySha256"],
        changed["binarySha256"]
    );
    let replacement = root.join("other-image");
    std::fs::write(&replacement, b"another publication").unwrap();
    std::fs::rename(replacement, &server.executable).unwrap();
    let (_, pinned) = server.pending_exec().unwrap();
    assert_eq!(
        changed["binarySha256"],
        crate::certification::sha256_file(&pinned).unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn reload_follows_rotated_manager_current_symlink() {
    use std::os::unix::fs::symlink;
    let root = std::env::temp_dir().join(format!(
        "tofu-manager-reload-symlink-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let old_dir = root.join("data/releases/manager/old");
    let new_dir = root.join("data/releases/manager/new");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    let old_bin = old_dir.join("tofu-manager");
    let new_bin = new_dir.join("tofu-manager");
    write_executable(&old_bin, "#!/bin/sh\necho old\n");

    let config = Config {
        source_root: root.clone(),
        allowlist: BTreeSet::new(),
        host: "127.0.0.1".into(),
        port: 0,
        owner_pid: None,
    };
    let mut server = Server::new(config).unwrap();
    let instance = Arc::get_mut(&mut server).unwrap();
    // Simulate Linux /proc/self/exe having dereferenced the old symlink target.
    instance.executable = old_bin.clone();
    instance.binary_sha256 = crate::certification::sha256_file(&old_bin).unwrap();

    let fp = server.source_fingerprint.clone();
    write_candidate(&new_bin, &fp);
    symlink(&new_dir, root.join("data/releases/manager-current")).unwrap();

    let payload = json!({"expectedFingerprint": fp});
    let (status, resp) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 202, "{resp}");
    assert_eq!(resp["reloading"], true);
    assert_eq!(
        resp["binarySha256"],
        crate::certification::sha256_file(&new_bin).unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn reload_selects_matching_target_release_when_manager_current_is_stale() {
    let root = std::env::temp_dir().join(format!(
        "tofu-manager-reload-stale-release-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let published_dir = root.join("data/releases/manager-current");
    let target_release = root.join("target/release");
    std::fs::create_dir_all(&published_dir).unwrap();
    std::fs::create_dir_all(&target_release).unwrap();

    let stale_fp = "a".repeat(64);
    let published_bin = published_dir.join("tofu-manager");
    write_candidate(&published_bin, &stale_fp);

    let config = Config {
        source_root: root.clone(),
        allowlist: BTreeSet::new(),
        host: "127.0.0.1".into(),
        port: 0,
        owner_pid: None,
    };
    let mut server = Server::new(config).unwrap();
    let instance = Arc::get_mut(&mut server).unwrap();
    let expected_fp = instance.source_fingerprint.clone();
    instance.executable = published_bin.clone();
    instance.binary_sha256 = crate::certification::sha256_file(&published_bin).unwrap();
    instance.source_fingerprint = stale_fp.clone();

    // With only a stale published release and a stale target/release binary,
    // POST /reload must still refuse with 409.
    let built_bin = target_release.join("tofu-manager");
    write_candidate(&built_bin, &"b".repeat(64));

    let payload = json!({"expectedFingerprint": expected_fp});
    let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 409, "{refused}");
    assert!(server.reload_request().is_none());

    // Once target/release/tofu-manager matches expectedFingerprint, reload
    // must pick it instead of failing 409 on the stale manager-current.
    write_candidate(&built_bin, &expected_fp);

    let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["reloading"], true);
    assert_eq!(
        accepted["binarySha256"],
        crate::certification::sha256_file(&built_bin).unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// Write an executable `tofu-manager` stand-in whose `source-fingerprint`
/// probe CANNOT RUN: `execve` fails because the interpreter its shebang
/// names does not exist. Deterministic — no load, no timing, no retry.
fn write_unprobeable_candidate(path: &Path) {
    write_executable(
        path,
        &format!(
            "#!/nonexistent/tofu-cannot-run-{}-interpreter\nprintf '%s\\n' '{f}'\n",
            std::process::id(),
            f = "f".repeat(64)
        ),
    );
}

/// Write an executable `tofu-manager` stand-in that reports `fingerprint`
/// for `source-fingerprint` — the one verb the reload ladder asks.
fn write_candidate(path: &Path, fingerprint: &str) {
    write_executable(
        path,
        &format!("#!/bin/sh\nprintf '%s\\n' '{fingerprint}'\n"),
    );
}

/// A release host: it may never re-exec a `target/debug` image.
const RELEASE_HOST: ReloadPolicy = ReloadPolicy {
    serving_dev_host: false,
    allow_dev_reload: false,
};
const DEV_HOST_NO_OPT_IN: ReloadPolicy = ReloadPolicy {
    serving_dev_host: true,
    allow_dev_reload: false,
};
const DEV_HOST_OPTED_IN: ReloadPolicy = ReloadPolicy {
    serving_dev_host: true,
    allow_dev_reload: true,
};

fn scratch_server(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "tofu-manager-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// A server for `root` whose own image is `serving` and whose dev-host gate
/// is `policy`.
///
/// Production `Server::new` reads both from this process (`/proc/self/exe`
/// and `TOFU_ALLOW_DEV_RELOAD`); a test names them so the decision never
/// depends on whether the test binary itself is a debug build, and no test
/// mutates process-global environment.
fn server_with(root: &Path, serving: &Path, policy: ReloadPolicy) -> Arc<Server> {
    let mut server = Server::new(Config {
        source_root: root.to_path_buf(),
        allowlist: BTreeSet::new(),
        host: "127.0.0.1".into(),
        port: 0,
        owner_pid: None,
    })
    .unwrap();
    let instance = Arc::get_mut(&mut server).unwrap();
    instance.executable = serving.to_path_buf();
    instance.binary_sha256 = crate::certification::sha256_file(serving).unwrap_or_default();
    instance.reload_policy = policy;
    server
}

fn health_of(server: &Server) -> Value {
    let request = Request {
        method: "GET".into(),
        path: "/health".into(),
        query: BTreeMap::new(),
        body: Vec::new(),
        version: "HTTP/1.1".into(),
        raw_target: "/health".into(),
    };
    let (status, payload) = server.route_get(&request);
    assert_eq!(status, 200);
    payload
}

/// The ladder that put a debug image under a release unit's Main PID, now
/// refused by name.
///
/// The candidate list is the REAL [`manager_reload_candidates`] answer (not
/// hand-built): published `manager-current`, then `target/release`, then
/// `target/debug`. The published release and the workspace release build are
/// both stale, and the requested generation exists only at
/// `target/debug/tofu-manager` — the exact shape that let the third rung win
/// on 2026-12-13.
#[test]
fn a_generation_only_the_debug_build_has_is_refused_by_name() {
    let root = scratch_server("reload-debug-rung");
    let generation = "c".repeat(64);
    let stale = "b".repeat(64);
    let published = root.join("data/releases/manager-current/tofu-manager");
    let release = root.join("target/release/tofu-manager");
    let debug = root.join("target/debug/tofu-manager");
    write_candidate(&published, &stale);
    write_candidate(&release, &stale);
    write_candidate(&debug, &generation);
    // The serving image is the release build that was launched; nothing
    // published or built from the new generation exists outside target/debug.
    let serving = root.join("data/releases/manager-current/tofu-manager");
    let server = server_with(&root, &serving, RELEASE_HOST);

    let candidates = manager_reload_candidates(&root);
    assert_eq!(
        candidates,
        vec![published.clone(), release, debug.clone()],
        "the real ladder, in precedence order: {candidates:?}"
    );

    let selection = server.reload_selection(Some(&generation));
    let refusal = selection
        .refusal()
        .unwrap_or_else(|| panic!("the ladder selected {selection:?} for a debug-only generation"));
    println!("REFUSED: {}", refusal.reason);
    assert!(
        refusal.reason.starts_with("reload-refused: "),
        "a refusal must be named: {}",
        refusal.reason
    );
    assert!(
        refusal.reason.contains(debug.to_string_lossy().as_ref()),
        "the refusal must name the debug image it refused: {}",
        refusal.reason
    );
    assert!(
        refusal.reason.contains("debug build"),
        "the refusal must say why: {}",
        refusal.reason
    );
    assert_eq!(refusal.generation, generation);
    assert_eq!(refusal.rejected.len(), 1, "{refusal:?}");
    assert_eq!(refusal.rejected[0].path, debug.to_string_lossy());
    assert_eq!(refusal.rejected[0].why, REFUSED_DEV_ON_SERVING_HOST);

    // End to end: POST /reload refuses, tells the caller the same sentence,
    // and starts no re-exec.
    let payload = json!({"expectedFingerprint": generation});
    let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["reloading"], json!(false));
    assert_eq!(refused["message"], json!(refusal.reason));
    assert_eq!(
        refused["refusal"]["rejected"][0]["why"],
        json!(REFUSED_DEV_ON_SERVING_HOST)
    );
    assert!(
        server.reload_request().is_none(),
        "a refusal must not queue an exec"
    );

    // ... and the refusal is on /health, not only in the 409 body.
    let health = health_of(&server);
    assert_eq!(
        health["reload"]["lastRefusal"]["reason"],
        json!(refusal.reason)
    );
    assert_eq!(health["reload"]["devHost"], json!(false));
    assert_eq!(health["reload"]["devCandidateSelectable"], json!(false));
    assert_eq!(health["reload"]["optIn"], json!(DEV_RELOAD_OPT_IN_ENV));
    assert!(health["reload"]["refusedAt"].as_f64().unwrap_or(0.0) > 0.0);
    std::fs::remove_dir_all(root).unwrap();
}

/// The dev-host gate is a conjunction, and it is not a blanket deny: a
/// release host refuses a debug image even when the operator opted in, a dev
/// host refuses it while the opt-in is unset, and a dev host that opted in
/// gets the debug image it asked for.
#[test]
fn only_a_dev_host_that_opted_in_may_select_a_debug_candidate() {
    let root = scratch_server("reload-dev-gate");
    let generation = "d".repeat(64);
    let debug = root.join("target/debug/tofu-manager");
    write_candidate(&debug, &generation);
    assert!(is_dev_candidate(&debug));
    // Published and workspace releases are both stale, as they were on
    // 2026-12-13: the requested generation exists ONLY at target/debug.
    let serving = root.join("data/releases/manager-current/tofu-manager");
    write_candidate(&serving, &"e".repeat(64));

    let select = |policy: ReloadPolicy| {
        select_reload_candidate(&root, Some(&generation), Some(&serving), policy)
    };

    // A serving RELEASE host never re-execs a debug image, opt-in or not.
    let never = select(ReloadPolicy {
        serving_dev_host: false,
        allow_dev_reload: true,
    });
    assert_eq!(
        never.refusal().map(|r| r.rejected[0].why),
        Some(REFUSED_DEV_ON_SERVING_HOST),
        "{never:?}"
    );

    // A dev host without the explicit opt-in refuses it too, and names the
    // variable rather than falling back to the debug build.
    let unset = select(DEV_HOST_NO_OPT_IN);
    let refusal = unset.refusal().expect("the debug rung must be refused");
    assert_eq!(refusal.rejected[0].why, REFUSED_DEV_WITHOUT_OPT_IN);
    assert!(
        refusal.reason.contains(DEV_RELOAD_OPT_IN_ENV),
        "the refusal must name the opt-in: {}",
        refusal.reason
    );

    // The opt-in is honoured only on a dev host: that is what makes it an
    // explicit development choice rather than a production bypass.
    assert_eq!(select(DEV_HOST_OPTED_IN).selected(), Some(debug.as_path()));

    // The variable's own reader: unset, empty and "0" are all OFF.
    let image = crate::self_image::SelfImage::current();
    assert!(!ReloadPolicy::new(image, None).allow_dev_reload);
    assert!(!ReloadPolicy::new(image, Some("")).allow_dev_reload);
    assert!(!ReloadPolicy::new(image, Some("0")).allow_dev_reload);
    assert!(ReloadPolicy::new(image, Some(" 1 ")).allow_dev_reload);
    assert!(ReloadPolicy::new(image, Some("true")).allow_dev_reload);
    std::fs::remove_dir_all(root).unwrap();
}

/// A generation that no selectable candidate reports is refused BY NAME —
/// never satisfied with whatever image sits first on the ladder.
#[test]
fn a_generation_no_candidate_reports_is_refused_by_name() {
    let root = scratch_server("reload-no-candidate");
    let stale = "e".repeat(64);
    let published = root.join("data/releases/manager-current/tofu-manager");
    let release = root.join("target/release/tofu-manager");
    write_candidate(&published, &stale);
    write_candidate(&release, &stale);
    let server = server_with(&root, &published, RELEASE_HOST);

    let generation = "f".repeat(64);
    let payload = json!({"expectedFingerprint": generation});
    let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 409, "{refused}");
    let expected = format!("reload-refused: no published candidate for generation {generation}");
    assert_eq!(refused["message"], json!(expected));
    assert_eq!(refused["refusal"]["reason"], json!(expected));
    assert!(server.reload_request().is_none());

    let health = health_of(&server);
    assert_eq!(health["reload"]["lastRefusal"]["reason"], json!(expected));
    assert_eq!(
        health["reload"]["lastRefusal"]["generation"],
        json!(generation)
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// The ladder's three states, each pinned by a probe that cannot be argued
/// with: an ANSWERED match, an ANSWERED non-match, and a probe that could
/// not run. Only the middle one may ever be read as absent.
#[test]
fn only_a_probed_non_match_is_an_absence() {
    let root = scratch_server("reload-probe-states");
    let generation = "a".repeat(64);
    let other = "b".repeat(64);
    let published = root.join("data/releases/manager-current/tofu-manager");

    // (a) probed: this is the candidate.
    write_candidate(&published, &generation);
    let selected = select_reload_candidate(&root, Some(&generation), None, RELEASE_HOST);
    assert_eq!(selected.selected(), Some(published.as_path()));
    assert!(selected.refusal().is_none());

    // (b) probed: there is no candidate — the rung answered with another
    // generation, and every rung was actually measured, so this IS absence.
    let absent = select_reload_candidate(&root, Some(&other), None, RELEASE_HOST);
    let absent = absent.refusal().expect("no candidate reports it");
    assert_eq!(absent.kind, ReloadRefusalKind::NoCandidate);
    assert!(absent.is_absence());
    assert!(absent.unprobed.is_empty(), "{}", absent.reason);
    assert_eq!(
        absent.reason,
        format!("reload-refused: no published candidate for generation {other}")
    );

    // (c) I could not probe. Same directory layout, same request, only the
    // candidate's ability to RUN differs — and the verdict is not absence.
    write_unprobeable_candidate(&published);
    let unknown = select_reload_candidate(&root, Some(&other), None, RELEASE_HOST);
    let unknown = unknown
        .refusal()
        .expect("a failed probe is not a selection");
    assert_eq!(unknown.kind, ReloadRefusalKind::Unprobed);
    assert_eq!(unknown.kind.as_str(), "unprobed");
    assert!(!unknown.is_absence(), "{}", unknown.reason);
    assert_eq!(unknown.unprobed.len(), 1, "{}", unknown.reason);
    assert_eq!(unknown.unprobed[0].path, published.to_string_lossy());
    assert!(
        unknown
            .reason
            .contains(&published.to_string_lossy().into_owned()),
        "the unknown must name the path it could not measure: {}",
        unknown.reason
    );
    assert!(
        !unknown.reason.contains("no published candidate"),
        "a failed probe may never be worded as an absence: {}",
        unknown.reason
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// A rung the ladder could not measure does not outrank a rung that
/// ANSWERED: a candidate reporting the generation is still the image to
/// re-exec, and the failed probe is not a reason to refuse it.
#[test]
fn a_probe_that_could_not_run_does_not_hide_the_candidate_that_answered() {
    let root = scratch_server("reload-unprobed-beside-match");
    let generation = "d".repeat(64);
    write_unprobeable_candidate(&root.join("data/releases/manager-current/tofu-manager"));
    let release = root.join("target/release/tofu-manager");
    write_candidate(&release, &generation);
    let selection = select_reload_candidate(&root, Some(&generation), None, RELEASE_HOST);
    assert_eq!(selection.selected(), Some(release.as_path()));
    std::fs::remove_dir_all(root).unwrap();
}

/// Nothing at a rung is a definite fact (`stat`), not a failed measurement:
/// a ladder of paths that hold no executable file is a real absence, which
/// is what keeps the `200` "already serving" no-op working.
#[test]
fn a_rung_with_no_executable_file_is_an_absence_never_an_unknown() {
    let root = scratch_server("reload-rung-empty");
    let not_executable = root.join("target/release/tofu-manager");
    std::fs::create_dir_all(not_executable.parent().unwrap()).unwrap();
    std::fs::write(&not_executable, b"a build that was never given +x").unwrap();
    let generation = "e".repeat(64);
    let selection = select_reload_candidate(&root, Some(&generation), None, RELEASE_HOST);
    let refusal = selection.refusal().expect("nothing here reports it");
    assert_eq!(refusal.kind, ReloadRefusalKind::NoCandidate);
    assert!(refusal.is_absence());
    assert!(refusal.unprobed.is_empty(), "{}", refusal.reason);
    std::fs::remove_dir_all(root).unwrap();
}

/// A dev-only refusal is not an absence either — it names where the
/// generation IS — and it still carries the rungs it could not measure, so
/// its "is built at" sentence is never read as "built only there".
#[test]
fn a_dev_only_refusal_names_both_the_place_and_what_it_could_not_probe() {
    let root = scratch_server("reload-dev-only-unprobed");
    let generation = "c".repeat(64);
    write_unprobeable_candidate(&root.join("target/release/tofu-manager"));
    let debug = root.join("target/debug/tofu-manager");
    write_candidate(&debug, &generation);
    let selection = select_reload_candidate(&root, Some(&generation), None, DEV_HOST_NO_OPT_IN);
    let refusal = selection.refusal().expect("a dev image is not selectable");
    assert_eq!(refusal.kind, ReloadRefusalKind::DevCandidateOnly);
    assert!(!refusal.is_absence());
    assert!(
        refusal.reason.contains(DEV_RELOAD_OPT_IN_ENV),
        "{}",
        refusal.reason
    );
    assert!(
        refusal
            .reason
            .contains(&debug.to_string_lossy().into_owned()),
        "{}",
        refusal.reason
    );
    assert!(
        refusal.reason.contains("could not probe"),
        "a rung that was not measured must be named in the sentence: {}",
        refusal.reason
    );
    assert_eq!(refusal.unprobed.len(), 1, "{}", refusal.reason);
    std::fs::remove_dir_all(root).unwrap();
}

/// The production wiring: `Server::new` reads the gate from THIS process —
/// its own `/proc/self/exe` measurement and `TOFU_ALLOW_DEV_RELOAD` — and
/// `/health` publishes that decision. `cargo test` always runs a debug
/// build, so the serving process here IS a dev host; what the opt-in says is
/// whatever the operator's environment says, and the report must agree.
#[test]
fn health_publishes_the_gate_this_process_applies() {
    let root = scratch_server("reload-health-gate");
    let serving = root.join("data/releases/manager-current/tofu-manager");
    write_candidate(&serving, &"b".repeat(64));
    let server = server_with(&root, &serving, ReloadPolicy::from_environment());
    let image = crate::self_image::SelfImage::current();
    let health = health_of(&server);
    let report = &health["reload"];
    assert_eq!(report["optIn"], json!(DEV_RELOAD_OPT_IN_ENV));
    assert_eq!(
        report["devHost"],
        json!(
            image.is_debug() || image.path_class == crate::self_image::PATH_CLASS_WORKSPACE_DEBUG
        ),
        "{}",
        image.to_json()
    );
    assert_eq!(
        report["devCandidateSelectable"],
        json!(report["devHost"] == json!(true) && report["allowDevReload"] == json!(true))
    );
    assert_eq!(
        report["allowDevReload"],
        json!(
            ReloadPolicy::new(image, std::env::var(DEV_RELOAD_OPT_IN_ENV).ok().as_deref())
                .allow_dev_reload
        )
    );
    assert_eq!(report["lastRefusal"], Value::Null);
    assert_eq!(report["refusedAt"], Value::Null);
    std::fs::remove_dir_all(root).unwrap();
}

/// The gate must not cost a working host its reload: when a release build
/// matches the generation, a present debug build is not even considered.
#[test]
fn a_matching_release_candidate_beats_a_present_debug_build() {
    let root = scratch_server("reload-release-wins");
    let generation = "a".repeat(64);
    let published = root.join("data/releases/manager-current/tofu-manager");
    let debug = root.join("target/debug/tofu-manager");
    write_candidate(&published, &generation);
    write_candidate(&debug, &generation);
    let selection =
        select_reload_candidate(&root, Some(&generation), Some(&published), RELEASE_HOST);
    assert_eq!(selection.selected(), Some(published.as_path()));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_sources_cannot_target_a_production_checkout() {
    assert!(
        !lifecycle_control_source_error("/srv/tofu", Some(&json!("pytest-restart"))).is_empty()
    );
    assert!(!lifecycle_control_source_error("/srv/tofu", Some(&json!("parity_test"))).is_empty());
    assert!(lifecycle_control_source_error("/srv/tofu", Some(&json!("cli"))).is_empty());
    assert!(
        lifecycle_control_source_error("/tmp/pytest-of-me/pytest-1/p", Some(&json!("test")))
            .is_empty()
    );
}

#[test]
fn deferred_waits_follow_the_source() {
    assert_eq!(
        deferred_quiesce_max_wait_s("http-deferred"),
        DEFER_QUIESCE_DEFAULT_MAX_WAIT_S
    );
}

#[test]
fn a_rust_checkout_is_allowed_and_a_bare_directory_is_not() {
    let root = std::env::temp_dir().join(format!("tofu-http-checkout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("packages/tofu-manager")).unwrap();
    std::fs::write(root.join("packages/tofu-manager/Cargo.toml"), "").unwrap();
    let mut allowlist = BTreeSet::new();
    allowlist.insert(realpath(&root.to_string_lossy()));
    let listed = root.to_string_lossy();
    assert!(is_allowed(&listed, &allowlist));
    std::fs::remove_file(root.join("packages/tofu-manager/Cargo.toml")).unwrap();
    assert!(!is_allowed(&listed, &allowlist));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn owner_pid_must_be_positive() {
    assert_eq!(parse_owner_pid(None).unwrap(), None);
    assert_eq!(parse_owner_pid(Some(" 12 ")).unwrap(), Some(12));
    assert!(parse_owner_pid(Some("0")).is_err());
    assert!(parse_owner_pid(Some("x")).is_err());
}

#[test]
fn audit_details_render_like_python_dicts() {
    assert_eq!(
        py_repr(&json!({"a": "x'y", "b": null, "c": [true]})),
        "{'a': 'x\\'y', 'b': None, 'c': [True]}"
    );
}

#[test]
fn query_strings_decode_like_parse_qs() {
    assert_eq!(percent_decode("%2Ftmp%2Fa+b"), "/tmp/a b");
    assert_eq!(percent_decode("100%"), "100%");
    assert_eq!(percent_decode("%中+%E6%B5%8B"), "%中 测");
    assert_eq!(percent_decode("%+1"), "% 1");
    assert_eq!(percent_decode("%00%ff"), "\0\u{fffd}");
}

/// The 2026-12-13 22:16:03 shape, in the unit: pid 3683 re-exec'd from
/// `77887130` onto a release image written 25.8s earlier, `/health` said
/// `lastRefusal: null`, and nothing anywhere named the requester.
///
/// Every assertion below is on the WIRE, not on this crate's types, so a
/// prover can make the same checks against a live manager.
#[test]
fn a_live_reload_names_its_requester_and_the_image_it_creates_can_too() {
    let root = scratch_server("reload-attribution");
    let serving = root.join("target/debug/tofu-manager");
    write_candidate(&serving, &"a".repeat(64));
    let server = server_with(&root, &serving, RELEASE_HOST);
    let release = root.join("target/release/tofu-manager");
    write_candidate(&release, &server.source_fingerprint);

    // Before anything is promoted the report must still SAY there is
    // nothing — an absent key reads as "no reloads here", which is how the
    // measured defect hid.
    assert_eq!(health_of(&server)["reload"]["lastRequest"], Value::Null);

    let payload = json!({
        "expectedFingerprint": server.source_fingerprint,
        "requestedBy": "ctl_ensure",
        "requestId": "ctl-ensure-4242-1797171363000",
    });
    let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "tofu-ctl");
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["requestedBy"], json!("ctl_ensure"));
    assert_eq!(
        accepted["requestId"],
        json!("ctl-ensure-4242-1797171363000")
    );

    let release_sha = crate::certification::sha256_file(&release).unwrap();
    let serving_sha = crate::certification::sha256_file(&serving).unwrap();
    let health = health_of(&server);
    let last = &health["reload"]["lastRequest"];
    assert_eq!(last["requestedBy"], json!("ctl_ensure"), "{health}");
    assert_eq!(last["requestId"], json!("ctl-ensure-4242-1797171363000"));
    assert_eq!(last["candidate"], json!(release.to_string_lossy()));
    assert_eq!(last["candidateSha256"], json!(release_sha));
    // The two digests the measured incident could not name afterwards.
    assert_eq!(last["prevPath"], json!(serving.to_string_lossy()));
    assert_eq!(last["prevSha"], json!(serving_sha));
    assert!(last["at"].as_f64().unwrap() > 0.0, "{last}");
    assert!(
        last["candidateAgeS"].as_f64().unwrap() >= 0.0,
        "how old the promoted bytes were must be recorded: {last}"
    );

    // The journal is the durable half, written before the exec, private.
    let journal = crate::reload_request::ReloadJournal::path_for(&root);
    assert!(
        journal.exists(),
        "a reload must be journaled before it execs"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&journal).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the reload journal is private");
    }

    // The image a reload creates starts with empty memory: it can only name
    // the reload that created it by reading what was written down.
    drop(server);
    let reexeced = server_with(&root, &release, RELEASE_HOST);
    let inherited = &health_of(&reexeced)["reload"]["lastRequest"];
    assert_eq!(
        inherited["requestId"],
        json!("ctl-ensure-4242-1797171363000")
    );
    assert_eq!(inherited["requestedBy"], json!("ctl_ensure"));
    assert_eq!(inherited["prevSha"], json!(serving_sha));
    assert_eq!(inherited["candidateSha256"], json!(release_sha));
    std::fs::remove_dir_all(root).unwrap();
}

/// A probe that COULD NOT RUN is not a candidate that does not exist.
#[test]
fn a_reload_whose_candidate_probe_cannot_run_reports_unknown_never_absent() {
    let root = scratch_server("reload-unprobed");
    let serving = root.join("target/debug/tofu-manager");
    write_candidate(&serving, &"b".repeat(64));
    let server = server_with(&root, &serving, RELEASE_HOST);
    let release = root.join("target/release/tofu-manager");
    write_unprobeable_candidate(&release);
    let release_path = release.to_string_lossy().into_owned();

    let payload = json!({"expectedFingerprint": server.source_fingerprint});
    let (status, reply) = server.reload("test", payload.as_object().unwrap(), "tofu-ctl");
    assert_ne!(
        status, 200,
        "a probe that could not run may not read as 'there is nothing to do': {reply}"
    );
    assert_eq!(status, 409, "{reply}");
    assert_eq!(reply["reloading"], json!(false));
    assert_eq!(reply["refusal"]["kind"], json!("unprobed"), "{reply}");
    let reason = reply["refusal"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("reload-refused: ") && reason.contains(&release_path),
        "the refusal must name the candidate it could not probe: {reason}"
    );
    assert!(
        !reason.contains("no published candidate"),
        "a failed probe may never be worded as an absence: {reason}"
    );
    assert_eq!(
        reply["refusal"]["unprobed"][0]["path"],
        json!(release_path),
        "{reply}"
    );
    assert!(
        !reply["refusal"]["unprobed"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "the unknown must say what went wrong: {reply}"
    );
    assert!(
        server.reload_request().is_none(),
        "nothing was reloaded, so nothing may be attributed"
    );

    // The same fact stays readable afterwards on `/health`, so a prover sees
    // it without reading logs.
    let health = health_of(&server);
    assert_eq!(
        health["reload"]["lastRefusal"]["kind"],
        json!("unprobed"),
        "{health}"
    );
    assert_eq!(
        health["reload"]["lastRefusal"]["unprobed"][0]["path"],
        json!(release_path),
        "{health}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_reload_that_names_no_requester_reports_unknown_never_absent() {
    for named in [None, Some("deploy-script-7"), Some("  ")] {
        let root = scratch_server(&format!("reload-unattributed-{named:?}"));
        let serving = root.join("target/debug/tofu-manager");
        write_candidate(&serving, &"b".repeat(64));
        let server = server_with(&root, &serving, RELEASE_HOST);
        write_candidate(
            &root.join("target/release/tofu-manager"),
            &server.source_fingerprint,
        );
        let mut payload = json!({"expectedFingerprint": server.source_fingerprint});
        if let Some(named) = named {
            payload["requestedBy"] = json!(named);
        }
        let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "tofu-ctl");
        assert_eq!(status, 202, "{accepted}");
        let health = health_of(&server);
        let block = &health["reload"];
        assert!(
            block.get("lastRequest").is_some(),
            "a reload happened, so the report may not omit it: {health}"
        );
        assert_eq!(
            block["lastRequest"]["requestedBy"],
            json!("unknown"),
            "{named:?} is not a requester in the closed set, and must read as unknown rather than be echoed or dropped"
        );
        assert!(!block["lastRequest"]["requestId"]
            .as_str()
            .unwrap_or("")
            .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn the_reload_report_publishes_the_closed_requester_set() {
    let root = scratch_server("reload-requesters");
    let serving = root.join("target/debug/tofu-manager");
    write_candidate(&serving, &"c".repeat(64));
    let server = server_with(&root, &serving, RELEASE_HOST);
    let health = health_of(&server);
    assert_eq!(
        health["reload"]["requesters"],
        json!(["api", "ctl_ensure", "supervisor_watch", "drain", "unknown"]),
        "{health}"
    );
    assert_eq!(health["reload"]["lastRequest"], Value::Null);
    assert!(health["reload"]["journal"]
        .as_str()
        .unwrap_or("")
        .ends_with("manager-reload-journal.json"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn health_reports_checkout_source_fingerprint_and_source_stale() {
    let empty_root = scratch_server("health-no-checkout");
    let empty_serving = empty_root.join("target/release/tofu-manager");
    write_candidate(&empty_serving, &"0".repeat(64));
    let empty_server = server_with(&empty_root, &empty_serving, RELEASE_HOST);
    let empty_health = health_of(&empty_server);
    assert_eq!(empty_health["checkoutSourceFingerprint"], Value::Null);
    assert_eq!(empty_health["sourceStale"], json!(false));
    std::fs::remove_dir_all(&empty_root).unwrap();

    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = scratch_server("health-checkout-fp");
    for rel in crate::source_identity::inputs(&repo).unwrap() {
        let dest = root.join(&rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(repo.join(&rel), dest).unwrap();
    }
    let serving = root.join("target/release/tofu-manager");
    write_candidate(&serving, &"1".repeat(64));
    let mut server = server_with(&root, &serving, RELEASE_HOST);
    let initial = crate::fingerprint::cached_checkout_source_fingerprint(&root).unwrap();
    Arc::get_mut(&mut server).unwrap().source_fingerprint = initial.clone();

    let health = health_of(&server);
    assert_eq!(health["checkoutSourceFingerprint"], json!(initial));
    assert_eq!(health["sourceStale"], json!(false));

    // Mutate source on disk: /health must keep serving the cached fingerprint until refresh runs.
    std::fs::write(
        root.join("packages/tofu-manager/src/lib.rs"),
        b"// edited manager source for health drift check\n",
    )
    .unwrap();
    let cached_health = health_of(&server);
    assert_eq!(cached_health["checkoutSourceFingerprint"], json!(initial));
    assert_eq!(cached_health["sourceStale"], json!(false));

    let refreshed = crate::fingerprint::refresh_checkout_source_fingerprint(&root).unwrap();
    assert_ne!(refreshed, initial);
    let stale_health = health_of(&server);
    assert_eq!(stale_health["checkoutSourceFingerprint"], json!(refreshed));
    assert_eq!(stale_health["sourceStale"], json!(true));
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn reload_adopts_published_candidate_even_with_identical_bytes_when_running_unpublished() {
    use std::os::unix::fs::symlink;

    let root = scratch_server("reload-adopt-published");
    let serving = root.join("target/release/tofu-manager");
    let fp = crate::fingerprint::installed_source_fingerprint().to_owned();
    write_candidate(&serving, &fp);
    let slot_dir = root.join("data/releases/manager").join("a".repeat(64));
    let published = slot_dir.join("tofu-manager");
    write_candidate(&published, &fp);
    symlink(&slot_dir, root.join("data/releases/manager-current")).unwrap();
    assert_eq!(
        crate::certification::sha256_file(&serving).unwrap(),
        crate::certification::sha256_file(&published).unwrap()
    );

    let server = server_with(&root, &serving, RELEASE_HOST);
    let payload = json!({"expectedFingerprint": fp});
    let (status, resp) = server.reload("test", payload.as_object().unwrap(), "api");
    assert_eq!(status, 202, "{resp}");
    assert_eq!(resp["reloading"], json!(true), "{resp}");
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// The restart door refuses pinned-bytes mismatch before the quiescence hold,
// serializes concurrent restarts, and answers a concurrent 409 with the active
// restart identity.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn restart_fixture(label: &str, state: Option<Value>) -> (PathBuf, Arc<Server>, String) {
    use std::os::unix::fs::symlink;
    let root = scratch_server(label);
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("data/.keep"), "").unwrap();
    std::fs::create_dir_all(root.join("packages/tofu-manager")).unwrap();
    std::fs::write(root.join("packages/tofu-manager/Cargo.toml"), "").unwrap();
    std::fs::write(root.join(".env"), "TOFU_DATA_LAYOUT=intree\n").unwrap();
    let slot = root.join("data/releases/slot-old");
    write_executable(&slot.join("tofu-server"), "#!/bin/sh\nexit 0\n");
    write_executable(&slot.join("tofu-engine"), "#!/bin/sh\nexit 0\n");
    write_executable(&slot.join("tofu-sql-authority"), "#!/bin/sh\nexit 0\n");
    let server_sha = crate::certification::sha256_file(&slot.join("tofu-server")).unwrap();
    std::fs::write(
        slot.join("manifest.json"),
        json!({"sourceRevision": "1".repeat(40), "sha256": server_sha}).to_string(),
    )
    .unwrap();
    symlink("slot-old", root.join("data/releases/current")).unwrap();
    if let Some(state) = state {
        let mut document = json!({"version": 1});
        if let (Some(target), Some(source)) = (document.as_object_mut(), state.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        std::fs::write(
            root.join("data/server-manager-state.json"),
            document.to_string(),
        )
        .unwrap();
    }
    let canonical = realpath(&root.to_string_lossy());
    let mut allowlist: BTreeSet<String> = BTreeSet::new();
    allowlist.insert(canonical);
    let server = Server::new(Config {
        source_root: root.clone(),
        allowlist,
        host: "127.0.0.1".into(),
        port: 0,
        owner_pid: None,
    })
    .unwrap();
    (root, server, server_sha)
}

#[cfg(unix)]
fn post_restart(server: &Arc<Server>, project: &Path, body: Value) -> (u16, Value) {
    let mut body = body;
    body["projectPath"] = json!(realpath(&project.to_string_lossy()));
    let request = Request {
        method: "POST".into(),
        path: "/restart".into(),
        query: BTreeMap::new(),
        body: body.to_string().into_bytes(),
        version: "HTTP/1.1".into(),
        raw_target: "/restart".into(),
    };
    server.route(&request)
}

#[cfg(unix)]
#[test]
fn a_pinned_mismatch_refuses_before_the_quiescence_hold_and_the_drain() {
    let (root, server, _server_sha) = restart_fixture("restart-pinned-mismatch", None);
    let expected = "b".repeat(64);
    let started = std::time::Instant::now();
    let (status, payload) = post_restart(
        &server,
        &root,
        json!({"source": "release-server", "expectedBinarySha256": expected}),
    );
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["ok"], json!(false), "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Pinned release server"),
        "{payload}"
    );
    // The refusal happened before the hold: no triggerQuiesce record exists
    // because the quiescence gate was never entered.
    assert!(payload.get("triggerQuiesce").is_none(), "{payload}");
    assert_eq!(payload["lastRestart"]["outcome"], json!("refused"));
    assert_eq!(
        payload["lastRestart"]["stage"],
        json!("server preparation"),
        "{payload}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "pinned mismatch must refuse before any quiescence wait: {:?}",
        started.elapsed()
    );
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn a_concurrent_restart_answers_409_with_the_active_restart_identity() {
    let (root, server, _server_sha) = restart_fixture(
        "restart-busy",
        Some(json!({
            "lastRestart": {
                "source": "release-server",
                "outcome": "started",
                "restartId": "restart:1700000000.000000:4242",
                "startedAt": 1700000000.0,
            }
        })),
    );
    let (status, payload) = post_restart(&server, &root, json!({"source": "http"}));
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["ok"], json!(false), "{payload}");
    assert_eq!(payload["busy"], json!(true), "{payload}");
    assert_eq!(
        payload["activeRestartId"],
        json!("restart:1700000000.000000:4242"),
        "{payload}"
    );
    assert_eq!(
        payload["lastRestart"]["restartId"],
        json!("restart:1700000000.000000:4242"),
        "{payload}"
    );
    assert!(payload.get("triggerQuiesce").is_none(), "{payload}");
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn a_malformed_pinned_digest_is_refused_before_the_hold_as_validation() {
    let (root, server, _server_sha) = restart_fixture("restart-pinned-malformed", None);
    let (status, payload) = post_restart(
        &server,
        &root,
        json!({"source": "release-server", "expectedBinarySha256": "NOT-A-DIGEST"}),
    );
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["lastRestart"]["stage"], json!("validation"));
    assert!(payload.get("triggerQuiesce").is_none(), "{payload}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn env_seconds_rejects_non_finite_and_non_positive_values() {
    let key = "TOFU_TEST_QUIESCE_NON_FINITE_SECONDS";
    for bad in ["inf", "-inf", "NaN", "0", "-5"] {
        std::env::set_var(key, bad);
        assert_eq!(env_seconds(key, 42.0), 42.0, "must reject {bad}");
    }
    std::env::set_var(key, "12.5");
    assert_eq!(env_seconds(key, 42.0), 12.5);
    std::env::remove_var(key);
}

#[cfg(unix)]
#[test]
fn drain_active_workers_waits_for_in_flight_worker_guard() {
    let (root, server, _) = restart_fixture("drain-barrier", None);
    let guard = super::ActiveWorkerGuard::enter(server.clone());
    let drained = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drained_flag = drained.clone();
    let srv = server.clone();
    let waiter = std::thread::spawn(move || {
        srv.drain_active_workers();
        drained_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        !drained.load(std::sync::atomic::Ordering::SeqCst),
        "drain_active_workers must block while a worker guard is held"
    );
    drop(guard);
    waiter.join().unwrap();
    assert!(drained.load(std::sync::atomic::Ordering::SeqCst));
    let _ = std::fs::remove_dir_all(root);
}
