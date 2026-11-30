// The release workflow sets SIGNET_VERSION to the tag without its `v`
// (for example `0.1.1`). Local builds fall back to the crate version.
fn main() {
    println!("cargo:rerun-if-env-changed=SIGNET_VERSION");
    let version =
        std::env::var("SIGNET_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=SIGNET_VERSION={version}");
}
