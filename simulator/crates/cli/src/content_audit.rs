use anyhow::{Context, Result};
use cs2_formats::{AnmFile, CstlTable, HgFile, MpegProgramStream, OggVorbis};
use cs2_runtime::{ArchiveStatus, GameRoot, ResourceIndex, ResourceLocation};
use cs2_script::{CstDocument, FesProgram, KcsProgram};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[path = "content_compatibility.rs"]
mod compatibility;
#[path = "preflight.rs"]
pub mod preflight;
use compatibility::{CompatibilityAudit, FesCommandEvidence, FesObjectEvidence};

#[derive(Debug, Serialize)]
pub struct WorkspaceAudit {
    pub schema_version: &'static str,
    pub status: &'static str,
    pub game_count: usize,
    pub games: Vec<GameAudit>,
}

#[derive(Debug, Serialize)]
pub struct GameAudit {
    pub root: PathBuf,
    pub variant: String,
    pub fingerprint: String,
    pub file_count: usize,
    pub archives: ArchiveAudit,
    pub resources: BTreeMap<String, u64>,
    pub scripts: ScriptAudit,
    pub compatibility: CompatibilityAudit,
    pub samples: BTreeMap<String, Vec<FormatProbe>>,
    pub diagnostics: Vec<AuditDiagnostic>,
}

#[derive(Debug, Default, Serialize)]
pub struct ArchiveAudit {
    pub total: usize,
    pub indexed: usize,
    pub encrypted_without_seed: usize,
    pub non_kif: usize,
    pub malformed: usize,
    pub indexed_entries: u64,
    pub entries_by_extension: BTreeMap<String, u64>,
    pub selected_name_seeds: BTreeMap<String, String>,
}

#[derive(Debug, Default, Serialize)]
pub struct ScriptAudit {
    pub kcs_files: u64,
    pub cst_files: u64,
    pub cstl_files: u64,
    pub cst_record_kinds: BTreeMap<String, u64>,
    pub cst_commands: BTreeMap<String, CstCommandAudit>,
    pub cstl_languages: BTreeMap<String, u64>,
    pub cstl_rows: u64,
    pub cstl_with_trailing_bytes: u64,
    pub fes_files: u64,
    pub anm_files: u64,
    pub parse_failures: u64,
    pub opcodes: BTreeMap<String, u64>,
    pub native_calls: BTreeMap<String, NativeCallCount>,
    /// Keep program identity and instruction offsets: numeric slots alone
    /// cannot distinguish ordinary, motion and particle callback tables.
    pub kcs_programs: Vec<KcsProgramAudit>,
    pub fes_objects: Vec<FesObjectEvidence>,
    pub fes_commands: BTreeMap<String, FesCommandEvidence>,
    pub particle_plugins: Vec<compatibility::ParticlePluginEvidence>,
}

#[derive(Debug, Serialize)]
pub struct CstCommandAudit {
    pub occurrences: u64,
    pub first_resource: String,
    pub first_record: usize,
}

#[derive(Debug, Serialize)]
pub struct KcsProgramAudit {
    pub resource: String,
    pub runtime_scope: bool,
    pub program_version_raw: u32,
    pub program_version: String,
    pub host_table_hint: &'static str,
    pub host_table_evidence: &'static str,
    pub instruction_count: usize,
    pub native_calls: Vec<NativeCallSite>,
}

#[derive(Debug, Serialize)]
pub struct NativeCallSite {
    pub instruction_offset: usize,
    pub index: Option<u32>,
    pub argument_bytes: Option<u32>,
    pub index_flags: u8,
    pub index_payload: u32,
    pub argument_flags: u8,
    pub argument_payload: u32,
}

