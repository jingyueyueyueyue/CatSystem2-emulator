//! Versioned, declarative installed patch contract. Legacy localization files
//! are accepted as schema 1; explicit rules require exact resource evidence.
use super::*;
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
fn schema_one() -> u32 { 1 }

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GamePatchManifest {
    #[serde(default = "schema_one")]
    pub schema_version: u32,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub patches: Vec<PatchArchive>,
    #[serde(default)]
    pub routes: Vec<PatchRoute>,
    #[serde(default)]
    pub fes_rules: Vec<FesPatchRule>,
    pub font_family: Option<String>,
    #[serde(default)]
    pub font_files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchArchive {
    pub archive: String,
    pub scene_encoding: Option<LocalizedSceneEncoding>,
    pub font_family: Option<String>,
    #[serde(default)]
    pub ignore_empty_entries: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchRoute {
    pub archive: String,
    pub prefix: Option<String>,
    pub replace_archive: Option<String>,
    pub scene_encoding: Option<LocalizedSceneEncoding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FesPatchRuleKind {
    IslandGbkSource,
    RebellionsMessage,
    BoundedMessage,
    NekoMessage,
    NewtonMessage,
    SuddenMessage,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FesPatchRule {
    pub archive: String,
    pub member: String,
    pub bytes: u64,
    pub sha256: String,
    pub rule: FesPatchRuleKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchManifestSource {
    pub schema_version: u32,
    pub id: String,
    pub source: String,
    pub sha256: String,
    pub evidence: String,
}

#[derive(Clone, Default)]
pub(super) struct PatchManifestSources(Arc<PatchManifestEvidence>);

#[derive(Clone, Default)]
struct PatchManifestEvidence {
    pending: Vec<(PatchManifestSource, Vec<u8>)>,
    records: OnceLock<Vec<PatchManifestSource>>,
}

impl PatchManifestSources {
    pub(super) fn is_empty(&self) -> bool {
        self.0.pending.is_empty() && self.0.records.get().is_none_or(Vec::is_empty)
    }

    pub(super) fn push(&mut self, source: PatchManifestSource, bytes: Vec<u8>) {
        let evidence = Arc::make_mut(&mut self.0);
        debug_assert!(evidence.records.get().is_none_or(Vec::is_empty));
        evidence.records.take();
        evidence.pending.push((source, bytes));
    }

    pub(super) fn records(&self) -> &[PatchManifestSource] {
        self.0.records.get_or_init(|| self.0.pending.iter().map(|(source, bytes)| {
            let mut source = source.clone();
            source.sha256 = cs2_script::sha256(bytes);
            source
        }).collect())
    }
}

// Keep the original Vec representation in report JSON and in the portable
// graph ABI, which includes the router's Debug output.
impl std::fmt::Debug for PatchManifestSources {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_empty() { return std::fmt::Debug::fmt(&[] as &[PatchManifestSource], formatter); }
        std::fmt::Debug::fmt(self.records(), formatter)
    }
}

impl PartialEq for PatchManifestSources {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.records() == other.records()
    }
}

impl Eq for PatchManifestSources {}

impl Serialize for PatchManifestSources {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.records().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PatchManifestSources {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(Arc::new(PatchManifestEvidence {
            pending: Vec::new(), records: OnceLock::from(Vec::deserialize(deserializer)?),
        })))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ResolvedFesPatchRule {
    archive: usize,
    member: String,
    bytes: u64,
    sha256: String,
    rule: FesPatchRuleKind,
}

fn local_archive(name: &str) -> RuntimeResult<&Path> {
    let path = Path::new(name);
    if path.file_name() != Some(path.as_os_str()) || name.contains(['/', '\\', ':', '\0'])
        || !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("int")) {
        return Err(error("patch manifest requires a local .int archive filename"));
    }
    Ok(path)
}

fn local_resource(name: &str) -> bool {
    !name.is_empty() && name.len() <= 1024 && !name.contains([':', '\0'])
        && name.replace('\\', "/").split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// A prepared script can be installed more than once. Keep the lazy identity
/// with the immutable bytes so it cannot outlive a source replacement.
pub struct CachedFesSource {
    bytes: Vec<u8>,
    digest: OnceLock<String>,
}

impl CachedFesSource {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, digest: OnceLock::new() }
    }

    pub fn source(&self) -> FesPatchSource<'_> {
        FesPatchSource { bytes: &self.bytes, digest: Cow::Borrowed(&self.digest) }
    }
}

/// Exact source bytes shared by the manifest and built-in FES compatibility rules.
pub struct FesPatchSource<'a> {
    bytes: &'a [u8],
    digest: Cow<'a, OnceLock<String>>,
}

