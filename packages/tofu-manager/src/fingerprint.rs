//! Report the installed native manager source and executable identities.

use std::path::Path;

use crate::source_identity;

pub const SUPERVISOR_VERSION: &str = "0.3.0";
pub const SUPERVISOR_PROTOCOL_VERSION: u32 = 2;

pub fn installed_source_fingerprint() -> &'static str {
    env!("TOFU_MANAGER_SOURCE_FINGERPRINT")
}

pub fn checkout_source_fingerprint(project: &Path) -> std::io::Result<Option<String>> {
    if !source_identity::has_checkout(project) {
        return Ok(None);
    }
    let paths = source_identity::inputs(project)?;
    source_identity::fingerprint(project, &paths).map(Some)
}

pub fn supervisor_source_fingerprint(project: &Path) -> String {
    match checkout_source_fingerprint(project) {
        Ok(Some(digest)) => digest,
        Ok(None) => installed_source_fingerprint().to_owned(),
        Err(_) => String::new(),
    }
}

pub fn binary_sha256() -> String {
    crate::certification::sha256_file(Path::new("/proc/self/exe")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_identity_matches_the_native_checkout_and_changes_with_source() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(
            checkout_source_fingerprint(&repo).unwrap().unwrap(),
            installed_source_fingerprint()
        );
        let scratch = std::env::temp_dir().join(format!(
            "tofu-manager-native-source-test-{}",
            std::process::id()
        ));
        let paths = source_identity::inputs(&repo).unwrap();
        for path in paths {
            let destination = scratch.join(&path);
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
            std::fs::copy(repo.join(path), destination).unwrap();
        }
        let original = supervisor_source_fingerprint(&scratch);
        let source = scratch.join("packages/tofu-manager/src/lib.rs");
        std::fs::write(source, b"changed native manager implementation").unwrap();
        assert_ne!(original, supervisor_source_fingerprint(&scratch));
        std::fs::remove_dir_all(scratch).unwrap();
    }
}