#[derive(Debug, Default, Serialize)]
pub struct NativeCallCount {
    pub call_sites: u64,
    pub argument_bytes: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FormatProbe {
    pub resource: String,
    pub status: String,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AuditDiagnostic {
    pub resource: String,
    pub message: String,
}

const MAX_PROBES_PER_FORMAT: usize = 4;
const PATCH_COMPONENTS: &[&str] = &[
    "backup",
    "directx",
    "patch",
    "patches",
    "tool",
    "tools",
    "原版备份",
    "补丁",
    "补丁＆附件",
    "補丁",
];

pub fn audit_workspace(paths: &[PathBuf]) -> Result<WorkspaceAudit> {
    let mut games = Vec::with_capacity(paths.len());
    for path in paths {
        games.push(audit_game(path)?);
    }
    Ok(WorkspaceAudit {
        schema_version: "1.1.0",
        status: if games.iter().all(|game| game.diagnostics.is_empty()) {
            "scan-complete"
        } else {
            "scan-complete-with-diagnostics"
        },
        game_count: games.len(),
        games,
    })
}

pub fn audit_game(path: &Path) -> Result<GameAudit> {
    let root =
        GameRoot::open(path).with_context(|| format!("open game directory {}", path.display()))?;
    let scan = root.scan().context("scan game resources")?;
    let resources = &scan.resources;
    let mut archive_audit = ArchiveAudit {
        total: resources.archives().len(),
        ..ArchiveAudit::default()
    };
    let mut resource_counts = BTreeMap::new();
    let mut scripts = ScriptAudit::default();
    let mut samples = BTreeMap::<String, Vec<FormatProbe>>::new();
    let mut diagnostics = Vec::new();

    for file in resources.files() {
        if excluded_path(&file.relative_path) {
            continue;
        }
        let extension =
            extension_bytes(file.relative_path.as_os_str().to_string_lossy().as_bytes());
        if let Some(extension) = extension {
            *resource_counts.entry(extension.clone()).or_insert(0) += 1;
            if matches!(extension.as_str(), "kcs" | "cst" | "cstl" | "fes" | "anm" | "ppi") {
                let name = file.relative_path.to_string_lossy().to_string();
                let path = resources.root().join(&file.relative_path);
                let candidate = resources.candidates(&name).iter().find(|candidate| {
                    matches!(&candidate.location, ResourceLocation::File { path: source } if *source == path)
                });
                let bytes = candidate.context("loose file is absent from the resource index")
                    .and_then(|candidate| resources.read_candidate(candidate).map_err(Into::into));
                match bytes {
                    Ok(bytes) => {
                        audit_script(&bytes, &extension, &name, &mut scripts, &mut diagnostics)
                    }
                    Err(error) => diagnostics.push(AuditDiagnostic {
                        resource: name,
                        message: format!("read loose script: {error}"),
                    }),
                }
            }
            if is_probe_extension(&extension) {
                if should_probe(&samples, &extension) {
                    let name = file.relative_path.to_string_lossy().to_string();
                    let probe = probe_loose(resources, &file.relative_path, &extension, &name);
                    record_probe(&mut samples, &extension, probe);
                }
            }
        }
    }

    for (archive_index, archive) in resources.archives().iter().enumerate() {
        if excluded_path(&archive.path) {
            continue;
        }
        match &archive.status {
            ArchiveStatus::Indexed => {
                archive_audit.indexed += 1;
                archive_audit.indexed_entries += archive.entries.len() as u64;
                if let Some(seed) = archive.name_seed {
                    archive_audit.selected_name_seeds.insert(
                        archive.path.to_string_lossy().to_string(),
                        format!(
                            "{seed:#010x} score={}",
                            archive.name_seed_score.unwrap_or_default()
                        ),
                    );
                }
            }
            ArchiveStatus::Encrypted { .. } => {
                archive_audit.encrypted_without_seed += 1;
                continue;
            }
            ArchiveStatus::NotAnArchive => {
                archive_audit.non_kif += 1;
                continue;
            }
            ArchiveStatus::Malformed { reason } => {
                archive_audit.malformed += 1;
                diagnostics.push(AuditDiagnostic {
                    resource: archive.path.to_string_lossy().to_string(),
                    message: format!("malformed archive: {reason}"),
                });
                continue;
            }
        }
        for (entry_index, entry) in archive.entries.iter().enumerate() {
            if excluded_resource_name(entry.raw_name.as_slice()) {
                continue;
            }
            let Some(extension) = extension_bytes(&entry.raw_name) else {
                continue;
            };
            *archive_audit
                .entries_by_extension
                .entry(extension.clone())
                .or_insert(0) += 1;
            *resource_counts.entry(extension.clone()).or_insert(0) += 1;
            let name = format!(
                "{}::{}",
                archive.path.to_string_lossy(),
                String::from_utf8_lossy(&entry.raw_name)
            );
            match extension.as_str() {
                "kcs" | "cst" | "cstl" | "fes" | "anm" | "ppi" => {
                    match resources.read_archive_entry_at(archive_index, entry_index) {
                        Ok(bytes) => {
                            audit_script(&bytes, &extension, &name, &mut scripts, &mut diagnostics)
                        }
                        Err(error) => diagnostics.push(AuditDiagnostic {
                            resource: name,
                            message: format!("read script entry: {error}"),
                        }),
                    }
                }
                _ if is_probe_extension(&extension) => {
                    if should_probe(&samples, &extension) {
                        match resources.read_archive_entry_at(archive_index, entry_index) {
                            Ok(bytes) => {
                                let probe = probe_payload(&bytes, &extension, &name);
                                record_probe(&mut samples, &extension, probe);
                            }
                            Err(error) => {
                                record_probe(
                                    &mut samples,
                                    &extension,
                                    FormatProbe {
                                        resource: name,
                                        status: "read-error".to_string(),
                                        detail: Some(error.to_string()),
                                    },
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    for diagnostic in resources.diagnostics() {
        diagnostics.push(AuditDiagnostic {
            resource: diagnostic.path.to_string_lossy().to_string(),
            message: diagnostic.message.clone(),
        });
    }

    let compatibility = compatibility::audit_capabilities(&scan, &scripts);
    Ok(GameAudit {
        root: scan.root,
        variant: format!("{:?}", scan.engine.variant),
        fingerprint: scan.engine.signature,
        file_count: resources.files().len(),
        archives: archive_audit,
        resources: resource_counts,
        scripts,
        compatibility,
        samples,
        diagnostics,
    })
}

fn audit_script(
    bytes: &[u8],
    extension: &str,
    name: &str,
    audit: &mut ScriptAudit,
    diagnostics: &mut Vec<AuditDiagnostic>,
) {
    let result: std::result::Result<(), String> = match extension {
        "ppi" => {
            compatibility::audit_particle_plugin(bytes,name,audit);
            Ok(())
        }
        "kcs" => {
            audit.kcs_files += 1;
            match KcsProgram::parse(bytes) {
                Ok(program) => {
                    let version = program.header.program_version;
                    let mut identity = KcsProgramAudit {
                        resource: name.to_owned(),
                        runtime_scope: name.replace('\\', "/").to_ascii_lowercase() != "inst/inst.kcs",
                        program_version_raw: version,
                        program_version: format!("{}.{}", version & 0xffff, version >> 16),
                        host_table_hint: host_table_hint(name),
                        host_table_evidence: "mount/path category hint; runtime registration not verified",
                        instruction_count: program.instructions.len(),
                        native_calls: Vec::new(),
                    };
                    for instruction in program.instructions {
                        if identity.runtime_scope {
                            *audit.opcodes.entry(format!("{:#04x}", instruction.opcode)).or_insert(0) += 1;
                        }
                        if instruction.opcode == 0x2b
                            && instruction.operands.len() == 2
                        {
                            let index_operand = instruction.operands[0];
                            let argument_operand = instruction.operands[1];
                            let index = matches!(index_operand.flags.bits(), 3 | 0x23)
                                .then_some(index_operand.payload);
                            let argument_bytes = matches!(argument_operand.flags.bits(), 3 | 0x23)
                                .then_some(argument_operand.payload);
                            identity.native_calls.push(NativeCallSite {
                                instruction_offset: instruction.offset,
                                index,
                                argument_bytes,
                                index_flags: index_operand.flags.bits(),
                                index_payload: index_operand.payload,
                                argument_flags: argument_operand.flags.bits(),
                                argument_payload: argument_operand.payload,
                            });
                            if let (Some(native), Some(argument_bytes)) = (index, argument_bytes)
                                && identity.runtime_scope
                            {
                                let count = audit.native_calls.entry(native.to_string()).or_default();
                                count.call_sites += 1;
                                *count.argument_bytes.entry(argument_bytes.to_string()).or_insert(0) += 1;
                            }
                        }
                    }
                    audit.kcs_programs.push(identity);
                    Ok(())
                }
                Err(error) => Err(error.to_string()),
            }
        }
        "cst" => {
            audit.cst_files += 1;
            CstDocument::parse(bytes)
                .map(|document| {
                    for (index, record) in document.records.iter().enumerate() {
                        *audit.cst_record_kinds.entry(format!("{:#04x}", record.kind)).or_default() += 1;
                        if record.kind == 0x30 {
                            audit_cst_command(&record.text, name, index, &mut audit.cst_commands);
                        }
                    }
                })
                .map_err(|error| error.to_string())
        }
        "cstl" => {
            audit.cstl_files += 1;
            CstlTable::parse_prefix(bytes)
                .map(|(table, consumed)| {
                    for language in table.languages {
                        *audit.cstl_languages.entry(language).or_default() += 1;
                    }
                    audit.cstl_rows += table.messages.len() as u64;
                    audit.cstl_with_trailing_bytes += u64::from(consumed < bytes.len());
                })
                .map_err(|error| error.to_string())
        }
        "fes" => {
            audit.fes_files += 1;
            FesProgram::parse(bytes)
                .map(|program| compatibility::audit_fes_program(&program, name, audit))
                .map_err(|error| error.to_string())
        }
        "anm" => {
            audit.anm_files += 1;
            AnmFile::parse(bytes)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        _ => Ok(()),
    };
    if let Err(message) = result {
        audit.parse_failures += 1;
        diagnostics.push(AuditDiagnostic {
            resource: name.to_string(),
            message: format!("{extension} parse failed: {message}"),
        });
    }
}

fn audit_cst_command(
    mut bytes: &[u8], name: &str, index: usize, commands: &mut BTreeMap<String, CstCommandAudit>,
) {
    loop {
        bytes = bytes.trim_ascii_start();
        let Some(head) = cst_command_head(bytes) else { break };
        commands.entry(head).or_insert_with(|| CstCommandAudit {
            occurrences: 0,
            first_resource: name.to_owned(),
            first_record: index,
        }).occurrences += 1;
        let Some(condition) = bytes.strip_prefix(b"if").map(<[u8]>::trim_ascii_start)
            .filter(|tail| tail.first() == Some(&b'(')) else { break };
        let mut depth = 0;
        let Some(end) = condition.iter().position(|byte| match byte {
            b'(' => { depth += 1; false }
            b')' => { depth -= 1; depth == 0 }
            _ => false,
        }) else { break };
        bytes = &condition[end + 1..];
    }
}

fn cst_command_head(bytes: &[u8]) -> Option<String> {
    if bytes.first() == Some(&b'#') {
        return Some("#assignment".into());
    }
    let head = bytes.split(|byte| byte.is_ascii_whitespace() || *byte == b'(').next()?;
    (!head.is_empty()).then(|| String::from_utf8_lossy(head).to_ascii_lowercase())
}

fn host_table_hint(resource: &str) -> &'static str {
    let normalized = resource.replace('\\', "/").to_ascii_lowercase();
    for component in normalized.split(['/', ':']).filter(|part| !part.is_empty()) {
        match component {
            "mot" | "mot.int" | "motion" => return "motion",
            "ptcl" | "ptcl.int" | "particle" => return "particle",
            "kcs" | "kcs.int" => return "ordinary",
            _ => {}
        }
    }
    "unknown"
}

fn probe_loose(
    resources: &ResourceIndex,
    relative: &Path,
    extension: &str,
    name: &str,
) -> FormatProbe {
    let path = resources.root().join(relative);
    let result = File::open(&path)
        .and_then(|mut file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .map(|bytes| probe_payload(&bytes, extension, name))
        .unwrap_or_else(|error| FormatProbe {
            resource: name.to_string(),
            status: "read-error".to_string(),
            detail: Some(error.to_string()),
        });
    result
}

fn probe_payload(bytes: &[u8], extension: &str, name: &str) -> FormatProbe {
    let result = match extension {
        "hg2" | "hg3" => HgFile::parse(bytes)
            .map(|file| format!("frames={} version={:#x}", file.frames.len(), file.version))
            .map_err(|error| error.to_string()),
        "ogg" => OggVorbis::metadata(bytes)
            .map(|metadata| {
                format!(
                    "sample_rate={} channels={}",
                    metadata.sample_rate, metadata.channels
                )
            })
            .map_err(|error| error.to_string()),
        "mpg" | "mpeg" | "m1v" | "mp4" | "webm" | "avi" | "wmv" => MpegProgramStream::probe(bytes)
            .map(|stream| {
                format!(
                    "video_streams={} audio_streams={} duration_seconds={:?}",
                    stream.video_stream_ids.len(),
                    stream.audio_stream_ids.len(),
                    stream.duration_seconds
                )
            })
            .map_err(|error| error.to_string()),
        _ => Ok("recognized by extension only".to_string()),
    };
    match result {
        Ok(detail) => FormatProbe {
            resource: name.to_string(),
            status: "parsed".to_string(),
            detail: Some(detail),
        },
        Err(error) => FormatProbe {
            resource: name.to_string(),
            status: "unsupported-or-invalid".to_string(),
            detail: Some(error),
        },
    }
}

fn record_probe(
    samples: &mut BTreeMap<String, Vec<FormatProbe>>,
    extension: &str,
    probe: FormatProbe,
) {
    let entries = samples.entry(extension.to_string()).or_default();
    if entries.len() < MAX_PROBES_PER_FORMAT {
        entries.push(probe);
    }
}

fn should_probe(samples: &BTreeMap<String, Vec<FormatProbe>>, extension: &str) -> bool {
    samples
        .get(extension)
        .is_none_or(|entries| entries.len() < MAX_PROBES_PER_FORMAT)
}

fn is_probe_extension(extension: &str) -> bool {
    matches!(
        extension,
        "hg2" | "hg3" | "ogg" | "mpg" | "mpeg" | "m1v" | "mp4" | "webm" | "avi" | "wmv"
    )
}

fn excluded_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(value) => PATCH_COMPONENTS
            .iter()
            .any(|excluded| value.to_string_lossy().eq_ignore_ascii_case(excluded)),
        _ => false,
    })
}

fn excluded_resource_name(name: &[u8]) -> bool {
    name.split(|byte| matches!(*byte, b'/' | b'\\'))
        .any(|part| {
            PATCH_COMPONENTS
                .iter()
                .any(|excluded| part.eq_ignore_ascii_case(excluded.as_bytes()))
        })
}

fn extension_bytes(name: &[u8]) -> Option<String> {
    let basename = name
        .rsplit(|byte| matches!(*byte, b'/' | b'\\'))
        .next()
        .unwrap_or(name);
    let dot = basename.iter().rposition(|byte| *byte == b'.')?;
    let extension = basename.get(dot + 1..)?;
    if extension.is_empty() || !extension.is_ascii() {
        return None;
    }
    Some(std::str::from_utf8(extension).ok()?.to_ascii_lowercase())
}

#[cfg(test)]
mod synthetic_tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn stored_zlib(bytes: &[u8]) -> Vec<u8> {
        assert!(bytes.len() <= u16::MAX as usize);
        let mut output = vec![0x78, 0x01, 0x01];
        let length = bytes.len() as u16;
        output.extend_from_slice(&length.to_le_bytes());
        output.extend_from_slice(&(!length).to_le_bytes());
        output.extend_from_slice(bytes);
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in bytes { a = (a + u32::from(byte)) % 65521; b = (b + a) % 65521; }
        output.extend_from_slice(&((b << 16) | a).to_be_bytes());
        output
    }

    fn kcs_fixture(calls: &[(u32, u32)]) -> Vec<u8> {
        let mut code = Vec::new();
        for &(index, width) in calls {
            code.push(0x2b);
            for value in [index, width] {
                let operand = cs2_script::Operand::immediate(value);
                code.push(operand.flags.bits());
                code.extend_from_slice(&operand.payload.to_le_bytes());
            }
        }
        code.push(0x3b);
        let mut bytes = b"KCS\0".to_vec();
        for word in [2, 0, 52, code.len() as u32, 52 + code.len() as u32, 0, 0, 64, 64,
            52 + code.len() as u32, 0, code.len() as u32] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(&stored_zlib(&code));
        bytes
    }

    #[test]
    fn preflight_isolates_motion_and_continues_after_invalid_kcs() -> Result<()> {
        let scratch = Scratch(std::env::temp_dir().join(format!("cs2-preflight-{}", std::process::id())));
        std::fs::create_dir_all(scratch.0.join("kcs"))?;
        std::fs::create_dir_all(scratch.0.join("mot"))?;
        std::fs::write(scratch.0.join("kcs/bad.kcs"), b"invalid")?;
        std::fs::write(scratch.0.join("kcs/main.kcs"), kcs_fixture(&[(7, 4), (1007, 4), (1008, 4), (1086, 0)]))?;
        std::fs::write(scratch.0.join("mot/a.kcs"), kcs_fixture(&[(7, 4)]))?;
        let report = preflight::run(&scratch.0)?;
        assert_eq!(report["failed"], 1);
        assert_eq!(report["counts"]["explicit_unimplemented"], 1);
        assert_eq!(report["counts"]["img_import"], 2);
        assert_eq!(report["counts"]["outside_reviewed_range"], 1);
        Ok(())
    }

    fn fes_fixture(source: &[u8]) -> Vec<u8> {
        let compressed = stored_zlib(source);
        let mut bytes = b"FES\0".to_vec();
        for word in [compressed.len() as u32, source.len() as u32, 0] { bytes.extend_from_slice(&word.to_le_bytes()); }
        bytes.extend_from_slice(&compressed);
        bytes
    }

    fn registered_stub_pe() -> Vec<u8> {
        const BASE: u32 = 0x0040_0000;
        const CODE: usize = 0x200;
        const TABLE: usize = 0x400;
        const TABLE_BYTES: usize = 1075 * 4;
        fn word(bytes: &mut [u8], offset: usize, value: u32) {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let mut bytes = vec![0; TABLE + TABLE_BYTES * 2];
        bytes[..2].copy_from_slice(b"MZ");
        word(&mut bytes, 0x3c, 0x80);
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
        bytes[0x86..0x88].copy_from_slice(&2u16.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&0xe0u16.to_le_bytes());
        bytes[0x98..0x9a].copy_from_slice(&0x10bu16.to_le_bytes());
        word(&mut bytes, 0x98 + 28, BASE);
        for (header, rva, raw, size, flags) in [
            (0x178, 0x1000, CODE, TABLE - CODE, 0x6000_0020),
            (0x1a0, 0x4000, TABLE, TABLE_BYTES * 2, 0xc000_0040),
        ] {
            word(&mut bytes, header + 8, size as u32); word(&mut bytes, header + 12, rva);
            word(&mut bytes, header + 16, size as u32); word(&mut bytes, header + 20, raw as u32);
            word(&mut bytes, header + 36, flags);
        }
        bytes[CODE..CODE + 14].copy_from_slice(b"\x8b\x44\x24\x04\x89\x41\x38\xb8\x01\0\0\0\xc2\x08");
        bytes[CODE + 14] = 0;
        bytes[CODE + 0x20..CODE + 0x28].copy_from_slice(b"\xb8\x02\0\0\0\xc2\x10\0");
        for index in 0..1075 { word(&mut bytes, TABLE + index * 4, BASE + 0x1020); }
        bytes[CODE + 0x80..CODE + 0x8c].copy_from_slice(b"\x68\0\0\0\0\x8b\xc8\xe8\0\0\0\0");
        word(&mut bytes, CODE + 0x81, BASE + 0x4000);
        word(&mut bytes, CODE + 0x88, (-0x8ci32) as u32);
        bytes
    }

    #[test]
    fn asset_free_audit_separates_native_tables_reports_conflicts_and_survives_pe_overlay() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let scratch = Scratch(std::env::temp_dir().join(format!("cs2-audit-synthetic-{}-{stamp}", std::process::id())));
        for category in ["kcs", "ptcl", "mot"] { std::fs::create_dir_all(scratch.0.join(category)).unwrap(); }
        std::fs::write(scratch.0.join("kcs/main.kcs"), kcs_fixture(&[(925, 4), (925, 8), (0x3fff_ffff, 0)])).unwrap();
        std::fs::write(scratch.0.join("ptcl/effect.kcs"), kcs_fixture(&[(925, 12)])).unwrap();
        std::fs::write(scratch.0.join("mot/move.kcs"), kcs_fixture(&[(925, 16)])).unwrap();
        std::fs::write(scratch.0.join("scene.fes"), fes_fixture(b"#DEFINE\nUNKNOWN_KIND unknown\n#START\nunknown_command unknown\n")).unwrap();
        std::fs::write(scratch.0.join("unknown.ppi"), b"not a PE").unwrap();
        let mut pe = registered_stub_pe();
        std::fs::write(scratch.0.join("cs2.exe"), &pe).unwrap();
        let before = audit_game(&scratch.0).unwrap();
        assert_eq!(before.scripts.parse_failures, 0);
        assert!(before.compatibility.ordinary_table_recovered);
        assert_eq!(before.compatibility.calls_by_candidate_table["ordinary"].slots()[&925].len(), 2);
        assert_eq!(before.compatibility.calls_by_candidate_table["particle"].slots()[&925].len(), 1);
        assert_eq!(before.compatibility.calls_by_candidate_table["motion"].slots()[&925].len(), 1);
        assert!(before.compatibility.risks.iter().any(|risk| risk.code == "native_argument_width_conflict"));
        assert!(before.compatibility.risks.iter().any(|risk| risk.code == "fes_object_declaration_requires_recovery"));
        assert!(!before.compatibility.script_evidence_authorizes_execution);
        assert_eq!(before.compatibility.particle_plugins.scanned,1);
        assert_eq!(before.compatibility.particle_plugins.malformed,1);
        assert_eq!(before.compatibility.particle_plugins.unknown_model_ratio,None);
        assert_eq!(before.compatibility.quirk_review_draft["execution_authorized"],false);
        assert!(before.compatibility.risks.iter().any(|risk|risk.code=="ppi_callback_contract_requires_review"));
        pe.extend_from_slice(b"unrelated translation/signature overlay");
        std::fs::write(scratch.0.join("cs2.exe"), &pe).unwrap();
        let after = audit_game(&scratch.0).unwrap();
        assert_ne!(before.compatibility.primary_pe_sha256, after.compatibility.primary_pe_sha256);
        assert_eq!(before.compatibility.profile, after.compatibility.profile);
        assert!(after.compatibility.ordinary_table_recovered);
    }

    #[test]
    fn static_audit_applies_the_runtime_manifest_identity_and_reports_stale_data() {
        let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let scratch=Scratch(std::env::temp_dir().join(format!("cs2-audit-manifest-{}-{stamp}",std::process::id())));
        std::fs::create_dir(&scratch.0).unwrap();
        let script=kcs_fixture(&[]);
        std::fs::write(scratch.0.join("sscript.kcs"),&script).unwrap();
        std::fs::write(scratch.0.join("cs2.exe"),registered_stub_pe()).unwrap();
        let manifest=serde_json::json!({"schema_version":1,"id":"audit-fixture",
            "source":"synthetic reviewed receiver","evidence":"fixture ABI review",
            "script_sha256":cs2_script::sha256(&script),"sound_registry_abi":"narrow"});
        std::fs::write(scratch.0.join("cs2-compatibility.json"),serde_json::to_vec(&manifest).unwrap()).unwrap();
        let valid=audit_game(&scratch.0).unwrap();
        assert_eq!(valid.compatibility.profile.declared_quirk.as_ref().unwrap().id,"audit-fixture");
        assert_eq!(valid.compatibility.profile.sound_registry_abi.value,cs2_runtime::engine_profile::SoundRegistryAbi::Narrow);
        assert_eq!(valid.compatibility.profile.sound_registry_abi.source,cs2_runtime::engine_profile::EvidenceSource::DeclaredQuirk);
        let mut changed=script;changed.extend_from_slice(b"identity changed");
        std::fs::write(scratch.0.join("sscript.kcs"),changed).unwrap();
        let stale=audit_game(&scratch.0).unwrap();
        assert!(stale.compatibility.profile.declared_quirk.is_none());
        assert!(stale.compatibility.risks.iter().any(|risk|risk.code=="declared_compatibility_rejected"));
        assert!(!stale.compatibility.script_evidence_authorizes_execution);
    }
}
