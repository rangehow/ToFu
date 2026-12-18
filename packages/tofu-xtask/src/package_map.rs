//! Render `docs/PACKAGE_MAP.md` from the first-party Cargo manifests.
//!
//! The map is intentionally derived data: crate name, role, binaries, workspace
//! mode, owner guide and a copy-paste verification command all come from the
//! root workspace members plus `packages/**/Cargo.toml` and the adjacent guide
//! files. A crate that is added, renamed or moved therefore changes the map,
//! and `--check` fails until `make package-map` is run. Hand-written navigation
//! stays in `docs/README.md`.
//!
//! Third-party vendored trees (`packages/vendor/`, `*/vendor/`) are excluded;
//! they are dependencies, not Tofu owners.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{json, Value};

use crate::output::{self, Output};

const OUTPUT: &str = "docs/PACKAGE_MAP.md";
const GUIDE_BASELINE: &str = "docs/crate_guides_baseline.json";
const GUIDE_FORMAT: &str = "tofu.crate-guides/v1";
const MAX_DEPTH: usize = 5;

const MIXED_TAIL: &[&str] = &["tofu-business-domains", "tofu-core-utils"];

#[derive(Default)]
pub(crate) struct Manifest {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) binaries: Vec<String>,
    pub(crate) modules: Vec<String>,
    pub(crate) standalone: bool,
}

/// Collect every first-party manifest under `packages/` plus every root
/// workspace member outside `packages/` (for example `plugins/`), excluding
/// vendored trees. Shared with the generated CI matrix. Workspace mode is
/// derived from the root `members` array, not from whether a manifest repeats
/// `[workspace]`.
pub(crate) fn first_party_manifests(root: &Path) -> Result<Vec<Manifest>, String> {
    let mut manifests = Vec::new();
    let members = workspace_members(root)?;
    collect_manifests(root, &root.join("packages"), 0, &mut manifests)?;
    for member in &members {
        if member == "packages" || member.starts_with("packages/") {
            continue;
        }
        collect_manifests(root, &root.join(member), 0, &mut manifests)?;
    }
    manifests.sort_by(|left, right| left.path.cmp(&right.path));
    manifests.dedup_by(|left, right| left.path == right.path);
    for manifest in &mut manifests {
        manifest.standalone = !members.contains(&manifest.path);
    }
    Ok(manifests)
}

/// Paths listed in the root workspace's `members` array.
pub(crate) fn workspace_members(root: &Path) -> Result<BTreeSet<String>, String> {
    let path = root.join("Cargo.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        // Package-map fixtures may be a manifests-only tree.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut members = BTreeSet::new();
    let mut in_workspace = false;
    let mut in_members = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_workspace = line == "[workspace]";
            in_members = false;
            continue;
        }
        if in_workspace && line.starts_with("members") {
            in_members = true;
        }
        if in_members {
            for chunk in line.split('"').skip(1).step_by(2) {
                let value = chunk.trim();
                if !value.is_empty() && !value.starts_with('.') {
                    members.insert(value.trim_end_matches('/').to_owned());
                }
            }
            if line.contains(']') {
                in_members = false;
            }
        }
    }
    Ok(members)
}

