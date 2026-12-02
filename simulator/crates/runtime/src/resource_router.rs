//! Independent resource routing from docs/resources.md and fixed PE mount code.
//! Paths are UTF-16; only prefix comparison is ASCII insensitive. No path
//! normalization, global candidate sorting, resource decoding or I/O happens here.
use crate::{RuntimeError, RuntimeResult, ScanDiagnostic, ScanDiagnosticLevel};
use encoding_rs::{GBK, SHIFT_JIS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

// Probe the actual script codec within each legacy archive. A numbered update
// can also be a Japanese archive, even if it contains a same-named scene.
const GBK_SCENE_ARCHIVES: [(&str, &[&str]); 3] = [
    ("scene.int", &["aft_002.cst", "BLAOP1_END.cst"]),
    ("update01.int", &["op.cst", "com01.cst"]),
    ("update05.int", &["common00.cst", "common01.cst"]),
];
const DAYDREAM_PATCH: (&str, &[&str]) = ("update03.int", &["prologue.cst", "c00_01.cst"]);
const CAMPANELLA_GLYPH_PATCH: &str = "update00.int";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GameLanguage {
    #[default]
    Automatic,
    Japanese,
    Localized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ResourceMode { File = 1, Archive = 2, LooseFirst = 3, ArchiveFirst = 4 }

impl TryFrom<u32> for ResourceMode {
    type Error = RuntimeError;
    fn try_from(value: u32) -> RuntimeResult<Self> {
        match value {
            1 => Ok(Self::File), 2 => Ok(Self::Archive), 3 => Ok(Self::LooseFirst),
            4 => Ok(Self::ArchiveFirst),
            _ => Err(RuntimeError::Host(format!("unknown resource mode {value}"))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveMount {
    /// The lookup path in archive mode, independently of the slot's registered prefix.
    pub path: Vec<u16>,
    /// Index in ResourceIndex::archives(), or a host-defined archive identity.
    pub archive: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceSlot {
    pub prefix: Vec<u16>,
    pub loose_directory: Vec<u16>,
    pub loose_enabled: bool,
    pub archive: Option<ArchiveMount>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceMember {
    pub slot: Option<u8>,
    pub loose_directory: Vec<u16>,
    pub loose_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceGroup {
    pub prefix: Vec<u16>,
    pub members: Vec<ResourceMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceRouter {
    pub slots: Vec<ResourceSlot>,
    pub groups: Vec<ResourceGroup>,
    pub patches: Vec<ArchiveMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    island_chinese_scene: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    island_chinese_fes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daydream_gbk_scene_archive: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    campanella_glyph_patch: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    localized_scene_encodings: Vec<(usize, LocalizedSceneEncoding)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    declared_localization_patches: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    localization_font_family: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LocalizedSceneEncoding {
    Cp932,
    Gbk,
    Utf8,
}

const LOCALIZATION_MANIFEST: &str = "cs2-localization.json";
pub(crate) const ARCHIVE_LIST_WARNING_PREFIX: &str = "archive list: ";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalizationManifest {
    patches: Vec<LocalizationPatch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalizationPatch {
    archive: String,
    scene_encoding: Option<LocalizedSceneEncoding>,
    font_family: Option<String>,
}

fn valid_font_family(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && !name.chars().any(char::is_control) && name.encode_utf16().count() <= 63)
        .then_some(name)
}

impl Default for ResourceRouter {
    fn default() -> Self {
        Self { slots: vec![ResourceSlot::default(); 256], groups: Vec::new(), patches: Vec::new(),
            island_chinese_scene: None, island_chinese_fes: None, daydream_gbk_scene_archive: None,
            campanella_glyph_patch: None, localized_scene_encodings: Vec::new(),
            declared_localization_patches: Vec::new(), localization_font_family: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutedSource {
    File(Vec<u16>),
    Archive { slot: u8 },
    Patch { index: usize },
}

#[derive(Debug, Clone)]
pub struct RoutedResource<T> { pub source: RoutedSource, pub value: T }

pub(crate) const MAX_PATH_UNITS: usize = 259;
pub(crate) const MAX_ARCHIVE_KEY_BYTES: usize = 2 * MAX_PATH_UNITS + 2;

pub(crate) fn encode_wide_name<'a>(name: &str, scratch: &'a mut [u16; MAX_PATH_UNITS])
    -> RuntimeResult<&'a [u16]> {
    let mut len = 0;
    for unit in name.encode_utf16().take_while(|&unit| unit != 0) {
        *scratch.get_mut(len).ok_or_else(|| error("resource path exceeds 259 UTF-16 units"))? = unit;
        len += 1;
    }
    Ok(&scratch[..len])
}

enum RouteSource<'a> { File(&'a [u16]), Archive(u8), Patch(usize) }

impl ResourceRouter {
    pub fn localization_font_family(&self) -> Option<&str> {
        self.localization_font_family.as_deref()
    }

    pub fn is_island_chinese_scene(&self, index: &crate::ResourceIndex, path: &Path) -> bool {
        Self::matches_archive(self.island_chinese_scene, index, path)
    }

    pub fn is_island_chinese_fes(&self, index: &crate::ResourceIndex, path: &Path) -> bool {
        Self::matches_archive(self.island_chinese_fes, index, path)
    }

    pub fn is_daydream_gbk_scene_archive(&self, index: &crate::ResourceIndex, path: &Path) -> bool {
        Self::matches_archive(self.daydream_gbk_scene_archive, index, path)
    }

    pub(crate) fn ignores_empty_archive_entry(&self, archive: usize, name: &str) -> bool {
        // Both versions of C301_02_end jump here, but this translation's
        // directory points to an empty member at EOF. Keep the base scene.
        self.campanella_glyph_patch == Some(archive) && name.eq_ignore_ascii_case("C301_03.cst")
    }

    pub fn localized_scene_encoding(
        &self, index: &crate::ResourceIndex, path: &Path,
    ) -> Option<LocalizedSceneEncoding> {
        self.localized_scene_encodings.iter().find_map(|&(archive, encoding)|
            Self::matches_archive(Some(archive), index, path).then_some(encoding))
    }

    pub fn is_declared_localization_patch(&self, index: &crate::ResourceIndex, path: &Path) -> bool {
        self.declared_localization_patches.iter()
            .any(|&archive| Self::matches_archive(Some(archive), index, path))
    }

    fn matches_archive(archive: Option<usize>, index: &crate::ResourceIndex, path: &Path) -> bool {
        archive.and_then(|archive| index.archives().get(archive))
            .is_some_and(|archive| index.root().join(&archive.path) == path)
    }

    pub fn route<T>(
        &self, name: &[u8], mode: ResourceMode,
        file: impl FnMut(&[u16]) -> RuntimeResult<Option<T>>,
        archive: impl FnMut(usize, &[u16]) -> RuntimeResult<Option<T>>,
    ) -> RuntimeResult<Option<RoutedResource<T>>> {
        let raw = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
        let (name, invalid) = SHIFT_JIS.decode_without_bom_handling(raw);
        if invalid { return Err(error("invalid CP932 resource name")); }
        self.route_utf16(encode_wide_name(&name, &mut [0; MAX_PATH_UNITS])?, mode, file, archive)
    }

    /// Callbacks distinguish an absent/open-failed resource (None) from an
    /// actual read error (Err). A successful empty value stops the search.
    pub fn route_utf16<T>(
        &self, name: &[u16], mode: ResourceMode,
        file: impl FnMut(&[u16]) -> RuntimeResult<Option<T>>,
        archive: impl FnMut(usize, &[u16]) -> RuntimeResult<Option<T>>,
    ) -> RuntimeResult<Option<RoutedResource<T>>> {
        self.route_with(name, mode, file, archive, |source, value| RoutedResource {
            source: match source {
                RouteSource::File(path) => RoutedSource::File(path.to_vec()),
                RouteSource::Archive(slot) => RoutedSource::Archive { slot },
                RouteSource::Patch(index) => RoutedSource::Patch { index },
            },
            value,
        })
    }

    pub(crate) fn route_value_utf16<T>(
        &self, name: &[u16], mode: ResourceMode,
        file: impl FnMut(&[u16]) -> RuntimeResult<Option<T>>,
        archive: impl FnMut(usize, &[u16]) -> RuntimeResult<Option<T>>,
    ) -> RuntimeResult<Option<T>> {
        self.route_with(name, mode, file, archive, |_, value| value)
    }

    fn route_with<T, U>(
        &self, name: &[u16], mode: ResourceMode,
        mut file: impl FnMut(&[u16]) -> RuntimeResult<Option<T>>,
        mut archive: impl FnMut(usize, &[u16]) -> RuntimeResult<Option<T>>,
        mut output: impl FnMut(RouteSource<'_>, T) -> U,
    ) -> RuntimeResult<Option<U>> {
        if self.slots.len() != 256 { return Err(error("resource router requires 256 slots")); }
        let name = terminated(name);
        check_path(name)?;
        let (prefix, internal) = split_name(name);
        for (index, mount) in self.patches.iter().enumerate() {
            if let Some(value) = archive(mount.archive, internal)? {
                return Ok(Some(output(RouteSource::Patch(index), value)));
            }
        }
        if mode == ResourceMode::File {
            return Ok(file(name)?.map(|value| output(RouteSource::File(name), value)));
        }
        let mut scratch = [0; MAX_PATH_UNITS];
        if list_prefix(prefix) {
            for group in &self.groups {
                if !prefix_equal(prefix, &group.prefix)? { continue; }
                for member in &group.members {
                    let mount = member.slot.and_then(|slot| self.slots[usize::from(slot)].archive.as_ref());
                    if let Some(found) = attempt(mode, member.slot, mount, internal,
                        &member.loose_directory, member.loose_enabled, true, &mut scratch, &mut file, &mut archive, &mut output)? {
                        return Ok(Some(found));
                    }
                }
            }
            return Ok(None);
        }
        for (index, slot) in self.slots.iter().enumerate() {
            let force_loose = mode == ResourceMode::LooseFirst && prefix.is_empty();
            let matches = if force_loose { true } else if mode == ResourceMode::Archive {
                match &slot.archive { Some(mount) => prefix_equal(prefix, &mount.path)?, None => false }
            } else { prefix_equal(prefix, &slot.prefix)? };
            if !matches { continue; }
            if let Some(found) = attempt(mode, Some(index as u8), slot.archive.as_ref(), internal,
                &slot.loose_directory, slot.loose_enabled || force_loose,
                mode == ResourceMode::ArchiveFirst, &mut scratch, &mut file, &mut archive, &mut output)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}

fn attempt<T, U>(
    mode: ResourceMode, slot: Option<u8>, mount: Option<&ArchiveMount>, internal: &[u16],
    directory: &[u16], enabled: bool, keep_empty_separator: bool,
    scratch: &mut [u16; MAX_PATH_UNITS],
    file: &mut impl FnMut(&[u16]) -> RuntimeResult<Option<T>>,
    archive: &mut impl FnMut(usize, &[u16]) -> RuntimeResult<Option<T>>,
    output: &mut impl FnMut(RouteSource<'_>, T) -> U,
) -> RuntimeResult<Option<U>> {
    let read_archive = |archive: &mut dyn FnMut(usize, &[u16]) -> RuntimeResult<Option<T>>|
        -> RuntimeResult<Option<(u8, T)>> {
        match (slot, mount) {
            (Some(slot), Some(mount)) => Ok(archive(mount.archive, internal)?
                .map(|value| (slot, value))),
            _ => Ok(None),
        }
    };
    if mode != ResourceMode::LooseFirst {
        if let Some((slot, value)) = read_archive(archive)? { return Ok(Some(output(RouteSource::Archive(slot), value))); }
    }
    if mode != ResourceMode::Archive && enabled {
        let directory = terminated(directory);
        let internal_start = directory.len() + usize::from(!directory.is_empty() || keep_empty_separator);
        let len = internal_start + internal.len();
        let path = scratch.get_mut(..len).ok_or_else(|| error("resource path exceeds 259 UTF-16 units"))?;
        path[..directory.len()].copy_from_slice(directory);
        if internal_start != directory.len() { path[directory.len()] = u16::from(b'\\'); }
        path[internal_start..].copy_from_slice(internal);
        if let Some(value) = file(path)? {
            return Ok(Some(output(RouteSource::File(path), value)));
        }
    }
    if mode == ResourceMode::LooseFirst {
        return Ok(read_archive(archive)?.map(|(slot, value)| output(RouteSource::Archive(slot), value)));
    }
    Ok(None)
}

pub(crate) fn terminated(name: &[u16]) -> &[u16] {
    &name[..name.iter().position(|&unit| unit == 0).unwrap_or(name.len())]
}

pub(crate) fn split_name(name: &[u16]) -> (&[u16], &[u16]) {
    match name.iter().position(|&unit| unit == u16::from(b'/')) {
        Some(index) => (&name[..index], &name[index + 1..]), None => (&[], name),
    }
}

pub(crate) fn prefix_equal(a: &[u16], b: &[u16]) -> RuntimeResult<bool> {
    let (a, b) = (terminated(a), terminated(b));
    if a.iter().chain(b).any(|&unit| unit > 127) {
        return Err(error("non-ASCII resource prefix comparison is not recovered"));
    }
    Ok(a.len() == b.len() && a.iter().zip(b).all(|(&a, &b)| (a as u8).eq_ignore_ascii_case(&(b as u8))))
}

pub(crate) fn list_prefix(prefix: &[u16]) -> bool {
    let component = prefix.rsplit(|&unit| unit == 47 || unit == 92).next().unwrap_or_default();
    component.iter().rposition(|&unit| unit == 46).is_some_and(|dot| {
        component[dot + 1..].iter().copied().eq([108,115,116])
            || component[dot + 1..].iter().map(|&unit| {
                if unit <= 127 { (unit as u8).to_ascii_lowercase() as u16 } else { unit }
            }).eq([108,115,116])
    })
}

fn check_path(path: &[u16]) -> RuntimeResult<()> {
    if path.len() > MAX_PATH_UNITS { Err(error("resource path exceeds 259 UTF-16 units")) } else { Ok(()) }
}

#[cfg(test)]
mod resource_lookup_tests {
    use super::*;

    #[test]
    fn resource_router_keeps_patch_and_loose_order_with_scratch() {
        let mut router = ResourceRouter::default();
        router.patches.push(ArchiveMount { archive: 3, path: Vec::new() });
        router.slots[0] = ResourceSlot {
            loose_directory: "data".encode_utf16().collect(),
            ..ResourceSlot::default()
        };
        let mut scratch = [0; MAX_PATH_UNITS];
        let name = encode_wide_name("entry.bin\0ignored", &mut scratch).unwrap();
        let calls = std::cell::RefCell::new(Vec::new());
        let file = |path: &[u16]| {
            calls.borrow_mut().push(1);
            assert_eq!(String::from_utf16(path).unwrap(), "data\\entry.bin");
            Ok(Some(7))
        };
        let archive = |mount, internal: &[u16]| {
            calls.borrow_mut().push(0);
            assert_eq!(mount, 3);
            assert_eq!(internal, name);
            Ok(None)
        };
        assert_eq!(router.route_value_utf16(name, ResourceMode::LooseFirst, file, archive).unwrap(), Some(7));
        assert_eq!(*calls.borrow(), [0, 1]);
        let routed = router.route_utf16(name, ResourceMode::LooseFirst, file, archive).unwrap().unwrap();
        assert_eq!(routed.source, RoutedSource::File("data\\entry.bin".encode_utf16().collect()));
    }

    #[test]
    fn resource_router_preserves_cp932_wide_case_rules() {
        let mut scratch = [0; MAX_ARCHIVE_KEY_BYTES];
        let name: Vec<_> = "\u{3042}aBc\0ignored".encode_utf16().collect();
        assert_eq!(wide_query_key(&name, &mut scratch).unwrap(), b"\x82\xa0aBC");
        assert_eq!(wide_query_key(&[u16::from(b'a'); MAX_PATH_UNITS], &mut scratch).unwrap(), [b'A'; MAX_PATH_UNITS]);
        assert!(wide_query_key(&[0xd800], &mut scratch).is_err());
        assert!(wide_query_key(&[0x2603], &mut scratch).is_err());
    }
}

pub(crate) fn error(message: &str) -> RuntimeError { RuntimeError::Host(message.to_owned()) }

pub(crate) fn has_category_directory(source: &str) -> RuntimeResult<bool> {
    let (bytes, _, invalid) = SHIFT_JIS.encode(source);
    if invalid { return Err(error("category input is not representable in CP932")); }
    let mut offset = 0;
    let mut separator = None;
    while offset < bytes.len() {
        if matches!(bytes[offset], 0x81..=0x9f | 0xe0..=0xef)
            && bytes.get(offset + 1).is_some_and(|&b| matches!(b, 0x40..=0x7e | 0x80..=0xfc)) {
            offset += 2;
        } else {
            if matches!(bytes[offset], b'/' | b'\\') { separator = Some(offset); }
            offset += 1;
        }
    }
    Ok(separator.is_some_and(|offset| offset > 0))
}

pub(crate) fn complete_category(
    config: &cs2_formats::ConfigXml, slot: u32, source: &str,
) -> RuntimeResult<String> {
    if slot >= 128 { return Err(error("INT category slot is outside 0..127")); }
    let source = source.split('\0').next().unwrap_or_default();
    if has_category_directory(source)? { return Ok(source.to_owned()); }
    let key = format!("int{slot:02}");
    let field = |leaf: &[u8], capacity: usize| -> RuntimeResult<String> {
        let bytes = config.text(&[b"document", b"INT", key.as_bytes(), leaf]).unwrap_or_default();
        let bytes = &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())];
        if bytes.len() >= capacity { return Err(error("INT field exceeds original capacity")); }
        String::from_utf8(bytes.to_vec()).map_err(|_| error("runtime INT field is not UTF-8"))
    };
    let prefix = field(b"int", 32)?;
    let extension = field(b"ext", 8)?;
    let (bytes, _, _) = SHIFT_JIS.encode(source);
    // The subsequent extension test scans raw bytes backwards. In
    // particular a DBCS trail 0x5c is a boundary here, unlike the first scan.
    let has_extension = bytes.rsplit(|&b| b == b'/' || b == b'\\').next()
        .unwrap_or_default().contains(&b'.');
    let filename = if has_extension { source.to_owned() } else { format!("{source}.{extension}") };
    let name = if prefix.is_empty() { filename } else { format!("{prefix}/{filename}") };
    check_path(&name.encode_utf16().collect::<Vec<_>>())?;
    Ok(name)
}

/// Directory indexing folds CP932 ASCII while skipping double-byte pairs.
pub(crate) fn directory_key(raw: &[u8]) -> Vec<u8> {
    let mut key = raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())].to_vec();
    let mut at = 0;
    while at < key.len() {
        if matches!(key[at], 0x81..=0x9f | 0xe0..=0xfc) && key.get(at + 1)
            .is_some_and(|&trail| matches!(trail, 0x40..=0x7e | 0x80..=0xfc)) { at += 2; }
        else { key[at] = key[at].to_ascii_uppercase(); at += 1; }
    }
    key
}

/// The original wide query skips TWO units when a unit has a nonzero high
/// byte. Retain the consequent skipped ASCII character; no slash folding.
pub(crate) fn wide_query_key<'a>(name: &[u16], scratch: &'a mut [u8; MAX_ARCHIVE_KEY_BYTES])
    -> RuntimeResult<&'a [u8]> {
    let name = terminated(name);
    check_path(name)?;
    if name.iter().all(|&unit| unit < 128) {
        for (byte, &unit) in scratch.iter_mut().zip(name) {
            *byte = (unit as u8).to_ascii_uppercase();
        }
        return Ok(&scratch[..name.len()]);
    }
    if char::decode_utf16(name.iter().copied()).any(|character| character.is_err()) {
        return Err(error("invalid UTF-16 archive name"));
    }
    let mut units = [0; MAX_PATH_UNITS];
    let units = &mut units[..name.len()];
    units.copy_from_slice(name);
    let mut at = 0;
    while at < units.len() {
        if units[at] & 0xff00 != 0 { at += 2; }
        else { if (97..=122).contains(&units[at]) { units[at] -= 32; } at += 1; }
    }
    let (status, _, written) = SHIFT_JIS.new_encoder().encode_from_utf16_without_replacement(units, scratch, true);
    match status {
        encoding_rs::EncoderResult::InputEmpty => Ok(&scratch[..written]),
        encoding_rs::EncoderResult::Unmappable(_) => Err(error("archive name is not representable in CP932")),
        encoding_rs::EncoderResult::OutputFull => Err(error("archive query exceeds CP932 key capacity")),
    }
}

impl ResourceRouter {
    /// Prepare mounts from actual inventory and INT config. Registration is
    /// explicit and ordered; no same-name archive is selected globally.
    pub(crate) fn from_index(
        index: &crate::ResourceIndex, config: Option<&cs2_formats::ConfigXml>,
        base: &Path, diagnostics: &mut Vec<ScanDiagnostic>,
    ) -> RuntimeResult<Self> {
        let mut builder = MountBuilder {
            index, base, router: Self::default(), occupied: [false; 256],
            active_lists: Vec::new(), diagnostics,
        };
        if let Some(config) = config {
            for slot in 0..128 {
                let key = format!("int{slot:02}");
                let field = |leaf: &[u8], limit: usize| -> RuntimeResult<String> {
                    let bytes = config.text(&[b"document", b"INT", key.as_bytes(), leaf]).unwrap_or_default();
                    let bytes = &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())];
                    if bytes.len() >= limit { return Err(error("startup INT field exceeds original fixed capacity")); }
                    String::from_utf8(bytes.to_vec()).map_err(|_| error("startup INT field is not UTF-8"))
                };
                // All fixed fields are loaded before registration; validate
                // even unused/default entries without changing their order.
                let _ = field(b"name", 32)?;
                let _ = field(b"ext", 8)?;
                let directory = field(b"dir", 260)?;
                // Startup 48d421..48d42b skips a zero archive-name field.
                if config.text(&[b"document", b"INT", key.as_bytes(), b"int"]).is_none() { continue; }
                let name = field(b"int", 32)?;
                if name.is_empty() { continue; }
                let loaded = builder.register(&name, &directory)?;
                if loaded.is_none() && (0..64).any(|need| {
                    config.integer(&[b"document", b"INT", format!("need{need:02}").as_bytes()], -1) == slot
                }) {
                    return Err(error(&format!("required startup INT registration failed for {name:?}")));
                }
            }
            if index.game_language() != GameLanguage::Japanese {
                builder.bind_island_translation();
            }
        } else {
            // For configuration-less tooling, expose actual mounts in stable
            // inventory order. This is an explicit host policy, not proof of
            // the original startup registration sequence.
            for archive in index.archives() {
                if patch_number(&archive.path).is_none() {
                    builder.register(&archive.path.to_string_lossy(), "")?;
                }
            }
        }
        let mut patches = index.archives().iter().enumerate().filter_map(|(archive, entry)| {
            let relative = entry.path.strip_prefix(base).ok()?;
            if relative.components().count() != 1 { return None; }
            patch_number(relative).map(|number| (number, archive, entry))
        }).collect::<Vec<_>>();
        patches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        builder.router.patches = patches.into_iter().filter(|(_, _, entry)| entry.is_readable())
            .map(|(_, archive, entry)| ArchiveMount { archive, path: entry.path.to_string_lossy().encode_utf16().collect() }).collect();
        builder.bind_localization_patches()?;
        let gbk_archives = GBK_SCENE_ARCHIVES.map(|(name, scenes)| builder.gbk_scene_archive(name, scenes));
        let daydream = builder.gbk_scene_archive(DAYDREAM_PATCH.0, DAYDREAM_PATCH.1);
        let campanella = builder.campanella_patch();
        // This patch replaced the base scene archive on disk. Keep its codec
        // even in Japanese mode so the remaining installed text is readable.
        if let Some(archive) = gbk_archives[0] {
            builder.router.localized_scene_encodings.push((archive, LocalizedSceneEncoding::Gbk));
        }
        if index.game_language() == GameLanguage::Japanese {
            let disabled = [gbk_archives[1], gbk_archives[2], campanella, builder.utate_glyph_patch(), daydream];
            builder.router.patches.retain(|mount| !disabled.contains(&Some(mount.archive)));
            return Ok(builder.router);
        }
        if builder.router.localization_font_family.is_none() {
            builder.router.localization_font_family = builder.installed_uif_font_family();
        }
        builder.router.campanella_glyph_patch = campanella;
        let labyrinth_patch = base.join(crate::resource::LABYRINTH_PATCH);
        if let Some((archive, entry)) = index.archives().iter().enumerate()
            .find(|(_, entry)| entry.is_readable() && physical_path_equal(&entry.path, &labyrinth_patch))
        {
            builder.router.patches.insert(0, ArchiveMount {
                archive, path: entry.path.to_string_lossy().encode_utf16().collect(),
            });
            builder.router.localized_scene_encodings.push((archive, LocalizedSceneEncoding::Gbk));
        }
        for archive in gbk_archives.into_iter().skip(1).flatten() {
            builder.router.localized_scene_encodings.push((archive, LocalizedSceneEncoding::Gbk));
        }
        builder.router.daydream_gbk_scene_archive = daydream;

        Ok(builder.router)
    }
}

struct MountBuilder<'a> {
    index: &'a crate::ResourceIndex,
    base: &'a std::path::Path,
    router: ResourceRouter,
    occupied: [bool; 256],
    active_lists: Vec<String>,
    diagnostics: &'a mut Vec<ScanDiagnostic>,
}

impl MountBuilder<'_> {
    fn bind_localization_patches(&mut self) -> RuntimeResult<()> {
        let relative = self.base.join(LOCALIZATION_MANIFEST);
        if !self.index.files().iter().any(|file| file.relative_path == relative) {
            return Ok(());
        }
        let path = self.index.root().join(relative);
        let read_error = |source| RuntimeError::Io { path: path.clone(), source };
        const MAX_MANIFEST_BYTES: usize = 64 * 1024;
        let mut bytes = Vec::new();
        std::fs::File::open(&path).map_err(read_error)?
            .take((MAX_MANIFEST_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(read_error)?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(error("cs2-localization.json exceeds 64 KiB"));
        }
        let manifest: LocalizationManifest = serde_json::from_slice(&bytes)
            .map_err(|cause| error(&format!("cs2-localization.json: {cause}")))?;
        let language = self.index.game_language();
        let use_translation = language != GameLanguage::Japanese;
        let mut patches = Vec::with_capacity(manifest.patches.len());
        let mut declared = BTreeSet::new();
        for patch in manifest.patches {
            let name = Path::new(&patch.archive);
            if name.file_name() != Some(name.as_os_str())
                || patch.archive.contains(['/', '\\', ':', '\0'])
                || !name.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("int"))
            {
                return Err(error("cs2-localization.json requires a local .int archive filename"));
            }
            if !declared.insert(patch.archive.to_ascii_lowercase()) {
                return Err(error(&format!("cs2-localization.json: duplicate archive {}", patch.archive)));
            }
            let relative = self.base.join(name);
            let Some((archive, entry)) = self.index.archives().iter().enumerate()
                .find(|(_, entry)| physical_path_equal(&entry.path, &relative) && entry.is_readable())
            else {
                if language == GameLanguage::Localized {
                    return Err(error(&format!("cs2-localization.json: unreadable archive {}", patch.archive)));
                }
                continue;
            };
            patches.push(ArchiveMount { archive, path: entry.path.to_string_lossy().encode_utf16().collect() });
            if use_translation {
                self.router.declared_localization_patches.push(archive);
                if let Some(encoding) = patch.scene_encoding {
                    self.router.localized_scene_encodings.push((archive, encoding));
                }
                if let Some(family) = patch.font_family {
                    let family = valid_font_family(&family)
                        .ok_or_else(|| error("cs2-localization.json: invalid font family"))?;
                    self.router.localization_font_family.get_or_insert_with(|| family.to_owned());
                }
            }
        }
        // Declared patches come first. Keep the original update order for the fallback.
        self.router.patches.retain(|existing|
            !patches.iter().any(|mount| mount.archive == existing.archive));
        if !use_translation { return Ok(()); }
        patches.append(&mut self.router.patches);
        self.router.patches = patches;
        Ok(())
    }

    fn installed_uif_font_family(&self) -> Option<String> {
        let relative = self.base.join("uif_config.json");
        let config = self.index.files().iter()
            .find(|file| physical_path_equal(&file.relative_path, &relative) && file.size <= 64 * 1024)?;
        let mut bytes = Vec::new();
        std::fs::File::open(self.index.root().join(&config.relative_path)).ok()?
            .take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 64 * 1024 { return None; }
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let config: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let substitution = &config["character_substitution"];
        let fonts = &config["font_manager"];
        let creation = &fonts["spoof_creation"];
        if substitution["enable"].as_bool() != Some(true)
            || fonts["enable"].as_bool() != Some(true)
            || creation["enable"].as_bool() != Some(true)
            || !fonts["resource_files"].as_array()?.iter().filter_map(serde_json::Value::as_str)
                .any(|name| self.index.files().iter().any(|file|
                    physical_path_equal(&file.relative_path, &self.base.join(name))))
        {
            return None;
        }
        valid_font_family(creation["override_face"].as_str()?).map(str::to_owned)
    }

    fn bind_island_translation(&mut self) {
        for (original, translated, marker) in [
            ("scene.int", "cnscene.int", "BAD_02.cst"),
            ("fes.int", "cnfes.int", "title.fes"),
        ] {
            let Some(chinese) = self.archive_named(translated) else { continue; };
            let Some(japanese) = self.archive_named(original) else { continue; };
            // These archives substitute the original slot, so a partial
            // overlay belongs in the ordinary localization manifest instead.
            let names: BTreeSet<_> = self.index.archives()[chinese].entries.iter()
                .map(|entry| entry.raw_name.to_ascii_lowercase()).collect();
            if !names.contains(marker.to_ascii_lowercase().as_bytes())
                || !self.index.archives()[japanese].entries.iter().all(|entry|
                    names.contains(&entry.raw_name.to_ascii_lowercase()))
            {
                continue;
            }
            let mut mounted = false;
            for slot in &mut self.router.slots {
                if let Some(mount) = &mut slot.archive && mount.archive == japanese {
                    mount.archive = chinese;
                    mounted = true;
                }
            }
            if mounted {
                if translated == "cnscene.int" {
                    self.router.island_chinese_scene = Some(chinese);
                } else {
                    self.router.island_chinese_fes = Some(chinese);
                }
            }
        }
    }

    fn archive_named(&self, name: &str) -> Option<usize> {
        let path = self.base.join(name);
        self.index.archives().iter().position(|entry|
            physical_path_equal(&entry.path, &path) && entry.is_readable())
    }

    fn archive_scene(&self, archive: usize, member: &str) -> Option<cs2_script::CstDocument> {
        let path = self.index.root().join(&self.index.archives()[archive].path);
        let candidate = self.index.archive_candidates(member).find(|candidate| {
            matches!(&candidate.location, crate::ResourceLocation::Archive { path: source, .. }
                if *source == path)
        })?;
        let bytes = self.index.read_candidate_bounded(candidate, 256 * 1024).ok()??;
        cs2_script::CstDocument::parse(&bytes).ok()
    }

    fn gbk_scene_archive(&self, name: &str, probes: &[&str]) -> Option<usize> {
        let archive = self.archive_named(name)?;
        probes.iter().any(|name| {
            let Some(scene) = self.archive_scene(archive, name) else { return false; };
            let dialogue = scene.records.iter().filter(|line| matches!(line.kind, 0x20 | 0x21));
            dialogue.clone().any(|line|
                SHIFT_JIS.decode_without_bom_handling_and_without_replacement(&line.text).is_none())
                && dialogue.into_iter().all(|line|
                    GBK.decode_without_bom_handling_and_without_replacement(&line.text).is_some())
        }).then_some(archive)
    }

    fn campanella_patch(&self) -> Option<usize> {
        let patch = self.archive_named(CAMPANELLA_GLYPH_PATCH)?;
        let scene = self.archive_named("scene.int")?;
        let transition = self.archive_scene(patch, "C301_02_end.cst")?;
        let destination = self.archive_scene(scene, "C301_03.cst")?;
        (transition.records.iter().any(|record| record.kind == 0x30 && record.text == b"next C301_03")
            && !destination.records.is_empty()
            && self.index.archives()[patch].entries.iter().any(|entry|
                entry.name.eq_ignore_ascii_case("C301_03.cst") && entry.size == 0))
            .then_some(patch)
    }

    fn utate_glyph_patch(&self) -> Option<usize> {
        let archive = self.archive_named("update02.int")?;
        let entries = &self.index.archives()[archive].entries;
        if !entries.iter().any(|entry| entry.name.eq_ignore_ascii_case("01_end.cst"))
            || !entries.iter().all(|entry| entry.name.to_ascii_lowercase().ends_with(".cst"))
        {
            return None;
        }
        let local_file = |name: &str| {
            let path = self.base.join(name);
            self.index.files().iter().find(|file| physical_path_equal(&file.relative_path, &path))
        };
        local_file("UTATEMEGURI.id")?;
        local_file("UtateMeguriSimplifiedChinese.otf")?;
        let config = local_file("uif_config.json")?;
        let mut bytes = Vec::new();
        std::fs::File::open(self.index.root().join(&config.relative_path)).ok()?
            .take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 64 * 1024 {
            return None;
        }
        let config: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let substitutions = &config["character_substitution"];
        let source = substitutions["source_characters"].as_str()?;
        let target = substitutions["target_characters"].as_str()?;
        (substitutions["enable"].as_bool() == Some(true) && !source.is_empty()
            && source.chars().count() == target.chars().count())
            .then_some(archive)
    }

    fn register(&mut self, prefix: &str, directory: &str) -> RuntimeResult<Option<u8>> {
        // PE 52c7f1..52c83b unloads an existing successful mount with the
        // same actual loaded name before taking the first free pointer slot.
        for (slot, state) in self.router.slots.iter_mut().enumerate() {
            if state.archive.as_ref().is_some_and(|mount| String::from_utf16_lossy(&mount.path).eq_ignore_ascii_case(prefix)) {
                state.archive = None; self.occupied[slot] = false;
            }
        }
        let Some(slot) = self.occupied.iter().position(|&occupied| !occupied) else {
            return Err(error("archive registrations exceed 256 slots"));
        };
        self.occupied[slot] = true; // -1 failed/list slots remain occupied.
        let directory_wide = directory.encode_utf16().collect::<Vec<_>>();
        self.router.slots[slot] = ResourceSlot {
            prefix: prefix.encode_utf16().collect(), loose_directory: directory_wide.clone(),
            loose_enabled: directory.is_empty() || self.directory_exists(directory), archive: None,
        };
        if list_prefix(&prefix.encode_utf16().collect::<Vec<_>>()) {
            if self.active_lists.iter().any(|name| name.eq_ignore_ascii_case(prefix)) {
                return Err(error("recursive archive list registration"));
            }
            let Some(path) = self.index_path(prefix, false).map(Path::to_path_buf) else {
                self.warn_archive_list(&self.base.join(prefix), "file is missing");
                return Ok(None);
            };
            let bytes = std::fs::read(self.index.root().join(&path)).map_err(|source| crate::RuntimeError::Io {
                path: self.index.root().join(&path), source,
            })?;
            if bytes.len() > 64 * 1024 * 1024 { return Err(error("archive list exceeds 64 MiB")); }
            let definitions = parse_list(&bytes)?;
            self.active_lists.push(prefix.to_owned());
            let group = self.router.groups.len();
            self.router.groups.push(ResourceGroup { prefix: prefix.encode_utf16().collect(), members: Vec::new() });
            for (directory, name) in definitions {
                let member_slot = self.register(&name, &directory)?;
                let enabled = self.directory_exists(&directory);
                if member_slot.is_none() && !name.is_empty()
                    && !list_prefix(&name.encode_utf16().collect::<Vec<_>>())
                {
                    self.warn_archive_list(&path, &format!("member {name:?} is missing or unreadable"));
                }
                self.router.groups[group].members.push(ResourceMember {
                    slot: member_slot, loose_directory: directory.encode_utf16().collect(), loose_enabled: enabled,
                });
            }
            self.active_lists.pop();
        } else if let Some(path) = self.index_path(prefix, true).map(std::path::Path::to_path_buf) {
            if let Some((archive, entry)) = self.index.archives().iter().enumerate().find(|(_, entry)| entry.path == path) {
                if entry.is_readable() {
                    // First attempt uses the registered name; fallback uses
                    // the actual base-qualified load path (mode2 compares it).
                    let actual = if path == std::path::PathBuf::from(prefix.replace('\\', "/")) {
                        prefix.to_owned()
                    } else { path.to_string_lossy().into_owned() };
                    self.router.slots[slot].archive = Some(ArchiveMount { archive, path: actual.encode_utf16().collect() });
                }
            }
            if self.router.slots[slot].archive.is_none() { return Ok(None); }
        } else {
            return Ok(None);
        }
        Ok(Some(slot as u8))
    }

    fn warn_archive_list(&mut self, path: &Path, detail: &str) {
        self.diagnostics.push(ScanDiagnostic {
            level: ScanDiagnosticLevel::Warning,
            path: path.to_path_buf(),
            message: format!("{ARCHIVE_LIST_WARNING_PREFIX}{detail}"),
        });
    }

    fn directory_exists(&self, directory: &str) -> bool {
        self.index.root().join(self.base).join(directory.replace('\\', "/")).is_dir()
    }

    fn index_path(&self, name: &str, archive: bool) -> Option<&std::path::Path> {
        let relative = std::path::PathBuf::from(name.replace('\\', "/"));
        for path in [&relative, &self.base.join(&relative)] {
            if archive {
                if let Some(entry) = self.index.archives().iter().find(|entry| physical_path_equal(&entry.path, path)) {
                    return Some(&entry.path);
                }
            } else if let Some(entry) = self.index.files().iter().find(|entry| physical_path_equal(&entry.relative_path, path)) {
                return Some(&entry.relative_path);
            }
        }
        None
    }
}

fn physical_path_equal(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.to_string_lossy().replace('\\', "/").eq_ignore_ascii_case(&b.to_string_lossy().replace('\\', "/"))
}

/// PE 52ca83..52cb2f/600800: no trimming/comments, LF or CRLF only,
/// split first forward slash; bytes are widened individually with CBW.
fn parse_list(data: &[u8]) -> RuntimeResult<Vec<(String, String)>> {
    let data = &data[..data.iter().position(|&b| b == 0).unwrap_or(data.len())];
    let mut members = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let newline = data[offset..].iter().position(|&b| b == b'\n').map(|at| offset + at);
        let end = newline.unwrap_or(data.len());
        let line = &data[offset..end];
        let line = if newline.is_some() { line.strip_suffix(b"\r").unwrap_or(line) } else { line };
        offset = newline.map_or(data.len(), |at| at + 1);
        if line.iter().any(|&b| b >= 128) { return Err(error("non-ASCII list CBW names need a version-specific host path")); }
        let Some(slash) = line.iter().position(|&b| b == b'/') else {
            return Err(error("archive list line has no directory/archive separator"));
        };
        let (directory, archive) = (&line[..slash], &line[slash + 1..]);
        if directory.len() >= 64 || archive.len() >= 32 {
            return Err(error("archive list member exceeds fixed directory/archive fields"));
        }
        members.push((String::from_utf8(directory.to_vec()).unwrap(), String::from_utf8(archive.to_vec()).unwrap()));
        if members.len() > 256 { return Err(error("archive list exceeds available registration slots")); }
    }
    Ok(members)
}

fn patch_number(path: &std::path::Path) -> Option<u8> {
    let name = path.file_name()?.to_str()?.as_bytes();
    if name.len() != 12 || !name[..6].eq_ignore_ascii_case(b"update") || !name[8..].eq_ignore_ascii_case(b".int")
        || !name[6..8].iter().all(u8::is_ascii_digit) { return None; }
    Some((name[6] - b'0') * 10 + name[7] - b'0')
}

#[cfg(test)]
mod island_translation_tests {
    use super::*;

    #[test]
    fn routes_local_island_text_archives_through_original_names() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../games/ISLAND");
        if !root.join("cnscene.int").is_file() || !root.join("cnfes.int").is_file() {
            return;
        }
        let index = crate::ResourceIndex::scan(root).unwrap();
        let router = index.resource_router().unwrap();
        let restored: ResourceRouter = serde_json::from_slice(&serde_json::to_vec(router).unwrap()).unwrap();
        assert_eq!(&restored, router);
        for (category, name, pack, sha256) in [
            (b"scene".as_slice(), "BAD_02", "cnscene.int",
                "eac9dbe3277572bca3505ecd36496b2f4fec852a63fa3cb11b1154d56e2b4f11"),
            (b"scene".as_slice(), "com01_selC", "cnscene.int",
                "de3a10ca5b7ed4d4059f66ad2440f6c49c37a7b8a351438012328fac1c479773"),
            (b"fes".as_slice(), "title", "cnfes.int",
                "6417ab8bf1bc70729efb1281ff99644b49bf6db2999ee511190559a3de5246de"),
        ] {
            let names = index.category_names(category, name).unwrap();
            let ordinary_candidate = index.find(&names[0]).unwrap();
            let wide = names[0].encode_utf16().collect::<Vec<_>>();
            for mode in [ResourceMode::LooseFirst, ResourceMode::Archive, ResourceMode::ArchiveFirst] {
                let candidate = index.resolve_mode_utf16(&wide, mode).unwrap().unwrap().value;
                assert_eq!(candidate, ordinary_candidate);
                let crate::ResourceLocation::Archive { path, .. } = &candidate.location else {
                    panic!("expected archive entry for {name}");
                };
                assert_eq!(*path, index.root().join(pack));
                assert_eq!(router.is_island_chinese_scene(&index, path), pack == "cnscene.int");
                assert_eq!(router.is_island_chinese_fes(&index, path), pack == "cnfes.int");
                let mut digest = crate::sha256::Sha256::default();
                digest.update(&index.read_candidate(candidate).unwrap());
                assert_eq!(digest.finish(), sha256);
            }
        }
        assert!(!router.is_island_chinese_scene(&index, &index.root().join("scene.int")));

        let japanese = crate::ResourceIndex::scan_with_language(index.root(), GameLanguage::Japanese).unwrap();
        for (category, name, pack) in [
            (b"scene".as_slice(), "BAD_02", "scene.int"),
            (b"fes".as_slice(), "title", "fes.int"),
        ] {
            let names = japanese.category_names(category, name).unwrap();
            let candidate = japanese.resolve_mode_candidate(&names[0], ResourceMode::LooseFirst)
                .unwrap().unwrap();
            assert!(matches!(&candidate.location, crate::ResourceLocation::Archive { path, .. }
                if *path == japanese.root().join(pack)));
        }
    }
}

#[cfg(test)]
mod localization_manifest_tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn campanella_loads_the_base_scene_after_the_localized_transition() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../games/祝福のカンパネラ");
        if !root.join(CAMPANELLA_GLYPH_PATCH).is_file() { return; }
        let index = crate::ResourceIndex::scan_with_language(root, GameLanguage::Localized).unwrap();
        let select_scene = |source| {
            index.category_names(b"scene", source).unwrap().into_iter().find_map(|name|
                index.resolve_mode_candidate(&name, ResourceMode::LooseFirst).unwrap()).unwrap()
        };
        let previous = select_scene("C301_02_end");
        assert!(matches!(&previous.location, crate::ResourceLocation::Archive { path, .. }
            if *path == index.root().join("update00.int")));
        let previous = cs2_script::CstDocument::parse(&index.read_candidate(previous).unwrap()).unwrap();
        assert!(previous.records.iter().any(|record| record.kind == 0x30 && record.text == b"next C301_03"));

        let empty = index.archive_candidates("C301_03.cst").find(|candidate|
            matches!(&candidate.location, crate::ResourceLocation::Archive { path, .. }
                if *path == index.root().join("update00.int"))).unwrap();
        assert!(index.read_candidate(empty).unwrap().is_empty());

        let scene = select_scene("C301_03");
        assert!(matches!(&scene.location, crate::ResourceLocation::Archive { path, .. }
            if *path == index.root().join("scene.int")));
        let bytes = index.read_candidate(scene).unwrap();
        let mut digest = crate::sha256::Sha256::default();
        digest.update(&bytes);
        assert_eq!(digest.finish(), "4b027e93e53dd26746d5220c202e47cfadadc94fc4a6277aacb8f35ca12a75e2");
        assert!(!cs2_script::CstDocument::parse(&bytes).unwrap().records.is_empty());

        let japanese = crate::ResourceIndex::scan_with_language(index.root(), GameLanguage::Japanese).unwrap();
        let transition = japanese.resolve_mode_candidate("scene.int/C301_02_end.cst", ResourceMode::LooseFirst)
            .unwrap().unwrap();
        assert!(matches!(&transition.location, crate::ResourceLocation::Archive { path, .. }
            if *path == japanese.root().join("scene.int")));
    }

    fn write_archive(path: &Path, name: &[u8], payload: &[u8]) {
        let mut bytes = vec![0; 80];
        bytes[..8].copy_from_slice(b"KIF\0\x01\0\0\0");
        bytes[8..8 + name.len()].copy_from_slice(name);
        bytes[72..76].copy_from_slice(&80u32.to_le_bytes());
        bytes[76..80].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn legacy_gbk_update_is_identified_by_its_scene_bytes() {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-legacy-gbk-{}-{timestamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let scene = |text: &[u8]| {
            let mut bytes = b"CatScene\0\0\0\0".to_vec();
            let length = (31 + text.len()) as u32;
            for word in [length, length - 16, 1, 8, 12, 1, 0, 0] {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            bytes.extend_from_slice(&[1, 0x20]);
            bytes.extend_from_slice(text);
            bytes.push(0);
            bytes
        };
        let patch = root.join("update01.int");
        write_archive(&root.join("scene.int"), b"op.cst", &scene(b"original"));
        for text in [b"\xd6\xd0\xb9\xfa".as_slice(), b"\xc4\xe3\xba\xc3\xd6\xd0\xb9\xfa"] {
            let translated = scene(text);
            write_archive(&patch, b"op.cst", &translated);
            let index = crate::ResourceIndex::scan(&root).unwrap();
            assert_eq!(index.resource_router().unwrap().localized_scene_encoding(&index, &patch),
                Some(LocalizedSceneEncoding::Gbk));
            assert_eq!(index.read_mode("scene.int/op.cst", ResourceMode::LooseFirst).unwrap(), Some(translated));
        }
        let japanese = crate::ResourceIndex::scan_with_language(&root, GameLanguage::Japanese).unwrap();
        assert_eq!(japanese.read_mode("scene.int/op.cst", ResourceMode::LooseFirst).unwrap(), Some(scene(b"original")));
        drop(japanese);
        write_archive(&patch, b"op.cst", &scene(b"\x82\xa0"));
        let japanese_update = crate::ResourceIndex::scan_with_language(&root, GameLanguage::Japanese).unwrap();
        assert_eq!(japanese_update.read_mode("scene.int/op.cst", ResourceMode::LooseFirst).unwrap(), Some(scene(b"\x82\xa0")));
        drop(japanese_update);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn installed_legacy_archives_keep_their_language_routing() {
        let games = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../games");
        for (game, archive, daydream) in [
            ("灰色的乐园v1", "scene.int", false),
            ("灰色的果实", "update01.int", false),
            ("突然之间发现我已恋上你", "update05.int", false),
            ("白昼夢の青写真", "update03.int", true),
        ] {
            let root = games.join(game);
            if !root.is_dir() { continue; }
            for language in [GameLanguage::Localized, GameLanguage::Japanese] {
                let index = crate::ResourceIndex::scan_with_language(&root, language).unwrap();
                let router = index.resource_router().unwrap();
                let (archive_id, entry) = index.archives().iter().enumerate().find(|(_, entry)|
                    physical_path_equal(&entry.path, Path::new(archive))).unwrap();
                let path = index.root().join(&entry.path);
                let localized = language == GameLanguage::Localized;
                let base = archive == "scene.int";
                assert_eq!(router.localized_scene_encoding(&index, &path),
                    ((localized || base) && !daydream).then_some(LocalizedSceneEncoding::Gbk),
                    "{game} {language:?}");
                assert_eq!(router.is_daydream_gbk_scene_archive(&index, &path), localized && daydream,
                    "{game} {language:?}");
                assert_eq!(router.patches.iter().any(|mount| mount.archive == archive_id),
                    localized && !base, "{game} {language:?}");
            }
        }
        let utate = games.join("うたてめぐり");
        if utate.join("update02.int").is_file() {
            for language in [GameLanguage::Localized, GameLanguage::Japanese] {
                let index = crate::ResourceIndex::scan_with_language(&utate, language).unwrap();
                let router = index.resource_router().unwrap();
                let archive = |name: &str| index.archives().iter().position(|entry|
                    physical_path_equal(&entry.path, Path::new(name))).unwrap();
                assert!(router.patches.iter().any(|mount| mount.archive == archive("update00.int")));
                assert_eq!(router.patches.iter().any(|mount| mount.archive == archive("update02.int")),
                    language == GameLanguage::Localized);
            }
        }
    }

    #[test]
    fn declared_patch_overlays_original_updates_and_tags_only_its_own_scenes() {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-localization-{timestamp}"));
        fs::create_dir(&root).unwrap();
        write_archive(&root.join("scene.int"), b"start.cst", b"original");
        write_archive(&root.join("update01.int"), b"opening.cst", b"Japanese update");
        write_archive(&root.join("translation.int"), b"opening.cst", b"translated");
        fs::write(root.join("installed.ttf"), []).unwrap();
        fs::write(root.join("uif_config.json"), br#"{
            "character_substitution": {"enable": true},
            "font_manager": {"enable": true, "resource_files": ["installed.ttf"],
                "spoof_creation": {"enable": true, "override_face": "Installed translation"}}
        }"#).unwrap();
        let mode = ResourceMode::LooseFirst;
        let index = crate::ResourceIndex::scan(&root).unwrap();
        assert_eq!(index.read_mode("scene.int/opening.cst", mode).unwrap().unwrap(), b"Japanese update");
        assert_eq!(index.resource_router().unwrap().localization_font_family(), Some("Installed translation"));
        drop(index);

        fs::write(root.join(LOCALIZATION_MANIFEST),
            br#"{"patches":[{"archive":"translation.int","scene_encoding":"gbk","font_family":"Overlay translation"}]}"#).unwrap();
        let index = crate::ResourceIndex::scan(&root).unwrap();
        assert_eq!(index.read_mode("scene.int/opening.cst", mode).unwrap().unwrap(), b"translated");
        assert_eq!(index.read_mode("scene.int/start.cst", mode).unwrap().unwrap(), b"original");
        let router = index.resource_router().unwrap();
        assert_eq!(router.localization_font_family(), Some("Overlay translation"));
        assert_eq!(router.localized_scene_encoding(&index, &root.join("translation.int")),
            Some(LocalizedSceneEncoding::Gbk));
        assert_eq!(router.localized_scene_encoding(&index, &root.join("scene.int")), None);
        let serialized = serde_json::to_vec(router).unwrap();
        assert_eq!(serde_json::from_slice::<ResourceRouter>(&serialized).unwrap(), *router);
        drop(index);
        let japanese = crate::ResourceIndex::scan_with_language(&root, GameLanguage::Japanese).unwrap();
        assert_eq!(japanese.read_mode("scene.int/opening.cst", mode).unwrap().unwrap(), b"Japanese update");
        assert_eq!(japanese.resource_router().unwrap().localization_font_family(), None);
        drop(japanese);
        let localized = crate::ResourceIndex::scan_with_language(&root, GameLanguage::Localized).unwrap();
        assert_eq!(localized.read_mode("scene.int/opening.cst", mode).unwrap().unwrap(), b"translated");
        drop(localized);
        fs::remove_file(root.join("translation.int")).unwrap();
        for language in [GameLanguage::Automatic, GameLanguage::Japanese] {
            let index = crate::ResourceIndex::scan_with_language(&root, language).unwrap();
            assert_eq!(index.read_mode("scene.int/opening.cst", mode).unwrap().unwrap(), b"Japanese update");
            assert_eq!(index.resource_router().unwrap().localization_font_family(),
                (language == GameLanguage::Automatic).then_some("Installed translation"));
        }
        let localized = crate::ResourceIndex::scan_with_language(&root, GameLanguage::Localized).unwrap();
        assert!(localized.read_mode("scene.int/opening.cst", mode).is_err());
        drop(localized);
        fs::remove_dir_all(root).unwrap();
    }
}
