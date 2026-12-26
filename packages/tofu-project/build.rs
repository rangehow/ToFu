//! Bind the landing tool to the source generation it was built from.
//!
//! `tofu-project-cli land` / `recover-landing` are executed binaries: a binary
//! built before a landing fix was merged silently reinstates the fixed-away
//! behavior. Embedding the digest of the crate source lets the running binary
//! refuse when the checkout it lands into carries a source generation it was
//! not built from, instead of publishing with pre-fix code.

#[allow(dead_code)]
#[path = "src/landing_source_pin/source_identity.rs"]
mod source_identity;

use std::env;
use std::path::PathBuf;

fn main() {
    let crate_root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("crate directory"));
    let root = crate_root
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root");
    let paths = source_identity::inputs(root).expect("enumerate tofu-project source inputs");
    for path in &paths {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
    println!(
        "cargo:rerun-if-changed={}",
        crate_root.join("src").display()
    );
    let fingerprint =
        source_identity::fingerprint(root, &paths).expect("fingerprint tofu-project source");
    let literals = source_identity::declared_literals(root, &paths)
        .expect("extract declared landing-fix literals");
    println!("cargo:rustc-env=TOFU_PROJECT_SOURCE_FINGERPRINT={fingerprint}");
    println!(
        "cargo:rustc-env=TOFU_PROJECT_COMPILED_LANDING_FIXES={}",
        literals.join(" ")
    );
}
