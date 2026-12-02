//! Embed the repository root `VERSION` at compile time so `tofu version`
//! remains accurate even when invoked outside a source checkout.

use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root_version_path = manifest_dir.join("../../VERSION");
    println!("cargo:rerun-if-changed={}", root_version_path.display());

    let app_version = std::fs::read_to_string(&root_version_path)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());

    println!("cargo:rustc-env=TOFU_APP_VERSION={app_version}");
}