pub fn run(root: &Path, check: bool, write_guides_baseline: bool) -> Result<ExitCode, String> {
    let (mapping, missing_guides, manifests) = render(root)?;
    let changed = output::publish(root, &[Output::borrowed(OUTPUT, mapping)], check)?;
    if write_guides_baseline {
        write_guide_baseline(root, &missing_guides)?;
        println!(
            "wrote {GUIDE_BASELINE} for {} crates without a guide",
            missing_guides.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if check {
        let mut errors = Vec::new();
        for path in changed {
            errors.push(format!("{path} is stale"));
        }
        errors.extend(guide_errors(root, &missing_guides)?);
        errors.extend(module_owner_errors(root, &manifests)?);
        if errors.is_empty() {
            println!("package map fresh: {OUTPUT}");
            return Ok(ExitCode::SUCCESS);
        }
        for error in errors {
            eprintln!("{error}");
        }
        eprintln!("run: make package-map (and add the missing owner guide)");
        return Ok(ExitCode::FAILURE);
    }
    for path in changed {
        println!("wrote {path}");
    }
    Ok(ExitCode::SUCCESS)
}

fn render(root: &Path) -> Result<(String, Vec<String>, Vec<Manifest>), String> {
    let mut manifests = first_party_manifests(root)?;
    manifests.sort_by(|left, right| left.name.cmp(&right.name));

    let mut text = String::new();
    text.push_str("# Package map (generated)\n\n");
    text.push_str(
        "<!-- Generated by `make package-map` from workspace member and `packages/**/Cargo.toml` manifests; do not edit.\n",
    );
    text.push_str(
        "     `make package-map-check` fails when a crate, role, binary, workspace mode or\n",
    );
    text.push_str("     owner guide changes without regenerating this file. -->\n\n");
    text.push_str("First-party crates only. Vendored dependencies are omitted. `Workspace` is\n");
    text.push_str("`root` for a member of the root Cargo workspace and `standalone` for a crate\n");
    text.push_str("with its own `[workspace]` and lockfile.\n\n");
    text.push_str("See [README.md](README.md) for the task-oriented owner map and [ARCHITECTURE.md](ARCHITECTURE.md) for process boundaries.\n");
    text.push_str("See [CRATE_STRUCTURE.md](CRATE_STRUCTURE.md) for the crate census and the mixed-tail extraction policy.\n\n");
    text.push_str("| Crate | Path | Role | Binaries | Workspace | Owner guide | Verify |\n");
    text.push_str("|---|---|---|---|---|---|---|\n");
    for manifest in &manifests {
        text.push_str(&format!(
            "| `{}` | [`{}`](../{}) | {} | {} | {} | {} | `{}` |\n",
            manifest.name,
            manifest.path,
            manifest.path,
            role(&manifest.description),
            binaries(&manifest.binaries),
            if manifest.standalone {
                "standalone"
            } else {
                "root"
            },
            guide(root, &manifest.path),
            verify(manifest),
        ));
    }
    text.push_str(&format!(
        "\n{} crates. `Role` is the manifest description; `Owner guide` prefers\n`AGENTS.md` over `README.md`.\n",
        manifests.len()
    ));
    let with_guide = manifests
        .iter()
        .filter(|manifest| guide(root, &manifest.path) != "—")
        .count();
    text.push_str(&format!(
        "{} crates name an owner guide; {} do not yet.\n\n",
        with_guide,
        manifests.len() - with_guide
    ));
    text.push_str("## Key modules\n\n");
    text.push_str("Up to the first eight `pub mod` declarations from the crate's `lib.rs`.\n\n");
    text.push_str("| Crate | Modules |\n|---|---|\n");
    for manifest in &manifests {
        text.push_str(&format!(
            "| `{}` | {} |\n",
            manifest.name,
            modules(&manifest.modules)
        ));
    }
    let missing = manifests
        .iter()
        .filter(|manifest| guide(root, &manifest.path) == "—")
        .map(|manifest| manifest.name.clone())
        .collect();
    Ok((text, missing, manifests))
}

fn write_guide_baseline(root: &Path, missing: &[String]) -> Result<(), String> {
    let document = json!({ "format": GUIDE_FORMAT, "missing": missing });
    let text = serde_json::to_string_pretty(&document)
        .map_err(|error| format!("{GUIDE_BASELINE}: {error}"))?
        + "\n";
    fs::write(root.join(GUIDE_BASELINE), text).map_err(|error| format!("{GUIDE_BASELINE}: {error}"))
}

fn guide_errors(root: &Path, missing: &[String]) -> Result<Vec<String>, String> {
    let path = root.join(GUIDE_BASELINE);
    if !path.is_file() {
        return Ok(vec![format!(
            "{GUIDE_BASELINE} is missing; run: make package-map-baseline"
        )]);
    }
    let text = fs::read_to_string(&path).map_err(|error| format!("{GUIDE_BASELINE}: {error}"))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{GUIDE_BASELINE}: invalid JSON: {error}"))?;
    if document.get("format").and_then(Value::as_str) != Some(GUIDE_FORMAT) {
        return Err(format!("{GUIDE_BASELINE}: format must be {GUIDE_FORMAT}"));
    }
    let baseline: BTreeSet<String> = document
        .get("missing")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .ok_or_else(|| format!("{GUIDE_BASELINE}: missing array"))?;
    let current: BTreeSet<String> = missing.iter().cloned().collect();
    let mut errors = Vec::new();
    for name in current.difference(&baseline) {
        errors.push(format!(
            "{name} is a first-party crate without AGENTS.md/README.md; add its owner guide"
        ));
    }
    for name in baseline.difference(&current) {
        println!("tighten {GUIDE_BASELINE}: {name} now has an owner guide");
    }
    Ok(errors)
}

fn collect_manifests(
    root: &Path,
    directory: &Path,
    depth: usize,
    manifests: &mut Vec<Manifest>,
) -> Result<(), String> {
    if depth > MAX_DEPTH || !directory.is_dir() {
        return Ok(());
    }
    let mut entries = fs::read_dir(directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut manifest = None;
    for entry in &entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if !path.is_dir() {
            if name == "Cargo.toml" {
                manifest = Some(path);
            }
            continue;
        }
        if matches!(
            name.as_ref(),
            "target" | "node_modules" | ".git" | "vendor" | "data" | ".tofu"
        ) {
            continue;
        }
        collect_manifests(root, &path, depth + 1, manifests)?;
    }
    if let Some(path) = manifest {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?;
        if let Some(parsed) = parse_manifest(&path, relative)? {
            manifests.push(parsed);
        }
    }
    Ok(())
}

fn parse_manifest(path: &Path, relative: &Path) -> Result<Option<Manifest>, String> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut manifest = Manifest {
        path: relative
            .parent()
            .map(|parent| parent.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default(),
        ..Manifest::default()
    };
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line.to_string();
            if section == "[workspace]" {
                manifest.standalone = true;
            }
            continue;
        }
        if section == "[package]" {
            if let Some(value) = string_field(line, "name") {
                manifest.name = value;
            } else if let Some(value) = string_field(line, "description") {
                manifest.description = value;
            }
        } else if section == "[[bin]]" {
            if let Some(value) = string_field(line, "name") {
                manifest.binaries.push(value);
            }
        }
    }
    if manifest.name.is_empty() {
        return Err(format!("{}: no [package] name", path.display()));
    }
    manifest.modules = crate_modules(path)?;
    Ok(Some(manifest))
}

