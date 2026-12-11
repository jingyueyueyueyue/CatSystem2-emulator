//! Bounded declarative compatibility exceptions. A file never contains code,
//! pointer values, receiver layouts, native slot relocation or guessed opcodes.
//! Exact identities and an explicit review citation are required before these
//! already implemented semantic operations can be selected.
use super::{FesCommandMap, SoundRegistryAbi};
use crate::native_profile::ConstantNativeReturn;
use crate::native_table::OrdinaryNativeTable;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeclaredQuirkProvenance {
    pub id: String,
    pub source: String,
    pub evidence: String,
    pub pe_sha256: Option<String>,
    pub script_sha256: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DeclaredQuirks {
    provenance: DeclaredQuirkProvenance,
    sound_registry_abi: Option<SoundRegistryAbi>,
    feature_constants: BTreeMap<u32, ConstantNativeReturn>,
    fes_commands: Option<FesCommandMap>,
    optional_fes_commands: Vec<OptionalFesCommand>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u32,
    id: String,
    source: String,
    evidence: String,
    #[serde(default)] pe_sha256: Option<String>,
    #[serde(default)] script_sha256: Option<String>,
    #[serde(default)] sound_registry_abi: Option<SoundRegistryAbi>,
    #[serde(default)] feature_constants: Vec<FeatureConstant>,
    #[serde(default)] fes_commands: Option<FesCommands>,
    #[serde(default)] optional_fes_commands: Vec<OptionalFesCommand>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeatureConstant { slot: u32, result: ConstantResult }

#[derive(Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
enum ConstantResult { Continue, Value(u32) }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FesCommands {
    /// Ordered canonical operations 337,338,339,340,341,342,346,347,
    /// 348,349,350,353,358,357; older engines may omit the last two.
    commands: Vec<u32>,
    system: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionalFesCommand { kind: String, command: String }

impl DeclaredQuirks {
    pub const FILE_NAME: &'static str = "cs2-compatibility.json";
    pub const MAX_BYTES: usize = 64 * 1024;

    /// `script_sha256` must be a SHA-256 of the entire selected script bytes,
    /// never a call-width fingerprint or a filename. Every declared identity
    /// is an AND condition, so adding a script condition narrows a PE match.
    pub fn from_json(
        bytes: &[u8], pe_sha256: Option<&str>, script_sha256: Option<&str>,
    ) -> Result<Self, String> {
        Self::from_json_with_script_digest(bytes, pe_sha256, || script_sha256)
    }

    /// Obtain the selected script's digest only when the declaration binds to it.
    pub fn from_json_with_script_digest<T: AsRef<str>>(
        bytes: &[u8], pe_sha256: Option<&str>, script_sha256: impl FnOnce() -> Option<T>,
    ) -> Result<Self, String> {
        if bytes.len() > Self::MAX_BYTES { return Err("compatibility data exceeds 64 KiB".into()); }
        let document: Document = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid compatibility data: {error}"))?;
        if document.schema_version != 1 { return Err("unsupported compatibility schema_version".into()); }
        for (name, value, limit) in [
            ("id", document.id.as_str(), 64), ("source", document.source.as_str(), 512),
            ("evidence", document.evidence.as_str(), 4096),
        ] {
            if value.trim().is_empty() || value.len() > limit || value.chars().any(|c| c == '\0') {
                return Err(format!("compatibility {name} is missing, too long or contains NUL"));
            }
        }
        if document.pe_sha256.is_none() && document.script_sha256.is_none() {
            return Err("compatibility data needs an exact PE or full script SHA-256".into());
        }
        for (name, declared) in [
            ("PE", document.pe_sha256.as_deref()),
            ("script", document.script_sha256.as_deref()),
        ] {
            if let Some(declared) = declared {
                if declared.len() != 64 || !declared.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(format!("compatibility {name} SHA-256 is malformed"));
                }
            }
        }
        if document.pe_sha256.as_deref().is_some_and(|declared|
            !pe_sha256.is_some_and(|actual| declared.eq_ignore_ascii_case(actual))) {
            return Err("compatibility PE identity does not match the selected game".into());
        }
        if document.script_sha256.as_deref().is_some_and(|declared|
            !script_sha256().is_some_and(|actual| declared.eq_ignore_ascii_case(actual.as_ref()))) {
            return Err("compatibility script identity does not match the selected game".into());
        }
        if document.feature_constants.len() > 64 { return Err("too many declared feature constants".into()); }
        let mut feature_constants = BTreeMap::new();
        for feature in document.feature_constants {
            if !OrdinaryNativeTable::is_feature_slot(feature.slot) {
                return Err(format!("slot {} is not a reviewed feature-operation boundary", feature.slot));
            }
            let result = match feature.result {
                ConstantResult::Continue => ConstantNativeReturn::Continue,
                ConstantResult::Value(value) => ConstantNativeReturn::Value(value),
            };
            if feature_constants.insert(feature.slot, result).is_some() {
                return Err("duplicate declared feature slot".into());
            }
        }
        let fes_commands = document.fes_commands.map(|map| {
            if !matches!(map.commands.len(), 12 | 14) {
                return Err("FES command map needs exactly 12 or 14 reviewed operations".to_string());
            }
            let mut used = BTreeSet::new();
            if map.commands.iter().chain(std::iter::once(&map.system))
                .any(|&command| command == 0 || command > 65535 || !used.insert(command)) {
                return Err("FES command map has duplicate or invalid command numbers".into());
            }
            Ok(FesCommandMap::from_commands(&map.commands, map.system))
        }).transpose()?;
        if document.optional_fes_commands.len() > 64 { return Err("too many declared FES decorations".into()); }
        let mut optional_fes_commands = Vec::new();
        let mut seen = BTreeSet::new();
        for mut command in document.optional_fes_commands {
            command.kind.make_ascii_uppercase(); command.command.make_ascii_lowercase();
            // These declarations are restricted to pixel effects on objects
            // without their own button/scroll/input or script-result receiver.
            // Queries, geometry, dispatch, media loading and lifetime verbs
            // cannot be downgraded by this declarative format.
            if !matches!(command.kind.as_str(), "IMAGE" | "CIMAGE" | "DIFIMAGE" | "PLANE" | "CPLANE")
                || !matches!(command.command.as_str(), "blur" | "glow" | "outline" | "shadow" | "bloom"
                    | "distortion" | "noise" | "grayscale" | "saturation" | "hue" | "vignette") {
                return Err("declared optional FES command is outside the pixel-decoration boundary".into());
            }
            if !seen.insert((command.kind.clone(), command.command.clone())) {
                return Err("duplicate declared FES decoration".into());
            }
            optional_fes_commands.push(command);
        }
        if feature_constants.is_empty() && fes_commands.is_none() && document.sound_registry_abi.is_none()
            && optional_fes_commands.is_empty() {
            return Err("compatibility data declares no capability".into());
        }
        Ok(Self {
            provenance: DeclaredQuirkProvenance { id: document.id, source: document.source,
                evidence: document.evidence, pe_sha256: document.pe_sha256,
                script_sha256: document.script_sha256 },
            sound_registry_abi: document.sound_registry_abi, feature_constants, fes_commands, optional_fes_commands,
        })
    }

    pub fn provenance(&self) -> &DeclaredQuirkProvenance { &self.provenance }
    pub(super) fn sound_registry_abi(&self) -> Option<SoundRegistryAbi> { self.sound_registry_abi }
    pub(super) fn feature_constant(&self, slot: u32) -> Option<ConstantNativeReturn> {
        self.feature_constants.get(&slot).copied()
    }
    pub(super) fn fes_commands(&self) -> Option<FesCommandMap> { self.fes_commands }
    pub(super) fn optional_fes_decoration(&self, kind: &[u8], command: &[u8]) -> bool {
        self.optional_fes_commands.iter().any(|entry|
            kind.eq_ignore_ascii_case(entry.kind.as_bytes()) && command.eq_ignore_ascii_case(entry.command.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_profile::{CapabilityResolver, EvidenceSource};
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn fixture() -> serde_json::Value { serde_json::json!({
        "schema_version": 1, "id": "reviewed-fixture", "source": "fixture source",
        "evidence": "complete native body reviewed", "pe_sha256": DIGEST,
        "feature_constants": [{"slot": 925, "result": {"status": "value", "value": 0}}],
        "sound_registry_abi": "narrow"
    }) }

    #[test]
    fn identity_bound_declarations_select_only_implemented_operations() {
        let bytes = serde_json::to_vec(&fixture()).unwrap();
        let declared = DeclaredQuirks::from_json_with_script_digest(&bytes, Some(DIGEST), || -> Option<&str> {
            panic!("a PE-only declaration must never read or hash the script");
        }).unwrap();
        let resolver = CapabilityResolver::new(None, None, None).with_declared_quirks(Some(&declared));
        assert_eq!(resolver.feature_constant(925).unwrap().value, ConstantNativeReturn::Value(0));
        assert_eq!(resolver.feature_constant(688), None);
        assert_eq!(resolver.state_tree(), None);
        assert_eq!(resolver.sound_registry_abi().source, EvidenceSource::DeclaredQuirk);
        assert_eq!(resolver.resolve().declared_quirk.unwrap().id, "reviewed-fixture");
        assert!(DeclaredQuirks::from_json(&bytes, None, None).is_err());
        assert!(DeclaredQuirks::from_json(&bytes, Some(&"b".repeat(64)), None).is_err());
    }

    #[test]
    fn declarations_reject_unknown_fields_fake_width_identity_and_opcode_execution() {
        for key in ["native_aliases", "state_tree_receiver", "argument_bytes", "script_width_fingerprint"] {
            let mut value = fixture(); value[key] = serde_json::json!(12);
            assert!(DeclaredQuirks::from_json(&serde_json::to_vec(&value).unwrap(), Some(DIGEST), None).is_err());
        }
        let mut value = fixture(); value["feature_constants"][0]["slot"] = serde_json::json!(688);
        assert!(DeclaredQuirks::from_json(&serde_json::to_vec(&value).unwrap(), Some(DIGEST), None).is_err());
        let mut value = fixture(); value["script_sha256"] = serde_json::json!(DIGEST);
        assert!(DeclaredQuirks::from_json(&serde_json::to_vec(&value).unwrap(), Some(DIGEST), None).is_err());
        assert!(DeclaredQuirks::from_json(&vec![b' '; DeclaredQuirks::MAX_BYTES + 1], Some(DIGEST), None).is_err());
    }

    #[test]
    fn script_condition_is_exact_and_command_map_has_no_ambiguous_raw_command() {
        let mut value = fixture(); value["script_sha256"] = serde_json::json!(DIGEST);
        value["fes_commands"] = serde_json::json!({"commands": [1,2,3,4,5,6,7,8,9,10,11,12], "system": 13});
        let bytes = serde_json::to_vec(&value).unwrap();
        let declared = DeclaredQuirks::from_json(&bytes, Some(DIGEST), Some(DIGEST)).unwrap();
        assert_eq!(declared.fes_commands().unwrap().canonical(5), Some(341));
        assert_eq!(declared.fes_commands().unwrap().canonical(14), None);
        value["fes_commands"]["system"] = serde_json::json!(5);
        assert!(DeclaredQuirks::from_json(&serde_json::to_vec(&value).unwrap(), Some(DIGEST), Some(DIGEST)).is_err());
    }

    #[test]
    fn optional_fes_declarations_cannot_downgrade_input_queries_or_lifetime() {
        let mut value = fixture();
        value["optional_fes_commands"] = serde_json::json!([{"kind": "IMAGE", "command": "glow"}]);
        let declared = DeclaredQuirks::from_json(&serde_json::to_vec(&value).unwrap(), Some(DIGEST), None).unwrap();
        assert!(declared.optional_fes_decoration(b"IMAGE", b"GLOW"));
        assert!(!declared.optional_fes_decoration(b"BUTTON", b"glow"));
        for (kind, command) in [("BUTTON", "glow"), ("IMAGE", "getid"), ("IMAGE", "load"),
            ("IMAGE", "delete"), ("PLANE", "pos"), ("SLIDER", "glow")] {
            value["optional_fes_commands"] = serde_json::json!([{"kind": kind, "command": command}]);
            assert!(DeclaredQuirks::from_json(&serde_json::to_vec(&value).unwrap(), Some(DIGEST), None).is_err());
        }
    }
}
