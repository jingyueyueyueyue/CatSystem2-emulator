//! Versioned portable host graph. The CSS record contains an explicitly tagged
//! simulator graph, never an unverified original kind43 payload.
use std::collections::{BTreeMap, BTreeSet};
use serde::{Deserialize, Serialize};
use cs2_script::{VmSnapshotGroup, data_snapshot::ScriptDataObjectsSnapshot,
    shared_numeric_snapshot::SharedNumericStateSnapshot};
use crate::{OrdinaryTaskSnapshot, RuntimeResult, RuntimeError, RuntimeState, TaskClock, TaskMessage};
use crate::language::{LanguageState, LanguageNotificationCache};
use crate::message_object::input_snapshot::InputSamplingStateSnapshot;
use crate::object_state::{ImageExportStateSnapshot, ObjectAllocatorSnapshot};
use crate::scene_tools::SceneMessageMemorySnapshot;

// Desktop additionally proves the actual consumers: 41/42 must be the live
// FES SCROLL2/SLIDER lower tasks, never an unrelated legacy model kind42.
pub const SUPPORTED_TASK_KINDS: &[u32] = &[0, 1, 2, 6, 11, 12, 13, 15, 16, 18, 25, 26, 27, 28, 29, 30, 31, 34, 41, 42];
pub use cs2_formats::save::MAX_HOST_GRAPH_BYTES as MAX_GRAPH_BYTES;
pub use cs2_script::data_snapshot::wire_bytes;
const MAX_COMPONENT_BYTES: usize = 64 * 1024 * 1024;
// Version 4 includes standalone data objects, record stacks and parsed XML.
// Old unpublished simulator
// wire layouts are rejected before decoding; native game CSS is unaffected.
const MAGIC: &[u8] = cs2_formats::save::HOST_GRAPH_MAGIC;
#[path = "graph_codec.rs"]
mod codec;

/// A conservative alternative to exact file identity. Every field describes
/// actual bytes or the active host contract, never a presumed engine version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphCompatibilityIdentity {
    pub version: u32,
    pub pe_images: BTreeMap<String, String>,
    pub script_sources: BTreeMap<String, String>,
    pub programs: BTreeSet<String>,
    pub host_abi_sha256: String,
    #[serde(default)]
    pub component_schema: BTreeMap<String, u32>,
}

/// Consumer contracts are versioned independently. Changing a wire or its
/// semantic receiver requires incrementing the corresponding contract here.
pub fn graph_component_schema() -> BTreeMap<String, u32> {
    ["vm", "tasks", "messages", "scene", "fes_cpu", "resource_routes",
        "native_abi", "storage", "input", "pixels"].into_iter()
        .map(|name| (name.to_owned(), 1)).collect()
}

impl GraphCompatibilityIdentity {
    pub fn validate(&self) -> RuntimeResult<()> {
        let digest = |text: &str| text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !matches!(self.version, 1 | 2)
            || self.version == 1 && !self.component_schema.is_empty()
            || self.version == 2 && self.component_schema != graph_component_schema()
            || self.pe_images.is_empty() || self.pe_images.len() > 1024
            || self.script_sources.len() > 16_384 || self.programs.is_empty() || self.programs.len() > 65_536
            || !digest(&self.host_abi_sha256)
            || self.pe_images.iter().chain(&self.script_sources)
                .any(|(name, hash)| name.is_empty() || name.len() > 4096 || name.contains('\0') || !digest(hash))
            || self.programs.iter().any(|hash| !digest(hash))
        { return Err(invalid("host graph compatibility evidence is incomplete or invalid")); }
        Ok(())
    }
}

