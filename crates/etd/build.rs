//! Writes the build's revision into the program (`etd::revision::this`).
#[path = "src/revision.rs"]
#[allow(dead_code)] // `this` is for the program, not for this script
mod revision;

use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root.canonicalize().unwrap_or(root);
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/revision.rs");
    println!("cargo:rerun-if-env-changed=ETD_REVISION");
    for path in revision::inputs(&root) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let found = revision::find(&root, std::env::var("ETD_REVISION").ok().as_deref());
    // Always set, also empty: else one in the shell would take its place.
    println!("cargo:rustc-env=ETD_BUILD_REVISION={}", found.unwrap_or_default());
}