impl<'a> FesPatchSource<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, digest: Cow::Owned(OnceLock::new()) }
    }

    pub fn bytes(&self) -> &'a [u8] { self.bytes }

    pub fn sha256(&self) -> &str {
        self.digest.get_or_init(|| cs2_script::sha256(self.bytes))
    }
}

#[cfg(test)]
#[test]
fn prepared_fes_digest_is_lazy_and_scoped_to_its_bytes() {
    let cached = CachedFesSource::new(b"loaded".to_vec());
    assert_eq!(cached.source().bytes(), b"loaded");
    assert!(cached.digest.get().is_none());
    let first = cached.source();
    let next = cached.source();
    assert!(std::ptr::eq(first.sha256(), next.sha256()));
    let replacement = CachedFesSource::new(b"edited".to_vec());
    assert_ne!(replacement.source().sha256(), first.sha256());
}

pub(super) fn matching_fes_rules(rules: &[ResolvedFesPatchRule], index: &crate::ResourceIndex,
    candidate: &crate::ResourceCandidate, source: &FesPatchSource<'_>) -> Vec<FesPatchRuleKind> {
    let crate::ResourceLocation::Archive { path, .. } = &candidate.location else { return Vec::new(); };
    rules.iter().filter(|rule| rule.bytes == source.bytes().len() as u64
        && rule.bytes == candidate.size && rule.member.eq_ignore_ascii_case(&candidate.name)
        && index.archives().get(rule.archive).is_some_and(|archive| index.root().join(&archive.path) == *path)
        && rule.sha256.eq_ignore_ascii_case(source.sha256())).map(|rule| rule.rule).collect()
}