/// Hash every PE32 section, layout/ABI header and inter-section padding.
/// COFF build time, user-mode checksum and a proven unmapped certificate
/// directory are normalized. Unmapped overlays are excluded; executable/data
/// changes and malformed or non-x86 inputs never provide equivalent proof.
pub fn pe32_mapped_image_sha256(bytes: &[u8]) -> Option<String> {
    let word = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?));
    let dword = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?));
    if bytes.len() > 64 * 1024 * 1024 || bytes.get(..2)? != b"MZ" { return None; }
    let pe = usize::try_from(dword(0x3c)?).ok()?;
    if pe < 64 || bytes.get(pe..pe.checked_add(4)?)? != b"PE\0\0" || word(pe + 4)? != 0x14c { return None; }
    let count = usize::from(word(pe + 6)?);
    let optional = pe.checked_add(24)?;
    let optional_size = usize::from(word(pe + 20)?);
    if !(1..=96).contains(&count) || optional_size < 224 || word(optional)? != 0x10b { return None; }
    let sections = optional.checked_add(optional_size)?;
    let table_end = sections.checked_add(count.checked_mul(40)?)?;
    let headers = usize::try_from(dword(optional + 60)?).ok()?;
    let image_size = dword(optional + 56)?;
    let entry = dword(optional + 16)?;
    if headers < table_end || headers > bytes.len() || image_size < headers as u32 || image_size > 512 * 1024 * 1024 {
        return None;
    }
    let mut end = headers;
    let mut raw_regions = Vec::new();
    let mut virtual_regions = Vec::new();
    let mut executable = false;
    let mut entry_is_code = entry == 0;
    for index in 0..count {
        let section = sections + index * 40;
        let virtual_size = dword(section + 8)?;
        let virtual_start = dword(section + 12)?;
        let raw_size = usize::try_from(dword(section + 16)?).ok()?;
        let raw_start = usize::try_from(dword(section + 20)?).ok()?;
        let virtual_end = virtual_start.checked_add(virtual_size.max(raw_size as u32))?;
        if virtual_end > image_size || virtual_start < headers as u32 { return None; }
        if virtual_start != virtual_end {
            if virtual_regions.iter().any(|&(from, to)| virtual_start < to && from < virtual_end) { return None; }
            virtual_regions.push((virtual_start, virtual_end));
        }
        if raw_size != 0 {
            let raw_end = raw_start.checked_add(raw_size)?;
            if raw_start < headers || raw_end > bytes.len()
                || raw_regions.iter().any(|&(from, to)| raw_start < to && from < raw_end) { return None; }
            raw_regions.push((raw_start, raw_end));
            end = end.max(raw_end);
        }
        if dword(section + 36)? & 0x2000_0000 != 0 && raw_size != 0 {
            executable = true;
            entry_is_code |= entry >= virtual_start && entry < virtual_end;
        }
    }
    if !executable || !entry_is_code || dword(optional + 92)? < 5 { return None; }
    let certificates = usize::try_from(dword(optional + 128)?).ok()?;
    let certificate_bytes = usize::try_from(dword(optional + 132)?).ok()?;
    if (certificates == 0) != (certificate_bytes == 0)
        || certificate_bytes != 0 && (certificates < end
            || certificates.checked_add(certificate_bytes)? > bytes.len()) { return None; }
    let mut mapped = bytes[..end].to_vec();
    mapped[pe + 8..pe + 12].fill(0); // COFF TimeDateStamp
    mapped[optional + 64..optional + 68].fill(0); // user-mode CheckSum
    mapped[optional + 128..optional + 136].fill(0); // unmapped certificate table
    Some(cs2_script::sha256(&mapped))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalBindingSnapshot { Vm(u32), Detached(usize) }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VmOwner { Root, Attached, Ordinary }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecordSnapshot {
    pub kind: u32, pub clock: TaskClock, pub deletion: u32,
    pub ordinary: Option<OrdinaryTaskSnapshot>, pub queued: Vec<TaskMessage>,
    pub context: Vec<u8>, pub had_vm: bool, pub property: u32,
    pub external: Option<ExternalBindingSnapshot>, pub language: LanguageNotificationCache,
    pub shared_area: Option<u64>, pub registered: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SceneNodeSnapshot {
    pub id: u32, pub kind: u32, pub parent: u32, pub name: String,
    pub size_bits: [u32; 2], pub position_bits: [u32; 3], pub scale_bits: [u32; 3],
    pub color: u32, pub overlay_color: u32, pub visible: bool, pub initialized: bool,
    pub fes_block_name: Vec<u8>, pub fes_object_prefix: Vec<u8>, pub fes_bank: u32,
    pub fes_parameters: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageFrameSnapshot {
    pub size: [u32; 2],
    #[serde(with = "wire_bytes")]
    pub rgba: Vec<u8>,
    pub container: u32,
    pub frame_id: Option<u32>, pub bit_depth: u8, pub offset: [i32; 2],
    pub canvas_size: [u32; 2], pub base: [i32; 2], pub alpha_flag: u32,
    pub attributes: BTreeMap<u16, [u32; 5]>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageResourceSnapshot {
    pub image: ImageFrameSnapshot, pub owner: Option<u32>, pub references: usize,
    pub has_source_layer: bool, pub updated: bool, pub uses_alpha: bool,
    pub auxiliary: u32, pub attributes: BTreeMap<u32, [u32; 5]>,
    pub source_layers: Option<ImageResourceLayersSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageSourceLayerSnapshot {
    pub frames: BTreeMap<u32, ImageFrameSnapshot>, pub selected: u32,
    pub animation: cs2_script::anm::snapshot::ImageAnimationSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageResourceRoundSnapshot {
    pub now: u32, pub cursor: usize, pub restart: bool, pub started: bool, pub changed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageResourceLayersSnapshot {
    pub layers: Vec<ImageSourceLayerSnapshot>, pub bounds: Option<[i32; 4]>,
    pub canvas: [u32; 2], pub base: Option<[i32; 2]>,
    pub pending: Option<ImageResourceRoundSnapshot>, pub changed: bool,
    pub surface: Option<ImageResourceSurfaceSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageResourceRegistrationSnapshot {
    pub position: [i32; 2], pub pivot: [i32; 2], pub size: [u32; 2],
    pub history: Option<[i32; 4]>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageResourceSurfaceSnapshot {
    pub size: [u32; 2], pub tile: [u32; 2],
    pub registrations: Vec<ImageResourceRegistrationSnapshot>,
    pub dirty: Vec<Option<[i32; 4]>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObjectGraphSnapshot {
    pub version: u32, pub pe_sha256: String, pub root: u32, pub next_task_id: u32,
    pub host_continuation: Vec<u8>, pub external_size: usize, pub configured_shared_slots: usize,
    pub records: BTreeMap<u32, TaskRecordSnapshot>, pub reserved: BTreeSet<u32>,
    pub external_tasks: BTreeSet<u32>, pub parents: BTreeMap<u32, u32>,
    pub nodes: BTreeMap<u32, SceneNodeSnapshot>, pub programs: VmSnapshotGroup,
    pub vm_owners: BTreeMap<u32, VmOwner>, pub detached_external: Vec<Vec<u8>>,
    pub factory_external: Option<ExternalBindingSnapshot>,
    pub numeric: SharedNumericStateSnapshot, pub scene_memory: SceneMessageMemorySnapshot,
    pub input: InputSamplingStateSnapshot, pub allocator: ObjectAllocatorSnapshot,
    pub top_clock: [u32; 2], pub state: RuntimeState,
    pub image_pixels: BTreeMap<u32, ImageFrameSnapshot>, pub wrapper_pixels: BTreeMap<u32, u32>,
    pub wrapper_owners: BTreeMap<u32, u32>, pub image_control: BTreeMap<u32, u32>,
    pub image_export: ImageExportStateSnapshot, pub back_buffer: ImageFrameSnapshot,
    pub image_resources: BTreeMap<u32, ImageResourceSnapshot>,
    /// Desktop image-list component: shared entries, frame tables and cursors.
    #[serde(with = "wire_bytes")]
    pub image_lists: Vec<u8>,
    pub message_defaults: Option<crate::message_object::MessageDefaults>,
    pub graphics_canvas: ImageFrameSnapshot,
    pub data: ScriptDataObjectsSnapshot,
    pub backlogs: BTreeMap<u32, crate::backlog::BacklogSnapshot>,
    pub emocon: BTreeMap<u32, crate::emocon::EmoconConfiguration>,
    pub pending_messages: Vec<TaskMessage>, pub pending_fes_events: Vec<(u32, Option<crate::InputEvent>)>,
    pub message_wait_address: Option<u32>, pub current_parameter: u32,
    pub menu_items: Vec<(u32, u32)>, pub debug_mode: u32, pub sound_config_enabled: u32,
    pub auto_select: u32, pub system_config: [Vec<u8>; 4], pub encoding: u32,
    pub random_integer: Vec<u32>, pub random_float: Vec<u32>, pub random_indices: [usize; 2],
    pub languages: LanguageState, pub language_dirty: u32,
}

/// Component wire shares the enclosing graph's version and resource bounds.
pub fn encode_component<T: Serialize>(value: &T) -> RuntimeResult<Vec<u8>> {
    codec::encode(value, &[], MAX_COMPONENT_BYTES).map_err(|error| invalid(&error.to_string()))
}
pub fn decode_component<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> RuntimeResult<T> {
    codec::decode(bytes, MAX_COMPONENT_BYTES).map_err(|error| invalid(&error.to_string()))
}

pub fn encode_image_component<T: Serialize>(value: &T, prefix: &[u8]) -> RuntimeResult<Vec<u8>> {
    codec::encode(value, prefix, MAX_GRAPH_BYTES).map_err(|error| invalid(&error.to_string()))
}

pub fn decode_image_component<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> RuntimeResult<T> {
    codec::decode(bytes, MAX_GRAPH_BYTES).map_err(|error| invalid(&error.to_string()))
}

impl ObjectGraphSnapshot {
    pub fn validate_structure(&self) -> RuntimeResult<()> {
        if self.version != 4 || self.records.len() > 1_000_000 || self.reserved.len() > 1_000_000
            || self.parents.len() > 1_000_000 || self.nodes.len() > 1_000_000
            || !self.records.contains_key(&self.root)
            || self.vm_owners.keys().ne(self.programs.programs.keys())
            || self.numeric.task_bindings.keys().ne(self.records.keys())
            || self.random_integer.len() != 624 || self.random_float.len() != 624
            || self.random_indices.iter().any(|&index| index > 624) || self.encoding > 2
            || self.pending_messages.len() > 1_000_000 || self.pending_fes_events.len() > 1_000_000
            || self.detached_external.len() > 1_000_000 || self.emocon.len() > 65_536
            || self.image_pixels.len() > 1_000_000 || self.image_resources.len() > 1_000_000
            || self.host_continuation.len() > MAX_COMPONENT_BYTES
            || self.image_lists.len() > MAX_GRAPH_BYTES
        { return Err(invalid("host graph has invalid version, identity sets or fixed-size state")); }
        for (&id, record) in &self.records {
            if !SUPPORTED_TASK_KINDS.contains(&record.kind) || record.queued.len() > 1_000_000
                || record.context.len() > 31 || record.context.contains(&0)
                || record.ordinary.is_some() != matches!(record.kind, 0 | 12)
            { return Err(invalid("host graph has an unsupported task family or invalid task record")); }
            if let Some(ordinary) = &record.ordinary {
                ordinary.validate()?;
                if ordinary.task_id as u32 != id || ordinary.has_vm != (self.vm_owners.get(&id) == Some(&VmOwner::Ordinary)) {
                    return Err(invalid("ordinary VM owner differs from its task record"));
                }
            }
            if record.shared_area != self.numeric.task_bindings[&id] {
                return Err(invalid("task numeric binding differs from the shared group"));
            }
        }
        let root_vms = self.vm_owners.iter().filter(|(_, owner)| **owner == VmOwner::Root).collect::<Vec<_>>();
        if root_vms.len() > 1 || root_vms.first().is_some_and(|(id, _)| **id != self.root)
            || self.vm_owners.keys().any(|id| !self.records.contains_key(id))
            || self.external_tasks.iter().any(|id| !self.records.contains_key(id))
        { return Err(invalid("host graph VM root/attached ownership is invalid")); }
        for (&id, node) in &self.nodes {
            if node.id != id || self.parents.get(&id) != Some(&node.parent)
                || self.records.get(&id).is_none_or(|record| record.kind != node.kind)
                || node.name.len() > 65536 || node.fes_parameters.len() != 512
            { return Err(invalid("host graph scene metadata differs from its task tree")); }
        }
        for (&id, &parent) in &self.parents {
            if !self.records.contains_key(&id) || (parent != self.root && !self.records.contains_key(&parent)) {
                return Err(invalid("host graph task parent is absent"));
            }
            let mut path = BTreeSet::new();
            let mut cursor = id;
            while cursor != self.root {
                if !path.insert(cursor) || path.len() > 256 {
                    return Err(invalid("host graph task hierarchy is cyclic or too deep"));
                }
                cursor = *self.parents.get(&cursor).ok_or_else(|| invalid("host graph has a disconnected task"))?;
            }
        }
        if self.records.keys().any(|id| *id != self.root && !self.parents.contains_key(id)) {
            return Err(invalid("host graph has a task outside the restored hierarchy"));
        }
        let mut external_bytes = 0usize;
        for bytes in &self.detached_external {
            external_bytes = external_bytes.checked_add(bytes.len()).filter(|&total| total <= MAX_COMPONENT_BYTES)
                .ok_or_else(|| invalid("detached external group exceeds 64 MiB"))?;
        }
        self.numeric.validate()?;
        self.scene_memory.validate()?;
        self.input.validate()?;
        if self.input.host_input != self.state.input {
            return Err(invalid("host graph has conflicting input state copies"));
        }
        self.data.validate()?;
        if self.input.frame != self.state.clock.frame { return Err(invalid("host graph input and clock have different frames")); }
        for (&owner, configuration) in &self.emocon {
            if !self.records.contains_key(&owner) { return Err(invalid("emocon owner is absent from host graph")); }
            configuration.validate()?;
        }
        Ok(())
    }

    pub fn encode(&self) -> RuntimeResult<Vec<u8>> {
        self.validate_structure()?;
        codec::encode(self, MAGIC, MAX_GRAPH_BYTES).map_err(|error| RuntimeError::InvalidSave(error.to_string()))
    }

    pub fn decode(bytes: &[u8]) -> RuntimeResult<Self> {
        if bytes.len() > MAX_GRAPH_BYTES || !bytes.starts_with(MAGIC) {
            return Err(invalid("CSS record is not a supported versioned host graph"));
        }
        let saved: Self = codec::decode(&bytes[MAGIC.len()..], MAX_GRAPH_BYTES - MAGIC.len())
            .map_err(|error| RuntimeError::InvalidSave(error.to_string()))?;
        saved.validate_structure()?;
        Ok(saved)
    }
}

fn invalid(message: &str) -> RuntimeError { RuntimeError::InvalidSave(message.into()) }

#[cfg(test)]
mod compatibility_tests {
    use super::*;

    fn image() -> Vec<u8> {
        let mut bytes = vec![0; 0x400];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
        bytes[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&224u16.to_le_bytes());
        bytes[0x98..0x9a].copy_from_slice(&0x10bu16.to_le_bytes());
        for (offset, value) in [(0xa8, 0x1000u32), (0xd0, 0x2000), (0xd4, 0x200),
            (0xf4, 16), (0x180, 0x200), (0x184, 0x1000), (0x188, 0x200), (0x18c, 0x200), (0x19c, 0x6000_0020)] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[0x200] = 0xc3;
        bytes
    }

    #[test]
    fn component_contracts_reject_unknown_or_missing_versions_and_decode_legacy() {
        #[derive(Serialize)]
        struct Legacy { version: u32, pe_images: BTreeMap<String, String>, script_sources: BTreeMap<String, String>,
            programs: BTreeSet<String>, host_abi_sha256: String }
        let old = Legacy { version: 1, pe_images: [("game.exe".to_owned(), "a".repeat(64))].into(),
            script_sources: BTreeMap::new(), programs: ["b".repeat(64)].into(), host_abi_sha256: "c".repeat(64) };
        let mut identity: GraphCompatibilityIdentity = decode_component(&encode_component(&old).unwrap()).unwrap();
        identity.validate().unwrap();
        identity.version = 2;
        assert!(identity.validate().is_err());
        identity.component_schema = graph_component_schema(); identity.validate().unwrap();
        identity.component_schema.insert("vm".into(), 999);
        assert!(identity.validate().is_err());
    }

    #[test]
    fn graph_pe_identity_normalizes_only_proven_nonexecution_metadata() {
        let original = image();
        let mut signed = original.clone(); signed.extend_from_slice(&[0; 16]);
        signed[0x88..0x8c].copy_from_slice(&123u32.to_le_bytes());
        signed[0xd8..0xdc].copy_from_slice(&456u32.to_le_bytes());
        signed[0x118..0x11c].copy_from_slice(&0x400u32.to_le_bytes());
        signed[0x11c..0x120].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(pe32_mapped_image_sha256(&original), pe32_mapped_image_sha256(&signed));
        signed[0x118..0x11c].copy_from_slice(&0x200u32.to_le_bytes());
        assert!(pe32_mapped_image_sha256(&signed).is_none());
    }

    #[test]
    fn graph_pe_identity_accepts_only_trailing_overlay_changes() {
        let original = image();
        let mut overlay = original.clone();
        overlay.extend_from_slice(b"unmapped-overlay");
        assert_ne!(cs2_script::sha256(&original), cs2_script::sha256(&overlay));
        assert_eq!(pe32_mapped_image_sha256(&original), pe32_mapped_image_sha256(&overlay));
        for offset in [0x200, 0x180, 0xa8] {
            let mut changed = original.clone();
            changed[offset] ^= 1;
            assert_ne!(pe32_mapped_image_sha256(&original), pe32_mapped_image_sha256(&changed));
        }
        assert!(pe32_mapped_image_sha256(b"unidentified executable").is_none());
        assert!(pe32_mapped_image_sha256(&original[..0x3ff]).is_none());
        let mut invalid = original;
        invalid[0x188..0x18c].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(pe32_mapped_image_sha256(&invalid).is_none());
    }
}
