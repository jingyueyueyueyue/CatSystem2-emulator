//! Focused player implementation; platform adapters depend on the public facade.
use super::*;

impl CompatibilityReport {
    pub fn from_scan(scan: &GameScan) -> Self {
        let mut resource_extensions = BTreeMap::<String, usize>::new();
        let mut binary_names = Vec::new();
        let mut count = |name: &str| {
            let Some(ext) = resource_extension(name) else { return; };
            let lower;
            let key = if ext.bytes().any(|ch| ch.is_ascii_uppercase()) {
                lower = ext.to_ascii_lowercase();
                lower.as_str()
            } else { ext };
            if let Some(value) = resource_extensions.get_mut(key) {
                *value += 1;
            } else {
                resource_extensions.insert(key.to_owned(), 1);
            }
        };
        for file in scan.resources.files() {
            let name = file.relative_path.to_string_lossy();
            count(&name);
            if is_binary_path(&file.relative_path) {
                binary_names.push(name.replace('\\', "/").to_ascii_lowercase());
            }
        }
        for archive in scan.resources.archives() {
            for entry in &archive.entries {
                count(&entry.name);
            }
        }
        let formats = |known: &[&str]| resource_extensions.keys()
            .filter(|ext| known.contains(&ext.as_str())).cloned().collect::<Vec<_>>();
        let script_formats = formats(&["kcs", "cst", "fes"]);
        let audio_extensions = formats(&["ogg", "wav", "mp3", "wma", "mid", "midi", "opus", "flac"]);
        let video_extensions = formats(&["mpg", "mpeg", "m1v", "mpv", "m2v", "webm", "avi", "mp4", "mov", "wmv", "asf"]);
        let save_formats = formats(&["css", "cs2save", "sav", "s00", "s01"]);

        let primary_executable = select_host_executable(scan).or_else(|| {
            scan.engine
                .primary_executable
                .as_ref()
                .map(|binary| binary.relative_path.to_string_lossy().replace('\\', "/"))
        });
        let pe_summary = primary_executable
            .as_deref()
            .map(|relative| read_pe_summary(&scan.root.join(relative)));
        let pe_architecture = pe_summary
            .as_ref()
            .and_then(|summary| summary.as_ref().ok())
            .map(|summary| summary.architecture.clone());
        let imported_modules = pe_summary
            .as_ref()
            .and_then(|summary| summary.as_ref().ok())
            .map(|summary| summary.imports.clone())
            .unwrap_or_default();

        let lower_imports = imported_modules
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let has_module = |needle: &str| {
            binary_names
                .iter()
                .any(|name| name.rsplit('/').next().is_some_and(|name| name == needle))
        };
        let imports_module = |needle: &str| {
            lower_imports
                .iter()
                .any(|name| name == needle || name.starts_with(&format!("{needle}.")))
        };
        let mut runtime_profiles = Vec::new();
        if has_module("cs2conf.dll") {
            runtime_profiles.push("cs2conf legacy configuration ABI".to_string());
        }
        if has_module("cs2confx.dll") {
            runtime_profiles.push("cs2confx extended/Steam configuration ABI".to_string());
        }
        if has_module("hook.dll") {
            runtime_profiles.push("hook.dll host-hook ABI".to_string());
        }
        if has_module("emotedriver.dll") {
            runtime_profiles.push("emotedriver plugin ABI".to_string());
        }
        if imports_module("dsound.dll") || imports_module("d3d8.dll") || imports_module("d3d9.dll")
        {
            runtime_profiles.push("DirectSound/legacy Direct3D host".to_string());
        }
        if imports_module("msvfw32.dll") {
            runtime_profiles.push("Video for Windows media path".to_string());
        }
        if binary_names
            .iter()
            .any(|name| name.contains("webmsplit") || name.contains("vp8decoder"))
        {
            runtime_profiles.push("DirectShow WebM/VP8 filter chain".to_string());
        }
        if binary_names
            .iter()
            .any(|name| name.contains("node") || name.contains("v8"))
            || ["js", "html", "htm", "mhtml"].iter().any(|&ext| resource_extensions.contains_key(ext))
        {
            runtime_profiles.push("embedded web/JavaScript host markers".to_string());
        }
        if imports_module("winmm.dll") {
            runtime_profiles.push("WinMM multimedia ABI".to_string());
        }

        let indexed_archives = scan
            .resources
            .archives()
            .iter()
            .filter(|archive| matches!(&archive.status, cs2_runtime::ArchiveStatus::Indexed))
            .count();
        let encrypted_archives = scan
            .resources
            .archives()
            .iter()
            .filter(|archive| {
                matches!(
                    &archive.status,
                    cs2_runtime::ArchiveStatus::Encrypted { .. }
                )
            })
            .count();
        let malformed_archives = scan
            .resources
            .archives()
            .iter()
            .filter(|archive| {
                matches!(
                    &archive.status,
                    cs2_runtime::ArchiveStatus::Malformed { .. }
                )
            })
            .count();

        let movie_decoder = movie::discover_ffmpeg().filter(|path| path.is_file());
        let movie_probe = movie::discover_ffprobe();
        let android_movie_decoder = MpegMovieHost::native_android_decoder_available();
        let mut boundaries = vec![
            "Only the simulator process is used; runtime EXE and DLL files are fingerprinted, never loaded or launched.".to_string(),
            "Hook, emotedriver, Steam, and other game-specific DLL side effects are reported as ABI markers but are not invoked.".to_string(),
        ];
        if pe_summary.as_ref().is_some_and(|summary| summary.is_err()) {
            boundaries.push("The primary executable could not be parsed as a PE image; architecture and import ABI are unknown.".to_string());
        }
        if pe_architecture
            .as_deref()
            .is_some_and(|architecture| architecture != "x86")
        {
            boundaries.push("Only x86 guest ABI behavior is currently modeled; this sample reports a different PE architecture.".to_string());
        }
        if !video_extensions.is_empty() {
            boundaries.push(if cfg!(target_os = "android") {
                if android_movie_decoder {
                    "Android libcs2_media ABI was loaded. The native FFmpeg AVIO/RGBA/PCM implementation has not been verified by this resource scan; library presence is not codec/game acceptance.".into()
                } else {
                    "Android native FFmpeg AVIO/RGBA/PCM implementation requires packaged libcs2_media and its pinned FFmpeg shared libraries. They were not loaded; movie load reports this explicitly. Windows FFmpeg executables cannot run on Android.".into()
                }
            } else { match &movie_decoder {
                Some(path) => format!(
                    "FFmpeg executable located at {}. MPEG/WebM/AVI/MP4/ASF-WMV decoding, ffprobe metadata, PTS scheduling and window presentation are implemented; the scan did not execute the decoder or verify any game movie.",
                    path.display()
                ),
                None => "MPEG/WebM/AVI/MP4/ASF-WMV playback requires installed FFmpeg and ffprobe tools (CS2_FFMPEG/CS2_FFPROBE, PATH, user tools or winget). No executable was located; play reports an error rather than simulating playback.".to_string(),
            } });
            if movie_probe.is_none() && !cfg!(target_os = "android") {
                boundaries.push("ffprobe is missing: movie loading fails with an explicit metadata-tool diagnostic; set CS2_FFPROBE or install the matching tool.".into());
            }
            boundaries.push("PCM output has WinMM on Windows and AAudio on Android; other platforms require a MovieAudioFactory. A PCM output backend does not establish video decoder availability or codec support. Seekable movie input is bounded to 4 GiB; indexed archives use the runtime bounded media stream with incremental payload decryption.".into());
        }
        if audio_extensions.iter().any(|extension| !matches!(extension.as_str(), "ogg" | "wav")) {
            boundaries.push("Standalone audio implements Ogg/Vorbis and RIFF/WAVE integer PCM, IEEE float and Microsoft ADPCM; other detected audio codecs fail explicitly. Decoder source presence is not sample acceptance.".to_string());
        }
        if !audio_extensions.is_empty() {
            boundaries.push("Kind13 sound commands share decoded PCM and physical desktop channels, including queued input, live controls, partial loop endpoints and alternate-channel transitions. PCM is bounded to 64 MiB per source; the desktop queue differs from the original four-second prefetch ring. Undocumented sound commands fail explicitly. Scan results do not verify fades, endpoint timing, device output or game audio.".to_string());
        }
        if runtime_profiles
            .iter()
            .any(|profile| profile.contains("hook.dll") || profile.contains("emotedriver"))
        {
            boundaries.push("Game-specific hook/plugin calls may alter behavior beyond the portable script and resource interfaces.".to_string());
        }
        if !script_formats.is_empty() {
            boundaries.push("A detected script format does not imply complete scene, native-call, or menu coverage.".to_string());
        }

        let window = HostCapability {
            status: if cfg!(windows) {
                "supported".to_string()
            } else {
                "windows-only".to_string()
            },
            detail: "Windows resizable window with optional wgpu presentation or Win32 GDI fallback; configured logical canvas, aspect-fit presentation, timed frame scheduling and decoded movie surface. Source implementation is not game acceptance evidence.".to_string(),
        };
        let input = HostCapability {
            status: if cfg!(windows) {
                "partial".to_string()
            } else {
                "windows-only".to_string()
            },
            detail: "Keyboard, mouse, wheel, focus and committed IME events are translated; per-game remapping and text-widget semantics are not inferred.".to_string(),
        };
        let audio = if audio_extensions.is_empty() {
            HostCapability {
                status: "not-detected".to_string(),
                detail: "No indexed Ogg/Vorbis or other recognized audio resource was found."
                    .to_string(),
            }
        } else if audio_extensions.iter().all(|extension| matches!(extension.as_str(), "ogg" | "wav")) {
            HostCapability {
                status: if cfg!(any(windows, target_os = "android")) { "implemented-unverified" } else { "output-unavailable" }.to_string(),
                detail:
                    "Ogg/Vorbis and RIFF/WAVE PCM8/16/24/32, IEEE float32/64 and Microsoft ADPCM decoding share bounded PCM, channel controls and looping, using WinMM on Windows or AAudio API26+ on Android. Codec output, device operation, app lifecycle and game playback were not verified by this scan."
                        .to_string(),
            }
        } else {
            HostCapability {
                status: "partial".to_string(),
                detail: format!(
                    "Ogg/Vorbis and RIFF/WAVE PCM, IEEE float and Microsoft ADPCM have Windows/Android output implementations; detected formats: {}. This scan does not test codec output or devices.",
                    audio_extensions.join(", ")
                ),
            }
        };
        let video = if video_extensions.is_empty() {
            HostCapability {
                status: "not-detected".to_string(),
                detail: "No indexed video resource with a recognized extension was found."
                    .to_string(),
            }
        } else {
            HostCapability {
                status: if cfg!(target_os = "android") {
                    if android_movie_decoder { "native-library-found-unverified" } else { "decoder-unavailable" }
                } else if movie_decoder.is_none() || movie_probe.is_none() {
                    "missing-decoder"
                } else if video_extensions.iter().any(|extension|
                    !matches!(extension.as_str(), "mpg" | "mpeg" | "m1v" | "mpv" | "m2v" | "webm" | "wmv" | "asf" | "avi" | "mp4" | "mov"))
                {
                    "partial"
                } else { "decoder-found-unverified" }.to_string(),
                detail: if cfg!(target_os = "android") {
                    format!("Detected {}. Android uses native libcs2_media/FFmpeg C APIs with archive AVIO, RGBA frames and AAudio PCM. Libraries loaded: {android_movie_decoder}. No decoder, APK or game playback was exercised by this scan.", video_extensions.join(", "))
                } else { format!(
                    "Detected {}. MPEG program/elementary streams, WebM, AVI, MP4 and ASF/WMV use external FFmpeg/ffprobe, decoded RGBA/PCM, PTS clocks and the desktop event loop. Executable discovery is not a codec or game acceptance test.",
                    video_extensions.join(", ")
                ) },
            }
        };
        let saves = HostCapability {
            status: "partial".to_string(),
            detail: "CSS container and file operations have portable host support; complete title-menu save/load behavior and game-specific side effects are not established.".to_string(),
        };
        let configuration_resources = scan
            .config_candidates
            .iter()
            .map(|candidate| candidate.requested_name.clone())
            .collect::<Vec<_>>();

        Self {
            engine_family: format!("{:?}", scan.engine.family),
            detected_variant: format!("{:?}", scan.engine.variant),
            primary_executable,
            pe_architecture,
            imported_modules,
            runtime_profiles,
            resource_extensions,
            script_formats,
            audio_formats: audio_extensions,
            video_formats: video_extensions,
            save_formats,
            archive_count: scan.resources.archives().len(),
            indexed_archives,
            encrypted_archives,
            malformed_archives,
            configuration_resources,
            window,
            input,
            audio,
            video,
            saves,
            boundaries,
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires CS2_BENCH_GAME; enable perf-allocations for caller-thread allocation counts"]
fn benchmark_session_and_report() -> Result<()> {
    let game = std::env::var_os("CS2_BENCH_GAME").context("expected CS2_BENCH_GAME")?;
    let scratch = crate::tests::TempDir::new();
    for sample in 0..10 {
        let started = std::time::Instant::now();
        let player = HeadlessPlayer::open_with_save_root(&game, &scratch.0)?;
        let open_us = started.elapsed().as_micros();
        let started = std::time::Instant::now();
        let (report, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
            player.compatibility_report()
        });
        let report_us = started.elapsed().as_micros();
        if sample >= 2 {
            println!("startup sample={sample} open_us={open_us} report_us={report_us} signature={} {}",
                player.scan().engine.signature, detail.rows(0, sample, 0).trim());
            println!("compatibility_fields {report:?}");
        }
    }
    Ok(())
}
