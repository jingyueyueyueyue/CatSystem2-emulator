"""Build paired Android renderer APKs with compatible hosts and one media payload.

This focused performance workflow reuses FFmpeg libraries and their notices
from an existing APK. Rust and the JNI bridge are rebuilt for each source tree.
It performs no game-file hashing and never changes installed application data.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
from datetime import datetime
from pathlib import Path
from zipfile import ZipFile

from android_workspace import (
    ANDROID_LOCAL_FILES, ROOT, ascii_path, default_sdk, gradle_wrapper_command,
)
from generate_android_host_contract import fnv


def isolate_test_launcher(project: Path) -> None:
    """Benchmarks launch PlayerActivity directly. Keep the regular library icon unique."""
    launcher = project / "launcher"
    if 'applicationId = "io.jingyue.shiori.perf"' not in (launcher / "build.gradle.kts").read_text("utf-8"):
        raise ValueError("Expected the isolated performance application ID")
    manifest = launcher / "src/main/AndroidManifest.xml"
    text = manifest.read_text(encoding="utf-8")
    isolated = text.replace('android:label="Shiori"', 'android:label="Shiori Perf"')
    isolated = re.sub(r'^\s*<category android:name="android\.intent\.category\.LAUNCHER"\s*/>\s*$',
                      '', isolated, flags=re.MULTILINE)
    if "android.intent.category.LAUNCHER" in isolated:
        raise ValueError("Unexpected performance launcher intent filter")
    if isolated != text:
        manifest.write_text(isolated, encoding="utf-8")


def package_shiori(args: argparse.Namespace, native_apk: Path, host: Path | None = None) -> Path:
    project = args.cache / "shiori"
    if not project.exists():
        shutil.copytree(args.shiori_host, project, ignore=shutil.ignore_patterns(
            ".git", ".gradle", ".kotlin", "build", "local.properties"))
        (project / "local.properties").write_text(
            "sdk.dir=" + ascii_path(args.sdk).as_posix() + "\n", encoding="utf-8")
        launcher = project / "launcher/build.gradle.kts"
        source = launcher.read_text(encoding="utf-8")
        original = 'applicationId = "io.jingyue.shiori"'
        if source.count(original) != 1:
            raise ValueError("Expected the standard Shiori application ID")
        launcher.write_text(source.replace(original, 'applicationId = "io.jingyue.shiori.perf"'),
                            encoding="utf-8")
        manifest = project / "engine-cs2/src/main/AndroidManifest.xml"
        source = manifest.read_text(encoding="utf-8")
        start = source.index('android:name="org.catsystem2.player.PlayerActivity"')
        end = source.index("/>", start)
        activity = source[start:end].replace('android:exported="false"', 'android:exported="true"')
        manifest.write_text(source[:start] + activity + source[end:], encoding="utf-8")
    isolate_test_launcher(project)
    if host is not None:
        shutil.copy2(host / "app/src/main/java/org/catsystem2/player/HostWire.java",
                     project / "engine-cs2/src/main/java/org/catsystem2/player/HostWire.java")
    payload = project / "engine-cs2/src/main/jniLibs/arm64-v8a"
    with ZipFile(native_apk) as apk:
        for name in ("libcs2_android.so", "libcs2_android_bridge.so"):
            (payload / name).write_bytes(apk.read("lib/arm64-v8a/" + name))
    env = os.environ | {"JAVA_HOME": str(args.java_home)}
    with (native_apk.parent / "shiori-assemble.log").open("wb") as log:
        subprocess.run([str(project / "gradlew.bat"), ":launcher:assembleDebug", "--offline",
                        "--no-daemon", "--no-build-cache", "--no-configuration-cache",
                        "--console=plain", "--max-workers=2", "--rerun-tasks"], cwd=project, env=env,
                       stdout=log, stderr=subprocess.STDOUT, check=True)
    output = native_apk.parent / "shiori-perf.apk"
    shutil.copyfile(project / "launcher/build/outputs/apk/debug/launcher-debug.apk", output)
    return output


def build(args: argparse.Namespace) -> None:
    args.cache = args.cache.expanduser().resolve()
    if not str(args.cache).isascii():
        raise ValueError("--cache must resolve to an ASCII directory for Cargo/NDK/Gradle")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    target = (args.cargo_target or args.cache / "target").expanduser().resolve()
    if not str(target).isascii():
        raise ValueError("--cargo-target must resolve to an ASCII directory")
    staging = args.cache.resolve() / "paired-apk"
    staging.mkdir(parents=True, exist_ok=True)
    media = staging / "media-libs"
    notices = staging / "media-notices"
    media.mkdir(exist_ok=True)
    notices.mkdir(exist_ok=True)
    with ZipFile(args.media_apk) as apk:
        for entry in apk.infolist():
            name = Path(entry.filename)
            if entry.filename.startswith("lib/arm64-v8a/") and name.suffix == ".so" \
                    and name.name not in {"libcs2_android.so", "libcs2_android_bridge.so"}:
                path = media / "arm64-v8a" / name.name
            elif entry.filename.startswith("assets/third-party/") and not entry.is_dir():
                path = notices / Path(entry.filename).relative_to("assets")
            else:
                continue
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(apk.read(entry))
    env = os.environ.copy()
    sdk = ascii_path(args.sdk)
    ndk = sdk / "ndk/28.2.13676358/toolchains/llvm/prebuilt/windows-x86_64/bin"
    cargo = Path.home() / ".cargo/bin/cargo.exe"
    env.update({
        "ANDROID_HOME": str(sdk), "ANDROID_SDK_ROOT": str(sdk),
        "JAVA_HOME": str(args.java_home),
        "CARGO_TARGET_DIR": str(target),
        "CARGO_INCREMENTAL": "0", "CS2_BUILD_STAGE": "integration",
        "CC_aarch64_linux_android": str(ndk / "aarch64-linux-android26-clang.cmd"),
        "AR_aarch64_linux_android": str(ndk / "llvm-ar.exe"),
        "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER": str(ndk / "aarch64-linux-android26-clang.cmd"),
        "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER": "C:/msys64/mingw64/bin/gcc.exe",
        "CC_x86_64_pc_windows_gnu": "C:/msys64/mingw64/bin/gcc.exe",
        "RUSTFLAGS": "-C link-arg=-Wl,-z,max-page-size=16384",
        "CS2_ANDROID_MEDIA_LIBS": media.as_posix(),
        "CS2_ANDROID_MEDIA_NOTICES": notices.as_posix(),
    })
    env["PATH"] = os.pathsep.join([str(cargo.parent), "C:/msys64/mingw64/bin",
                                  str(args.java_home / "bin"), str(ndk), env.get("PATH", "")])
    stages = [args.stage] if args.stage != "both" else ["before", "after"]
    for label in stages:
        source = getattr(args, label + "_source").resolve()
        host_source = source / "android"
        if not (host_source / "settings.gradle").is_file() and not (host_source / "settings.gradle.kts").is_file():
            host_source = ROOT / "simulator/android"
        project = staging / label / "project"
        shutil.copytree(host_source, project, dirs_exist_ok=True,
                        ignore=shutil.ignore_patterns(*ANDROID_LOCAL_FILES))
        (project / "local.properties").write_text(
            "sdk.dir=" + sdk.as_posix() + "\n", encoding="utf-8")
        previous_java = os.environ.get("JAVA_HOME")
        os.environ["JAVA_HOME"] = str(args.java_home)
        try:
            gradle = gradle_wrapper_command(project)
        finally:
            if previous_java is None:
                os.environ.pop("JAVA_HOME", None)
            else:
                os.environ["JAVA_HOME"] = previous_java

        schema = source / "android/host_wire_schema.json"
        if not schema.exists():
            schema.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(project / "host_wire_schema.json", schema)
        elif schema.read_bytes() != (project / "host_wire_schema.json").read_bytes():
            raise ValueError(f"{label} host schema differs from its Rust ABI schema: {host_source}")
        header = (project / "app/src/main/cpp/cs2_android_ffi.h").read_text(encoding="ascii")
        signature = re.search(r"CS2_ANDROID_WIRE_SIGNATURE UINT64_C\(0x([0-9a-f]+)\)", header)
        if signature is None or int(signature[1], 16) != fnv(schema.read_bytes()):
            raise ValueError(f"{label} HostWire signature does not match its schema bytes: {schema}")
        result = output / label
        result.mkdir(exist_ok=True)
        for old in (result / "build.json", result / "rust-release.log", result / "assemble.log"):
            if old.exists():
                stamp = datetime.now().strftime("%Y%m%d_%H%M%S_%f")
                old.rename(result / f"{stamp}_{old.name}")
        record = {
            "schema": "cs2-android-render-regression-build/v1", "variant": label,
            "source": str(source), "profile": "release", "diagnostics": True,
            "host_source": str(host_source), "host_project": str(project), "media_apk": str(args.media_apk.resolve()),
            "started_at": datetime.now().astimezone().isoformat(), "steps": [],
        }
        receipt = result / "build.json"
        def run(name: str, command: list[str], cwd: Path) -> None:
            record["steps"].append({"name": name, "command": command})
            receipt.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
            print(f"{label}: {name}", flush=True)
            with (result / (name + ".log")).open("w", encoding="utf-8") as log:
                process = subprocess.run(command, cwd=ascii_path(cwd), env=env,
                                         stdout=log, stderr=log)
            record["steps"][-1]["returncode"] = process.returncode
            if process.returncode:
                record["status"] = "failed"
                receipt.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
                raise RuntimeError(f"{label} {name} failed; see {result / (name + '.log')}")
        run("rust-release", [str(cargo), "build", "--locked", "--profile", "release",
                            "--target", "aarch64-linux-android", "-p", "cs2-android",
                            "--features", "diagnostics"], source)
        rust = staging / label / "rust-libs/arm64-v8a"
        rust.mkdir(parents=True, exist_ok=True)
        built = target / "aarch64-linux-android/release/libcs2_android.so"
        shutil.copy2(built, rust / built.name)
        env["CS2_ANDROID_RUST_LIBS"] = rust.parent.as_posix()
        env["CS2_ANDROID_BUILD_ROOT"] = (staging / label / "app").as_posix()
        run("assemble", [*gradle, "--no-daemon", "--project-cache-dir", str(staging / label / "gradle-cache"),
                         "-p", str(project), ":app:assembleDebug", "--rerun-tasks"], source)
        apk = staging / label / "app/outputs/apk/debug/app-debug.apk"
        shutil.copy2(apk, result / "cs2-player.apk")
        record.update(status="built", apk=str(result / "cs2-player.apk"),
                      apk_bytes=apk.stat().st_size,
                      finished_at=datetime.now().astimezone().isoformat())
        if args.shiori_host is not None:
            record["shiori_apk"] = str(package_shiori(args, result / "cs2-player.apk", project))
        receipt.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
        print(f"{label}: built {result / 'cs2-player.apk'}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before-source", type=Path, required=True, help="Frozen simulator directory")
    parser.add_argument("--after-source", type=Path, required=True, help="Frozen simulator directory")
    parser.add_argument("--media-apk", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cache", type=Path, required=True, help="ASCII build directory outside the workspace")
    parser.add_argument("--cargo-target", type=Path, help="Reuse an ASCII Cargo target directory")
    parser.add_argument("--sdk", type=Path, default=default_sdk())
    parser.add_argument("--java-home", type=Path, default=Path("C:/Program Files/Java/jdk-17"))
    parser.add_argument("--stage", choices=["before", "after", "both"], default="both")
    parser.add_argument("--shiori-host", type=Path, help="Shiori source copied into the benchmark cache")
    parser.add_argument("--package-existing", type=Path, help="Package an existing paired CS2 APK with Shiori")
    args = parser.parse_args()
    if args.package_existing is not None:
        if args.shiori_host is None:
            parser.error("--package-existing requires --shiori-host")
        print(package_shiori(args, args.package_existing.resolve()))
    else:
        build(args)


if __name__ == "__main__":
    main()
