//! Optional, conservative cross-PE evidence for portable simulator graphs.
//! Ordinary exact-PE saves retain their existing contract when proof is absent.
use super::*;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use cs2_runtime::{ResourceCandidate, ResourceLocation};
use cs2_runtime::object_graph::{GraphCompatibilityIdentity, pe32_mapped_image_sha256};

const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct FileStamp { path: PathBuf, bytes: u64, modified: SystemTime }

#[derive(Clone)]
pub(crate) struct CachedGraphCompatibility {
    stamps: Vec<FileStamp>,
    primary_sha256: String,
    images: BTreeMap<String, String>,
    scripts: BTreeMap<String, String>,
}

fn script_source(path: &Path) -> bool {
    if path.file_name().and_then(|part| part.to_str()).is_some_and(|name|
        ["cs2-compatibility.json", "cs2-patches.json", "cs2-localization.json"].iter()
            .any(|expected| name.eq_ignore_ascii_case(expected))) { return true; }
    path.extension().and_then(|part| part.to_str()).is_some_and(|extension|
        ["kcs", "fes", "cst", "cstl", "anm", "xml", "ini"].iter()
            .any(|expected| extension.eq_ignore_ascii_case(expected)))
}

fn binary_source(path: &Path) -> bool {
    path.extension().and_then(|part| part.to_str()).is_some_and(|extension|
        ["exe", "dll", "ppi"].iter().any(|expected| extension.eq_ignore_ascii_case(expected)))
}

fn path_key(path: &Path) -> String { path.to_string_lossy().replace('\\', "/") }

impl HeadlessPlayer {
    pub(super) fn graph_compatibility_identity(&self) -> anyhow::Result<Option<GraphCompatibilityIdentity>> {
        let Some(primary) = self.scan.engine.primary_executable.as_ref() else { return Ok(None); };
        // Exact game quirks can change after an overlay changes the whole-file
        // hash. Such sessions continue to require their original PE identity.
        let data = &self.data_services;
        if data.native_profile.is_some() || data.css_task_pe_sha256.is_some()
            || data.particle_message_pe_sha256.is_some() || data.declared_quirks.is_some() { return Ok(None); }
        let resources = &self.scan.resources;
        if resources.archives().iter().any(|archive| !archive.is_readable()) { return Ok(None); }
        let mut files = BTreeSet::new();
        for file in resources.files().iter().filter(|file|
            binary_source(&file.relative_path) || script_source(&file.relative_path)) {
            files.insert(resources.root().join(&file.relative_path));
        }
        for archive in resources.archives().iter().filter(|archive|
            archive.entries.iter().any(|entry| script_source(Path::new(&entry.name)))) {
            files.insert(archive.path.clone());
        }
        files.insert(resources.root().join(&primary.relative_path));
        if files.len() > 16_384 { return Ok(None); }
        let stamps = files.into_iter().map(|path| {
            let metadata = std::fs::metadata(&path).ok()?;
            Some(FileStamp { path, bytes: metadata.len(), modified: metadata.modified().ok()? })
        }).collect::<Option<Vec<_>>>();
        let Some(stamps) = stamps else { return Ok(None); };
        let cached = data.graph_compatibility.borrow().as_ref()
            .filter(|cache| cache.stamps == stamps && cache.primary_sha256 == primary.sha256).cloned();
        let cached = match cached {
            Some(cached) => cached,
            None => {
                let Some(cached) = self.collect_graph_compatibility(stamps, &primary.relative_path, &primary.sha256)?
                    else { *data.graph_compatibility.borrow_mut() = None; return Ok(None); };
                *data.graph_compatibility.borrow_mut() = Some(cached.clone());
                cached
            }
        };
        let mut programs = BTreeSet::new();
        let mut seen_programs = std::collections::HashSet::new();
        let live = self.vm.iter().chain(self.task_vms.values()).chain(data.tasks.records.values()
            .filter_map(|record| record.ordinary.as_ref().and_then(|ordinary| ordinary.vm.as_ref())));
        for vm in live {
            let Some(program) = vm.shared_program() else { return Ok(None); };
            if !seen_programs.insert(Arc::as_ptr(program)) { continue; }
            let bytes = wire::encode_component(&(&program.header, program.stack_size,
                program.code_sha256(), program.data_sha256()))?;
            programs.insert(cs2_script::sha256(&bytes));
        }
        if programs.is_empty() { return Ok(None); }
        // Debug is an intentionally conservative representation of these
        // complete recovered contracts (ordered maps, no process addresses).
        // Its version is part of the proof; formatting changes reject rather
        // than authorizing a different ABI across simulator builds.
        let abi = format!("host-graph-abi-v2:{:?}:{:?}", (
            &data.ordinary_native_table, data.ordinary_native_table_from_executable,
            &data.startup_companion_natives, &data.active_scene_tool_commands,
            data.native_profile, data.css_task_pe_sha256, data.particle_message_pe_sha256,
            data.memory_copy_mode, data.image_record_policy, self.external_size,
            self.configured_shared_slots,
        ), (resources.game_language(), resources.resource_router(), self.default_entry.as_deref(), self.script_encoding));
        let identity = GraphCompatibilityIdentity { version: 2, pe_images: cached.images,
            script_sources: cached.scripts, programs, host_abi_sha256: cs2_script::sha256(abi.as_bytes()),
            component_schema: cs2_runtime::object_graph::graph_component_schema() };
        if identity.validate().is_err() { return Ok(None); }
        Ok(Some(identity))
    }