impl MountBuilder<'_> {
    pub(super) fn bind_localization_patches(&mut self) -> RuntimeResult<()> {
        // Modern declarations may override legacy entries, in deterministic
        // order. Both manifests are part of the published route identity.
        for filename in [LOCALIZATION_MANIFEST, "cs2-patches.json"] {
            let relative = self.base.join(filename);
            if !self.index.files().iter().any(|file| file.relative_path == relative) { continue; }
            let path = self.index.root().join(&relative);
            let io = |source| RuntimeError::Io { path: path.clone(), source };
            let mut bytes = Vec::new();
            std::fs::File::open(&path).map_err(io)?.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes).map_err(io)?;
            if bytes.len() as u64 > MAX_MANIFEST_BYTES { return Err(error("patch manifest exceeds 64 KiB")); }
            let manifest: GamePatchManifest = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
                .map_err(|cause| error(&format!("{filename}: {cause}")))?;
            self.apply_manifest(manifest, filename, bytes)?;
        }
        Ok(())
    }

    fn apply_manifest(&mut self, manifest: GamePatchManifest, filename: &str, bytes: Vec<u8>) -> RuntimeResult<()> {
        if manifest.schema_version != 1 || manifest.id.len() > 128 || manifest.evidence.len() > 4096
            || manifest.patches.len() > 128 || manifest.routes.len() > 256 || manifest.fes_rules.len() > 256
            || manifest.font_files.len() > 64 { return Err(error("unsupported or excessive patch manifest schema")); }
        let use_translation = self.index.game_language() != GameLanguage::Japanese;
        let mut mounts = Vec::new();
        let mut declared = BTreeSet::new();
        let mut patch_font_chosen = false;
        for patch in manifest.patches {
            local_archive(&patch.archive)?;
            if !declared.insert(patch.archive.to_ascii_lowercase()) { return Err(error("duplicate manifest patch archive")); }
            let Some(archive) = self.archive_named(&patch.archive) else {
                if self.index.game_language() == GameLanguage::Localized { return Err(error("unreadable declared patch archive")); }
                continue;
            };
            mounts.push(ArchiveMount { archive, path: self.index.archives()[archive].path.to_string_lossy().encode_utf16().collect() });
            if use_translation {
                self.router.declared_localization_patches.push(archive);
                if let Some(encoding) = patch.scene_encoding { self.set_patch_encoding(archive, encoding); }
                if let Some(family) = patch.font_family && !patch_font_chosen {
                    self.set_patch_font(&family)?; patch_font_chosen = true;
                }
                if patch.ignore_empty_entries.len() > 256 { return Err(error("too many empty-entry patch rules")); }
                for member in patch.ignore_empty_entries {
                    if !local_resource(&member) { return Err(error("invalid patch member name")); }
                    self.router.ignored_empty_entries.push((archive, member));
                }
            }
        }
        self.router.patches.retain(|old| !mounts.iter().any(|mount| mount.archive == old.archive));
        if use_translation { mounts.append(&mut self.router.patches); self.router.patches = mounts; }
        for route in manifest.routes {
            local_archive(&route.archive)?;
            if route.prefix.is_some() == route.replace_archive.is_some() { return Err(error("patch route requires exactly one selector")); }
            if let Some(name) = &route.replace_archive { local_archive(name)?; }
            if let Some(prefix) = &route.prefix {
                if prefix.is_empty() || prefix.len() > 259 || prefix.contains([':', '/', '\\', '\0']) { return Err(error("invalid patch route prefix")); }
            }
            let Some(archive) = self.archive_named(&route.archive) else {
                if self.index.game_language() == GameLanguage::Localized { return Err(error("unreadable route archive")); }
                continue;
            };
            if !use_translation { continue; }
            let replaced = route.replace_archive.as_deref().and_then(|name| self.archive_named(name));
            let mut matched = false;
            for slot in &mut self.router.slots {
                if route.prefix.as_ref().is_some_and(|prefix| String::from_utf16_lossy(&slot.prefix).eq_ignore_ascii_case(prefix))
                    || replaced.is_some_and(|old| slot.archive.as_ref().is_some_and(|mount| mount.archive == old)) {
                    slot.archive = Some(ArchiveMount { archive, path: self.index.archives()[archive].path.to_string_lossy().encode_utf16().collect() });
                    matched = true;
                }
            }
            if !matched { return Err(error("patch route selector has no registered source")); }
            if let Some(encoding) = route.scene_encoding { self.set_patch_encoding(archive, encoding); }
            self.router.declared_localization_patches.push(archive);
        }
        for rule in manifest.fes_rules {
            local_archive(&rule.archive)?;
            if !local_resource(&rule.member) || rule.bytes == 0 || rule.bytes > 64 * 1024 * 1024
                || rule.sha256.len() != 64 || !rule.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(error("FES patch rule requires exact bounded source identity"));
            }
            if let Some(archive) = self.archive_named(&rule.archive) && use_translation {
                self.router.fes_patch_rules.push(ResolvedFesPatchRule { archive, member: rule.member,
                    bytes: rule.bytes, sha256: rule.sha256, rule: rule.rule });
            }
        }
        for file in manifest.font_files {
            if !local_resource(&file) || !self.index.files().iter().any(|entry| physical_path_equal(&entry.relative_path, &self.base.join(&file))) {
                return Err(error("declared patch font file is absent or invalid"));
            }
        }
        if let Some(family) = manifest.font_family && use_translation { self.set_patch_font(&family)?; }
        self.router.patch_manifest_sources.push(PatchManifestSource { schema_version: 1,
            id: if manifest.id.is_empty() { filename.to_owned() } else { manifest.id },
            source: self.base.join(filename).to_string_lossy().replace('\\', "/"), sha256: String::new(),
            evidence: manifest.evidence }, bytes);
        Ok(())
    }

    fn set_patch_encoding(&mut self, archive: usize, encoding: LocalizedSceneEncoding) {
        self.router.localized_scene_encodings.retain(|(source, _)| *source != archive);
        self.router.localized_scene_encodings.insert(0, (archive, encoding));
    }
    fn set_patch_font(&mut self, family: &str) -> RuntimeResult<()> {
        self.router.localization_font_family = Some(valid_font_family(family).ok_or_else(|| error("invalid manifest font family"))?.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_manifest_routes_encoding_fonts_fes_and_source_evidence() {
        use std::{fs, time::{SystemTime, UNIX_EPOCH}};
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
        let root = Scratch(std::env::temp_dir().join(format!("cs2-patch-contract-{}-{}",
            std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())));
        fs::create_dir(&root.0).unwrap();
        let archive = |name: &str, payload: &[u8]| {
            let mut bytes = vec![0; 80]; bytes[..8].copy_from_slice(b"KIF\0\x01\0\0\0");
            bytes[8..15].copy_from_slice(b"mes.fes"); bytes[72..76].copy_from_slice(&80u32.to_le_bytes());
            bytes[76..80].copy_from_slice(&(payload.len() as u32).to_le_bytes()); bytes.extend_from_slice(payload);
            fs::write(root.0.join(name), bytes).unwrap();
        };
        archive("scene.int", b"original"); archive("cn.int", b"translated");
        fs::write(root.0.join("installed.ttf"), []).unwrap();
        let bytes = serde_json::to_vec(&serde_json::json!({"schema_version":1,"id":"fixture",
            "evidence":"synthetic exact-byte contract", "routes":[{"archive":"cn.int","replace_archive":"scene.int","scene_encoding":"gbk"}],
            "font_family":"Fixture", "font_files":["installed.ttf"],
            "fes_rules":[{"archive":"cn.int","member":"mes.fes","bytes":10,
                "sha256":cs2_script::sha256(b"translated"),"rule":"bounded_message"}]})).unwrap();
        fs::write(root.0.join("cs2-patches.json"), &bytes).unwrap();
        let index = crate::ResourceIndex::scan_with_language(&root.0, GameLanguage::Localized).unwrap();
        let candidate = index.resolve_mode_candidate("scene.int/mes.fes", ResourceMode::LooseFirst).unwrap().unwrap();
        assert_eq!(index.read_candidate(candidate).unwrap(), b"translated");
        let router = index.resource_router().unwrap();
        assert_eq!(router.localized_scene_encoding(&index, &root.0.join("cn.int")), Some(LocalizedSceneEncoding::Gbk));
        assert_eq!(router.localization_font_family(), Some("Fixture"));
        assert_eq!(router.fes_patch_rules(&index, candidate, b"translated"), vec![FesPatchRuleKind::BoundedMessage]);
        assert!(router.fes_patch_rules(&index, candidate, b"modified!!").is_empty());
        assert!(router.patch_manifest_sources.0.records.get().is_none());
        let provenance = router.patch_manifest_sources().iter().find(|source| source.id == "fixture").unwrap();
        assert_eq!(provenance.sha256, cs2_script::sha256(&bytes));
        assert_eq!(provenance.evidence, "synthetic exact-byte contract");
        drop(index);
        let japanese = crate::ResourceIndex::scan_with_language(&root.0, GameLanguage::Japanese).unwrap();
        assert_eq!(japanese.read_mode("scene.int/mes.fes", ResourceMode::LooseFirst).unwrap().unwrap(), b"original");
        assert_eq!(japanese.resource_router().unwrap().localization_font_family(), None);
    }

    #[test]
    fn legacy_manifest_and_explicit_rules_have_a_strict_versioned_schema() {
        let legacy: GamePatchManifest = serde_json::from_str(r#"{"patches":[{"archive":"cn.int","scene_encoding":"gbk","font_family":"Fixture"}]}"#).unwrap();
        assert_eq!(legacy.schema_version, 1);
        assert_eq!(legacy.patches.len(), 1);
        assert!(serde_json::from_str::<GamePatchManifest>(r#"{"patches":[],"unknown":1}"#).is_err());
        assert!(serde_json::from_str::<GamePatchManifest>(r#"{"fes_rules":[{"archive":"cn.int","member":"mes.fes","bytes":4,"sha256":"00","rule":"unknown_success"}]}"#).is_err());
        assert!(local_archive("../cn.int").is_err());
        assert!(!local_resource("../mes.fes"));
    }
}
