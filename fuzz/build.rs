// The seed generator includes `../tests/helpers/media.rs`, which reads `env!("CARGO_TARGET_TMPDIR")` (set by cargo only
// for integration tests). Give it a scratch directory inside this crate's `target/`.
fn main() {
    let dir =
        std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("target/tmp");
    println!("cargo:rustc-env=CARGO_TARGET_TMPDIR={}", dir.display());
    println!("cargo:rerun-if-changed=build.rs");
}