fn crate_modules(manifest: &Path) -> Result<Vec<String>, String> {
    let directory = manifest.parent().unwrap_or_else(|| Path::new("."));
    let candidates = [directory.join("src/lib.rs"), directory.join("lib.rs")];
    let Some(source) = candidates.iter().find(|candidate| candidate.is_file()) else {
        return Ok(Vec::new());
    };
    let text =
        fs::read_to_string(source).map_err(|error| format!("{}: {error}", source.display()))?;
    let mut modules = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("pub mod ") else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .collect();
        if !name.is_empty() && !modules.contains(&name) {
            modules.push(name);
        }
    }
    Ok(modules)
}

fn string_field(line: &str, field: &str) -> Option<String> {
    let rest = line.strip_prefix(field)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let value = rest.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

fn role(description: &str) -> String {
    let description = description.trim();
    if description.is_empty() {
        return "—".to_string();
    }
    description.replace('|', "\\|")
}

fn binaries(binaries: &[String]) -> String {
    if binaries.is_empty() {
        return "—".to_string();
    }
    binaries
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn modules(modules: &[String]) -> String {
    if modules.is_empty() {
        return "—".to_string();
    }
    let mut text = modules
        .iter()
        .take(8)
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if modules.len() > 8 {
        text.push_str(", …");
    }
    text
}

fn module_owner_errors(root: &Path, manifests: &[Manifest]) -> Result<Vec<String>, String> {
    let mut errors = Vec::new();
    for manifest in manifests {
        if !MIXED_TAIL.contains(&manifest.name.as_str()) {
            continue;
        }
        let guide = root.join(&manifest.path).join("AGENTS.md");
        let text = fs::read_to_string(&guide).unwrap_or_default();
        for module in &manifest.modules {
            if !text.contains(&format!("`{module}`")) {
                errors.push(format!(
                    "{}: mixed-tail module `{module}` is not named in {}",
                    manifest.name,
                    guide.display()
                ));
            }
        }
    }
    Ok(errors)
}

fn guide(root: &Path, path: &str) -> String {
    for name in ["AGENTS.md", "README.md"] {
        let relative = format!("{path}/{name}");
        if root.join(&relative).is_file() {
            return format!("[{name}](../{relative})");
        }
    }
    "—".to_string()
}

fn verify(manifest: &Manifest) -> String {
    if manifest.standalone {
        format!(
            "cargo test --locked --offline --manifest-path {}/Cargo.toml",
            manifest.path
        )
    } else {
        format!("cargo test --locked --offline -p {}", manifest.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("manifest parent")).expect("create manifest dir");
        fs::write(path, text).expect("write manifest");
    }

    #[test]
    fn workspace_members_decide_root_and_standalone_mode() {
        let root = tempfile::tempdir().expect("temp root");
        fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\n    \"packages/root-member\",\n]\n\n[profile.release]\nlto = \"thin\"\n",
        )
        .expect("write root manifest");
        write_manifest(
            root.path(),
            "packages/root-member/Cargo.toml",
            "[package]\nname = \"root-member\"\n",
        );
        write_manifest(
            root.path(),
            "packages/standalone/Cargo.toml",
            "[package]\nname = \"standalone\"\n",
        );
        let manifests = first_party_manifests(root.path()).expect("manifests");
        let mode = |name: &str| {
            manifests
                .iter()
                .find(|manifest| manifest.name == name)
                .expect("manifest")
                .standalone
        };
        assert!(!mode("root-member"));
        assert!(mode("standalone"));
    }

    #[test]
    fn workspace_members_outside_packages_are_collected_as_root_members() {
        let root = tempfile::tempdir().expect("temp root");
        fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\n    \"packages/tofu-core\",\n    \"plugins/tofu-plugin\",\n]\n",
        )
        .expect("write root manifest");
        write_manifest(
            root.path(),
            "packages/tofu-core/Cargo.toml",
            "[package]\nname = \"tofu-core\"\ndescription = \"Core\"\n",
        );
        write_manifest(
            root.path(),
            "plugins/tofu-plugin/Cargo.toml",
            "[package]\nname = \"tofu-plugin\"\ndescription = \"Plugin\"\n",
        );
        let manifests = first_party_manifests(root.path()).expect("manifests");
        assert_eq!(manifests.len(), 2);
        let plugin = manifests
            .iter()
            .find(|manifest| manifest.name == "tofu-plugin")
            .expect("plugin manifest");
        assert_eq!(plugin.path, "plugins/tofu-plugin");
        assert!(!plugin.standalone);
        let (map, missing, _) = render(root.path()).expect("render map");
        assert!(map.contains(
            "| `tofu-plugin` | [`plugins/tofu-plugin`](../plugins/tofu-plugin) | Plugin | — | root |"
        ));
        assert_eq!(missing, ["tofu-core", "tofu-plugin"]);
    }

    #[test]
    fn render_lists_first_party_manifests_and_skips_vendored_trees() {
        let root = tempfile::tempdir().expect("temp root");
        write_manifest(
            root.path(),
            "packages/tofu-one/Cargo.toml",
            "[package]\nname = \"tofu-one\"\ndescription = \"First owner\"\n\n[[bin]]\nname = \"tofu-one\"\n",
        );
        write_manifest(
            root.path(),
            "packages/vendor/third-party/Cargo.toml",
            "[package]\nname = \"third-party\"\ndescription = \"Vendored\"\n",
        );

        let (map, missing, _) = render(root.path()).expect("render map");
        assert!(map.contains("`tofu-one`"));
        assert!(map.contains("| `tofu-one` | [`packages/tofu-one`]"));
        assert!(!map.contains("third-party"));
        assert_eq!(missing, ["tofu-one"]);
        fs::write(root.path().join("packages/tofu-one/AGENTS.md"), "owner")
            .expect("write owner guide");
        let (_, missing, _) = render(root.path()).expect("render map again");
        assert!(missing.is_empty());
    }

    #[test]
    fn manifest_parses_role_binaries_and_workspace_mode() {
        let root = tempfile::tempdir().expect("temp root");
        write_manifest(
            root.path(),
            "packages/tofu-two/Cargo.toml",
            "[package]\nname = \"tofu-two\"\ndescription = \"Role with | a pipe\"\n\n[[bin]]\nname = \"tofu-two\"\n\n[[bin]]\nname = \"tofu-two-cli\"\n\n[workspace]\n",
        );
        let relative = Path::new("packages/tofu-two/Cargo.toml");
        let manifest = parse_manifest(&root.path().join(relative), relative)
            .expect("parse manifest")
            .expect("first-party manifest");

        assert_eq!(manifest.name, "tofu-two");
        assert!(manifest.standalone);
        assert_eq!(manifest.binaries, ["tofu-two", "tofu-two-cli"]);
        assert_eq!(role(&manifest.description), "Role with \\| a pipe");
        assert_eq!(
            verify(&manifest),
            "cargo test --locked --offline --manifest-path packages/tofu-two/Cargo.toml"
        );
    }

    #[test]
    fn owner_guide_prefers_agents_then_readme() {
        let root = tempfile::tempdir().expect("temp root");
        fs::create_dir_all(root.path().join("packages/tofu-three")).expect("create crate dir");
        fs::write(root.path().join("packages/tofu-three/README.md"), "readme")
            .expect("write readme");
        assert_eq!(
            guide(root.path(), "packages/tofu-three"),
            "[README.md](../packages/tofu-three/README.md)"
        );
        fs::write(root.path().join("packages/tofu-three/AGENTS.md"), "agents")
            .expect("write agents");
        assert_eq!(
            guide(root.path(), "packages/tofu-three"),
            "[AGENTS.md](../packages/tofu-three/AGENTS.md)"
        );
    }

    #[test]
    fn a_new_crate_without_an_owner_guide_fails_the_ratchet() {
        let root = tempfile::tempdir().expect("temp root");
        fs::create_dir_all(root.path().join("docs")).expect("create docs dir");
        fs::write(
            root.path().join(GUIDE_BASELINE),
            "{\"format\":\"tofu.crate-guides/v1\",\"missing\":[\"tofu-legacy\"]}",
        )
        .expect("write baseline");
        let errors = guide_errors(
            root.path(),
            &["tofu-legacy".to_string(), "tofu-new".to_string()],
        )
        .expect("guide check");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("tofu-new"));
        let errors = guide_errors(root.path(), &["tofu-legacy".to_string()])
            .expect("guide check after removing new crate");
        assert!(errors.is_empty());
    }

    #[test]
    fn mixed_tail_modules_must_be_named_in_the_owner_guide() {
        let root = tempfile::tempdir().expect("temp root");
        let directory = root.path().join("packages/tofu-core-utils");
        fs::create_dir_all(&directory).expect("create crate dir");
        let manifest = Manifest {
            path: "packages/tofu-core-utils".to_string(),
            name: "tofu-core-utils".to_string(),
            modules: vec!["alpha".to_string(), "beta".to_string()],
            ..Manifest::default()
        };
        fs::write(directory.join("AGENTS.md"), "`alpha`").expect("write guide");
        let errors = module_owner_errors(root.path(), &[manifest]).expect("module check");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("beta"));
        fs::write(directory.join("AGENTS.md"), "`alpha`, `beta`").expect("write guide");
        let errors = module_owner_errors(
            root.path(),
            &[Manifest {
                path: "packages/tofu-core-utils".to_string(),
                name: "tofu-core-utils".to_string(),
                modules: vec!["alpha".to_string(), "beta".to_string()],
                ..Manifest::default()
            }],
        )
        .expect("module check");
        assert!(errors.is_empty());
    }

    #[test]
    fn crate_modules_lists_public_modules_in_order() {
        let root = tempfile::tempdir().expect("temp root");
        write_manifest(
            root.path(),
            "packages/tofu-four/Cargo.toml",
            "[package]\nname = \"tofu-four\"\n",
        );
        fs::create_dir_all(root.path().join("packages/tofu-four/src")).expect("create src");
        fs::write(
            root.path().join("packages/tofu-four/src/lib.rs"),
            "pub mod alpha;\npub mod beta;\nmod private;\npub mod gamma;\n",
        )
        .expect("write lib");
        let manifest = parse_manifest(
            &root.path().join("packages/tofu-four/Cargo.toml"),
            Path::new("packages/tofu-four/Cargo.toml"),
        )
        .expect("parse manifest")
        .expect("first-party manifest");
        assert_eq!(manifest.modules, ["alpha", "beta", "gamma"]);
        assert_eq!(modules(&manifest.modules), "`alpha`, `beta`, `gamma`");
    }
}
