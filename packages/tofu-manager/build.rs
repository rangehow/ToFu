//! Bind the native manager executable to its source generation.
#[allow(dead_code)]
#[path = "src/source_identity.rs"]
mod source_identity;

fn main() {
    let crate_root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = crate_root
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root");
    let paths = source_identity::inputs(root).expect("enumerate manager source inputs");
    for path in &paths {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
    println!(
        "cargo:rerun-if-changed={}",
        crate_root.join("src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        crate_root.join("src/manager").display()
    );
    let source =
        source_identity::fingerprint(root, &paths).expect("fingerprint manager source inputs");
    println!("cargo:rustc-env=TOFU_MANAGER_SOURCE_FINGERPRINT={source}");
}
