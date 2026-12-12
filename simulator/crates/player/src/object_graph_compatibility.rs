//! Optional, conservative cross-PE evidence for portable simulator graphs.
//! Ordinary exact-PE saves retain their existing contract when proof is absent.
use super::*;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use cs2_runtime::{ResourceCandidate, ResourceLocation};
use cs2_runtime::object_graph::{GraphCompatibilityIdentity, pe32_mapped_image_sha256};

const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DIGEST_INPUT: usize = 32 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct FileStamp { path: PathBuf, bytes: u64, modified: SystemTime }

#[derive(Clone)]
struct DigestInput { bytes: Box<[u8]>, digest: String }

#[derive(Clone)]
pub(crate) struct CachedGraphCompatibility {
    stamps: Vec<FileStamp>,
    primary_sha256: String,
    images: BTreeMap<String, String>,
    scripts: BTreeMap<String, String>,
    first_program: Option<DigestInput>,
    last_abi: Option<DigestInput>,
}

// Only the exact serialized input can prove that a previous digest applies.
// Keep one small input per kind. Large router descriptions are hashed directly.
fn digest_input(input: Vec<u8>, previous: &mut Option<DigestInput>) -> String {
    if let Some(saved) = previous.as_ref() && saved.bytes.as_ref() == input.as_slice() {
        return saved.digest.clone();
    }
    let digest = cs2_script::sha256(&input);
    if input.len() <= MAX_DIGEST_INPUT {
        *previous = Some(DigestInput { bytes: input.into_boxed_slice(), digest: digest.clone() });
    }
    digest
}

fn archives_support_evidence(resources: &cs2_runtime::ResourceIndex) -> bool {
    // The collector requires this prefix even for archives without scripts.
    // Use the indexed path verbatim, as in the original identity contract.
    resources.archives().iter().all(|archive|
        archive.is_readable() && archive.path.strip_prefix(resources.root()).is_ok())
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
        let live = self.vm.iter().chain(self.task_vms.values()).chain(data.tasks.records.values()
            .filter_map(|record| record.ordinary.as_ref().and_then(|ordinary| ordinary.vm.as_ref())));
        if !archives_support_evidence(resources) || live.clone().next().is_none()
            || live.clone().any(|vm| vm.shared_program().is_none()) {
            // A rejected preflight skipped the normal stamp comparison.
            *data.graph_compatibility.borrow_mut() = None;
            return Ok(None);
        }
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
        let hit = data.graph_compatibility.borrow().as_ref()
            .is_some_and(|cache| cache.stamps == stamps && cache.primary_sha256 == primary.sha256);
        if !hit {
            let collected = self.collect_graph_compatibility(stamps, &primary.relative_path, &primary.sha256)?;
            *data.graph_compatibility.borrow_mut() = collected;
        }
        let mut evidence = data.graph_compatibility.borrow_mut();
        let Some(cached) = evidence.as_mut() else { return Ok(None); };
        let mut programs = BTreeSet::new();
        let mut seen_programs = std::collections::HashSet::new();
        for vm in live {
            let Some(program) = vm.shared_program() else { return Ok(None); };
            if !seen_programs.insert(Arc::as_ptr(program)) { continue; }
            let bytes = wire::encode_component(&(&program.header, program.stack_size,
                program.code_sha256(), program.data_sha256()))?;
            // Keep the first program stable across saves with many task VMs.
            let digest = if programs.is_empty() { digest_input(bytes, &mut cached.first_program) }
                else { cs2_script::sha256(&bytes) };
            programs.insert(digest);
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
        let identity = GraphCompatibilityIdentity { version: 2, pe_images: cached.images.clone(),
            script_sources: cached.scripts.clone(), programs, host_abi_sha256: digest_input(abi.into_bytes(), &mut cached.last_abi),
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
        let mut loose = Vec::new();
        for file in resources.files().iter().filter(|file|
            binary_source(&file.relative_path) || script_source(&file.relative_path)) {
            let path = resources.root().join(&file.relative_path);
            // The BTreeSet used to build stamps already orders them by path.
            let Ok(index) = stamps.binary_search_by(|stamp| stamp.path.cmp(&path)) else { return Ok(None); };
            let stamp = &stamps[index];
            file_bytes = file_bytes.saturating_add(stamp.bytes);
            if stamp.bytes > MAX_FILE_BYTES || file_bytes > MAX_SOURCE_BYTES { return Ok(None); }
            loose.push((file, stamp));
        }
        // Check the entire loose-file budget before reading or hashing any PE.
        for (file, stamp) in loose {
            let Ok(bytes) = std::fs::read(resources.root().join(&file.relative_path)) else { return Ok(None); };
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
        Ok(Some(CachedGraphCompatibility { stamps, primary_sha256: primary_sha256.to_owned(), images, scripts,
            first_program: None, last_abi: None }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_asset_only_archive_fails_evidence_preflight() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        let root = scratch.0.canonicalize()?;
        assert!(archives_support_evidence(&cs2_runtime::ResourceIndex::scan(&root)?));
        let mut archive = vec![0; 80];
        archive[..8].copy_from_slice(b"KIF\0\x01\0\0\0");
        archive[8..15].copy_from_slice(b"art.hg3");
        archive[72..76].copy_from_slice(&80u32.to_le_bytes());
        archive[76..80].copy_from_slice(&4u32.to_le_bytes());
        archive.extend_from_slice(b"test");
        std::fs::write(root.join("image.int"), archive)?;
        let resources = cs2_runtime::ResourceIndex::scan(&root)?;
        let indexed = &resources.archives()[0];
        assert!(indexed.is_readable() && indexed.path.is_relative());
        assert!(!script_source(Path::new(&indexed.entries[0].name)));
        assert!(!archives_support_evidence(&resources));
        Ok(())
    }

    #[test]
    fn compatibility_digest_reuses_only_identical_bounded_inputs() {
        let mut cached = None;
        let original = b"host-graph-abi-v2:A";
        let changed = b"host-graph-abi-v2:B";
        let expected = cs2_script::sha256(original);
        assert_eq!(digest_input(original.to_vec(), &mut cached), expected);
        let retained = cached.as_ref().unwrap().bytes.as_ptr();
        assert_eq!(digest_input(original.to_vec(), &mut cached), expected);
        assert_eq!(cached.as_ref().unwrap().bytes.as_ptr(), retained);
        assert_eq!(digest_input(changed.to_vec(), &mut cached), cs2_script::sha256(changed));
        let large = vec![0x5a; MAX_DIGEST_INPUT + 1];
        let expected = cs2_script::sha256(&large);
        assert_eq!(digest_input(large, &mut cached), expected);
        assert_eq!(cached.as_ref().unwrap().bytes.as_ref(), changed);
    }
}
