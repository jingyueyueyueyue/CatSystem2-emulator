#[path = "../cli/build.rs"]
mod windows_manifest;

fn main() {
    println!("cargo:rerun-if-env-changed=CS2_REPLAY_EXTERNAL_MANIFEST");
    if std::env::var_os("CARGO_FEATURE_DIAGNOSTICS").is_some()
        && !std::env::var_os("CS2_REPLAY_EXTERNAL_MANIFEST").is_some_and(|value| value == "1")
    {
        windows_manifest::link("../cli/windows.manifest", "rustc-link-arg-examples");
    }
}