    fn collect_graph_compatibility(
        &self, stamps: Vec<FileStamp>, primary: &Path, primary_sha256: &str,
    ) -> anyhow::Result<Option<CachedGraphCompatibility>> {
        let resources = &self.scan.resources;
        let mut images = BTreeMap::new();
        let mut scripts = BTreeMap::new();
        let mut source_bytes = 0u64;
        let mut file_bytes = 0u64;
        for file in resources.files().iter().filter(|file|
            binary_source(&file.relative_path) || script_source(&file.relative_path)) {
            let path = resources.root().join(&file.relative_path);
            let Some(stamp) = stamps.iter().find(|stamp| stamp.path == path) else { return Ok(None); };
            file_bytes = file_bytes.saturating_add(stamp.bytes);
            if stamp.bytes > MAX_FILE_BYTES || file_bytes > MAX_SOURCE_BYTES { return Ok(None); }
            let Ok(bytes) = std::fs::read(path) else { return Ok(None); };
            if bytes.len() as u64 != stamp.bytes { return Ok(None); }
            if binary_source(&file.relative_path) {
                let digest = if file.relative_path == primary {
                    if cs2_script::sha256(&bytes) != primary_sha256 { return Ok(None); }
                    let Some(digest) = pe32_mapped_image_sha256(&bytes) else { return Ok(None); };
                    digest
                } else {
                    // Companions/plugins can carry their own exact-byte rules.
                    // Keep their entire file identity, including overlays.
                    cs2_script::sha256(&bytes)
                };
                images.insert(path_key(&file.relative_path), digest);
            } else {
                source_bytes = source_bytes.saturating_add(stamp.bytes);
                scripts.insert(format!("file:{}", path_key(&file.relative_path)), cs2_script::sha256(&bytes));
            }
        }
        if !images.contains_key(&path_key(primary)) { return Ok(None); }
        for archive in resources.archives() {
            let Some(relative) = archive.path.strip_prefix(resources.root()).ok() else { return Ok(None); };
            for entry in archive.entries.iter().filter(|entry| script_source(Path::new(&entry.name))) {
                source_bytes = source_bytes.saturating_add(entry.size);
                if source_bytes > MAX_SOURCE_BYTES || entry.size > MAX_FILE_BYTES || scripts.len() >= 16_384 { return Ok(None); }
                let candidate = ResourceCandidate {
                    name: entry.name.clone(), size: entry.size, priority: 0,
                    location: ResourceLocation::Archive { path: archive.path.clone(), offset: entry.offset,
                        size: entry.size, name_seed: archive.name_seed,
                        payload_key: resources.archive_payload_key(&archive.path) },
                };
                let Ok(bytes) = resources.read_candidate(&candidate) else { return Ok(None); };
                scripts.insert(format!("archive:{}:{}:{}:{}", path_key(relative),
                    entry.offset, entry.size, entry.name), cs2_script::sha256(&bytes));
            }
        }
        // A source modified while it was read provides no reusable evidence.
        if stamps.iter().any(|stamp| std::fs::metadata(&stamp.path).ok().is_none_or(|metadata|
            metadata.len() != stamp.bytes || metadata.modified().ok() != Some(stamp.modified))) { return Ok(None); }
        Ok(Some(CachedGraphCompatibility { stamps, primary_sha256: primary_sha256.to_owned(), images, scripts }))
    }
}
