use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    // The Windows host test harness links desktop's common-control consumers.
    // Reuse the player's manifest so its static GetWindowSubclass import binds
    // to Common Controls 6 before the executable's entry point is reached.
    println!("cargo:rerun-if-changed=../cli/windows.manifest");
    println!("cargo:rerun-if-env-changed=WINDRES");
    let target = env::var("TARGET").expect("Cargo TARGET");
    if !target.contains("windows") { return; }
    let source = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("crate directory"))
        .join("../cli/windows.manifest");
    if target.ends_with("msvc") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", source.display());
        return;
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    fs::copy(source, output.join("host-tests.manifest")).expect("copy Windows host test manifest");
    fs::write(output.join("host-tests.rc"), "1 24 \"host-tests.manifest\"\n")
        .expect("write Windows host test manifest resource script");
    let compiler = env::var_os("WINDRES").unwrap_or_else(|| {
        let installed = PathBuf::from("C:/msys64/mingw64/bin/windres.exe");
        if installed.is_file() { installed.into_os_string() } else { "windres".into() }
    });
    let resource = output.join("host-tests-resource.o");
    let status = Command::new(compiler).current_dir(&output)
        .args(["-i", "host-tests.rc", "-O", "coff", "-o"])
        .arg(&resource).status().expect("run windres for Windows host test manifest");
    assert!(status.success(), "Windows host test manifest resource compilation failed");
    // rustc-link-arg-tests only selects integration test targets; the shared
    // library's unit-test harness needs the package-wide linker argument.
    println!("cargo:rustc-link-arg={}", resource.display());
}
