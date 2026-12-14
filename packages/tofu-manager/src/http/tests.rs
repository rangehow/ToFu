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
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &server.executable,
            format!("#!/bin/sh\nprintf '%s\\n' '{digest}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&server.executable, std::fs::Permissions::from_mode(0o700))
            .unwrap();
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

#[test]
fn reload_follows_rotated_manager_current_symlink() {
    use std::os::unix::fs::{symlink, PermissionsExt};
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
    std::fs::write(&old_bin, b"#!/bin/sh\necho old\n").unwrap();
    std::fs::set_permissions(&old_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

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
    std::fs::write(&new_bin, format!("#!/bin/sh\nprintf '%s\\n' '{fp}'\n")).unwrap();
    std::fs::set_permissions(&new_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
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
    use std::os::unix::fs::PermissionsExt;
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
    std::fs::write(
        &published_bin,
        format!("#!/bin/sh\nprintf '%s\\n' '{stale_fp}'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&published_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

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
    std::fs::write(
        &built_bin,
        format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", "b".repeat(64)),
    )
    .unwrap();
    std::fs::set_permissions(&built_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

    let payload = json!({"expectedFingerprint": expected_fp});
    let (status, refused) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 409, "{refused}");
    assert!(server.reload_request().is_none());

    // Once target/release/tofu-manager matches expectedFingerprint, reload
    // must pick it instead of failing 409 on the stale manager-current.
    std::fs::write(
        &built_bin,
        format!("#!/bin/sh\nprintf '%s\\n' '{expected_fp}'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&built_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

    let (status, accepted) = server.reload("test", payload.as_object().unwrap(), "test");
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["reloading"], true);
    assert_eq!(
        accepted["binarySha256"],
        crate::certification::sha256_file(&built_bin).unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// Write an executable `tofu-manager` stand-in that reports `fingerprint`
/// for `source-fingerprint` — the one verb the reload ladder asks.
fn write_candidate(path: &Path, fingerprint: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' '{fingerprint}'\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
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
