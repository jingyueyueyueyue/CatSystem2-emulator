//! Evidence-backed engine capabilities shared by platform hosts.
//!
//! Registered wrappers take precedence over exact-identity quirks. Script
//! observations describe calls only: neither argument widths nor a generation
//! label authorize execution of an unknown native or an unknown receiver.
use std::collections::BTreeMap;

use crate::native_profile::{ConstantNativeReturn, FeatureProfile};
use crate::native_table::{OrdinaryNativeTable, StartupCompanionNatives, StateTreeCommands};

#[path = "engine_quirks.rs"]
mod quirks;
#[path = "engine_declared_quirks.rs"]
mod declared;
pub use declared::{DeclaredQuirkProvenance, DeclaredQuirks};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", content = "identity", rename_all = "snake_case")]
pub enum EvidenceSource {
    RegisteredTable,
    StartupCompanion,
    ExactPeQuirk(&'static str),
    ExactReviewedBody(&'static str),
    /// Validated declarative data bound to an exact PE and/or full script digest.
    DeclaredQuirk,
    VerifiedAbiBaseline,
    Unresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CapabilitySpec<T> {
    pub value: T,
    pub source: EvidenceSource,
}

/// These names describe recovered ABI families, not guessed release years or
/// filenames. Unknown remains unknown even when script call widths are known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineGeneration {
    #[default]
    Unknown,
    LegacyModelStateTree,
    LegacyCssStateTree,
    ModernStateTree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundRegistryAbi {
    Unavailable,
    Narrow,
    /// One reviewed PE passes UTF-16 character count as the W API byte count.
    WideCharacterCount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateTreeReceiver {
    LegacyModel,
    LegacyCss,
    /// The registered kind42 constructor installs CtrlSlider, whose recovered
    /// default leaf propagates these messages without writing a tree pointer.
    RemovedModelKind42,
    /// A wrapper was recovered; its target's state ABI is still unimplemented.
    UnsupportedReceiver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct StateTreeSpec {
    pub commands: StateTreeCommands,
    pub receiver: StateTreeReceiver,
}

impl StateTreeSpec {
    fn from_commands(commands: StateTreeCommands) -> Self {
        let receiver = match (commands.capture, commands.restore, commands.release) {
            (374, 375, 376) => StateTreeReceiver::LegacyModel,
            (380, 381, 382) => StateTreeReceiver::LegacyCss,
            _ => StateTreeReceiver::UnsupportedReceiver,
        };
        Self { commands, receiver }
    }

    fn generation(self) -> EngineGeneration {
        match self.receiver {
            StateTreeReceiver::LegacyModel => EngineGeneration::LegacyModelStateTree,
            StateTreeReceiver::LegacyCss => EngineGeneration::LegacyCssStateTree,
            StateTreeReceiver::RemovedModelKind42 => EngineGeneration::ModernStateTree,
            StateTreeReceiver::UnsupportedReceiver
                if (390..=460).contains(&self.commands.capture)
                    && self.commands.restore == self.commands.capture + 1
                    && self.commands.release == self.commands.capture + 2 =>
                EngineGeneration::ModernStateTree,
            StateTreeReceiver::UnsupportedReceiver => EngineGeneration::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FesCommandMap {
    commands: [Option<u32>; 14],
    system: u32,
}

impl FesCommandMap {
    fn from_commands(commands: &[u32], system: u32) -> Self {
        Self { commands: std::array::from_fn(|index| commands.get(index).copied()), system }
    }

    pub fn canonical(self, raw: u32) -> Option<u32> {
        const CANONICAL: [u32; 14] = [
            337, 338, 339, 340, 341, 342, 346, 347, 348, 349, 350, 353, 358, 357,
        ];
        if raw == self.system { return Some(343); }
        self.commands.iter().zip(CANONICAL).find_map(|(&observed, canonical)|
            (observed == Some(raw)).then_some(canonical))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EvidenceConflict {
    pub capability: &'static str,
    pub preferred: EvidenceSource,
    pub rejected: EvidenceSource,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EngineProfile {
    /// Filename/packaging description only. It never grants a capability or
    /// selects an ABI; only the four evidence levels below may do that.
    pub fingerprint_variant: Option<crate::EngineVariant>,
    pub generation: CapabilitySpec<EngineGeneration>,
    pub state_tree: Option<CapabilitySpec<StateTreeSpec>>,
    pub sound_registry_abi: CapabilitySpec<SoundRegistryAbi>,
    pub fes_controls: [Option<CapabilitySpec<u32>>; 2],
    pub fes_commands: Option<CapabilitySpec<FesCommandMap>>,
    pub conflicts: Vec<EvidenceConflict>,
    /// External provenance is retained once in reports, never leaked into a
    /// process-global string or duplicated in dispatch-path capability values.
    pub declared_quirk: Option<DeclaredQuirkProvenance>,
    pub baseline: Option<CapabilitySpec<EngineBaseline>>,
    pub evidence_pipeline: [EvidenceLevel; 4],
}

/// A baseline selects only a receiver already implemented and corroborated by
/// a complete registered wrapper/factory chain. It is not a version-year map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EngineBaseline {
    pub generation: EngineGeneration,
    pub state_tree_receiver: StateTreeReceiver,
    pub state_tree_target_kind: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EvidenceLevel { pub level: u8, pub name: &'static str, pub contract: &'static str }

const EVIDENCE_PIPELINE: [EvidenceLevel; 4] = [
    EvidenceLevel { level: 1, name: "registered_static_structure", contract: "complete bodies, factory, RTTI and companion registration; structural contradictions veto fallbacks" },
    EvidenceLevel { level: 2, name: "script_behavior_observations", contract: "whole script static audit and explicit bounded call observations; widths and control structure never authorize unknown execution" },
    EvidenceLevel { level: 3, name: "verified_abi_family_baseline", contract: "registered command triple and factory evidence select an implemented receiver; generation labels alone grant nothing" },
    EvidenceLevel { level: 4, name: "declarative_identity_quirks", contract: "bounded schema, exact PE/full-script identities and source citation; implemented semantic operations only; L1 veto preserved" },
];

/// Resolves current evidence without caching references to a previous entry's
/// table. A host can publish `resolve()` for diagnostics while using individual
/// allocation-free queries in its dispatch path.
#[derive(Clone, Copy)]
pub struct CapabilityResolver<'a> {
    ordinary: Option<&'a OrdinaryNativeTable>,
    companion: Option<&'a StartupCompanionNatives>,
    exact: Option<&'a FeatureProfile>,
    declared: Option<&'a DeclaredQuirks>,
    fingerprint_variant: Option<&'a crate::EngineVariant>,
}

impl<'a> CapabilityResolver<'a> {
    pub fn new(
        ordinary: Option<&'a OrdinaryNativeTable>,
        companion: Option<&'a StartupCompanionNatives>,
        exact: Option<&'a FeatureProfile>,
    ) -> Self { Self { ordinary, companion, exact, declared: None, fingerprint_variant: None } }

    pub fn with_fingerprint_variant(mut self, variant: Option<&'a crate::EngineVariant>) -> Self {
        self.fingerprint_variant = variant;
        self
    }

    pub fn with_declared_quirks(mut self, declared: Option<&'a DeclaredQuirks>) -> Self {
        self.declared = declared;
        self
    }

    pub fn state_tree(self) -> Option<CapabilitySpec<StateTreeSpec>> {
        self.ordinary.and_then(|table| table.state_tree_commands()
            .map(|commands| CapabilitySpec {
                value: resolved_state_tree(commands, table.null_task_factory()),
                source: EvidenceSource::RegisteredTable,
            }))
            .or_else(|| self.companion.and_then(|table| table.state_tree_commands
                .map(|commands| CapabilitySpec {
                    value: resolved_state_tree(commands, table.null_task_factory),
                    source: EvidenceSource::StartupCompanion,
                })))
    }

    pub fn sound_registry_abi(self) -> CapabilitySpec<SoundRegistryAbi> {
        self.declared.and_then(DeclaredQuirks::sound_registry_abi)
            .map(|value| CapabilitySpec { value, source: EvidenceSource::DeclaredQuirk })
            .or_else(|| self.exact.and_then(|profile| quirks::sound_registry_abi(profile.pe_sha256)
            .map(|value| CapabilitySpec { value, source: EvidenceSource::ExactPeQuirk(profile.pe_sha256) }))
            )
            .unwrap_or(CapabilitySpec { value: SoundRegistryAbi::Unavailable, source: EvidenceSource::Unresolved })
    }

    pub fn has_image_import(self) -> bool {
        match self.ordinary {
            Some(table) => table.has_image_import(),
            None => self.companion.is_some_and(|table| table.image_import),
        }
    }

    pub fn feature_constant(self, index: u32) -> Option<CapabilitySpec<ConstantNativeReturn>> {
        if let Some(table) = self.ordinary {
            // A present table with an unrecognized/nonconstant body vetoes an
            // identity fallback. A generation or script width cannot undo it.
            return table.feature_constant(index).map(|value| CapabilitySpec {
                value, source: EvidenceSource::RegisteredTable,
            });
        }
        if index == 925 && self.companion.is_some_and(|table| table.native925_zero) {
            return Some(CapabilitySpec { value: ConstantNativeReturn::Value(0),
                source: EvidenceSource::StartupCompanion });
        }
        self.declared.and_then(|declared| declared.feature_constant(index))
            .map(|value| CapabilitySpec { value, source: EvidenceSource::DeclaredQuirk })
            .or_else(|| self.exact.and_then(|profile| profile.constant(index).map(|value| CapabilitySpec {
            value, source: EvidenceSource::ExactReviewedBody(profile.pe_sha256),
        })))
    }

    pub fn fes_controls(self) -> [Option<CapabilitySpec<u32>>; 2] {
        let (commands, source) = if let Some(table) = self.ordinary {
            (table.fes_control_wrappers(), EvidenceSource::RegisteredTable)
        } else if let Some(table) = self.companion {
            (table.fes_control_wrappers, EvidenceSource::StartupCompanion)
        } else { return [None; 2]; };
        commands.map(|command| command.map(|value| CapabilitySpec { value, source }))
    }

    pub fn fes_commands(self) -> Option<CapabilitySpec<FesCommandMap>> {
        self.declared.and_then(DeclaredQuirks::fes_commands)
            .map(|value| CapabilitySpec { value, source: EvidenceSource::DeclaredQuirk })
            .or_else(|| self.exact.and_then(|profile| quirks::fes_commands(profile.pe_sha256)
            .map(|value| CapabilitySpec { value, source: EvidenceSource::ExactPeQuirk(profile.pe_sha256) }))
            )
    }

    pub fn canonical_fes_command(self, raw: u32) -> Option<CapabilitySpec<u32>> {
        canonical_fes_command(raw, self.fes_controls(), self.fes_commands())
    }

    pub fn optional_fes_decoration(self, kind: &[u8], command: &[u8]) -> bool {
        self.declared.is_some_and(|declared| declared.optional_fes_decoration(kind, command))
    }

    pub fn baseline(self) -> Option<CapabilitySpec<EngineBaseline>> {
        let state_tree = self.state_tree()?.value;
        if state_tree.receiver == StateTreeReceiver::UnsupportedReceiver { return None; }
        Some(CapabilitySpec { source: EvidenceSource::VerifiedAbiBaseline,
            value: EngineBaseline { generation: state_tree.generation(),
                state_tree_receiver: state_tree.receiver, state_tree_target_kind: 42 } })
    }

    pub fn resolve(self) -> EngineProfile {
        let state_tree = self.state_tree();
        let generation = state_tree.map(|spec| CapabilitySpec { value: spec.value.generation(), source: spec.source })
            .unwrap_or(CapabilitySpec { value: EngineGeneration::Unknown, source: EvidenceSource::Unresolved });
        let fes_controls = self.fes_controls();
        let fes_commands = self.fes_commands();
        let mut conflicts = Vec::new();
        if let (Some(ordinary), Some(companion)) = (self.ordinary, self.companion) {
            if ordinary.state_tree_commands().is_some() && companion.state_tree_commands.is_some()
                && ordinary.state_tree_commands() != companion.state_tree_commands {
                conflicts.push(EvidenceConflict { capability: "state-tree-wrapper",
                    preferred: EvidenceSource::RegisteredTable, rejected: EvidenceSource::StartupCompanion });
            }
        }
        if let Some(map) = fes_commands {
            for (index, canonical) in [341, 353].into_iter().enumerate() {
                if let Some(control) = fes_controls[index]
                    && map.value.canonical(control.value).is_some_and(|value| value != canonical) {
                    conflicts.push(EvidenceConflict { capability: "fes-control-command",
                        preferred: control.source, rejected: map.source });
                }
            }
        }
        EngineProfile { fingerprint_variant: self.fingerprint_variant.cloned(),
            generation, state_tree, sound_registry_abi: self.sound_registry_abi(),
            fes_controls, fes_commands, conflicts,
            declared_quirk: self.declared.map(|declared| declared.provenance().clone()),
            baseline: self.baseline(), evidence_pipeline: EVIDENCE_PIPELINE }
    }
}

fn resolved_state_tree(commands: StateTreeCommands, factory: crate::native_table::NullTaskFactory) -> StateTreeSpec {
    let mut spec = StateTreeSpec::from_commands(commands);
    if spec.receiver == StateTreeReceiver::UnsupportedReceiver
        && [commands.capture, commands.restore, commands.release].into_iter()
            .all(|command| factory.kind42_preserves_output(command))
    { spec.receiver = StateTreeReceiver::RemovedModelKind42; }
    spec
}

fn canonical_fes_command(
    raw: u32, controls: [Option<CapabilitySpec<u32>>; 2],
    map: Option<CapabilitySpec<FesCommandMap>>,
) -> Option<CapabilitySpec<u32>> {
    let [entry, locals] = controls;
    if entry.is_some_and(|spec| spec.value == raw) && locals.is_some_and(|spec| spec.value == raw) {
        // Two contradictory recovered operations cannot be disambiguated by a
        // hash quirk, a presumed numeric delta or a script argument width.
        return None;
    }
    for (spec, canonical) in [(entry, 341), (locals, 353)] {
        if let Some(spec) = spec && spec.value == raw {
            return Some(CapabilitySpec { value: canonical, source: spec.source });
        }
    }
    map.and_then(|spec| spec.value.canonical(raw)
        .map(|value| CapabilitySpec { value, source: spec.source }))
}

/// Compatibility facade for a host that already recovered the two wrappers
/// and computed an exact PE digest independently of its ordinary table.
pub fn canonical_fes_command_for_evidence(
    raw: u32, controls: [Option<u32>; 2], pe_sha256: &str,
) -> Option<u32> {
    let exact = crate::native_profile::profile_for_pe_sha256(pe_sha256, None);
    let resolver = CapabilityResolver::new(None, None, exact);
    canonical_fes_command(raw, controls.map(|command| command.map(|value|
        CapabilitySpec { value, source: EvidenceSource::RegisteredTable })), resolver.fes_commands())
        .map(|spec| spec.value)
}

/// Bounded L2 evidence. Deliberately has no capability-granting method.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct NativeCallObservations {
    calls: BTreeMap<u32, BTreeMap<usize, u64>>,
    dropped: u64,
}

impl NativeCallObservations {
    const MAX_SLOTS: usize = 2048;
    const MAX_WIDTHS: usize = 8;

    pub fn observe(&mut self, index: u32, argument_bytes: usize) {
        if !self.calls.contains_key(&index) && self.calls.len() >= Self::MAX_SLOTS {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let widths = self.calls.entry(index).or_default();
        if !widths.contains_key(&argument_bytes) && widths.len() >= Self::MAX_WIDTHS {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let count = widths.entry(argument_bytes).or_default();
        *count = count.saturating_add(1);
    }

    pub fn slots(&self) -> &BTreeMap<u32, BTreeMap<usize, u64>> { &self.calls }
    pub fn dropped(&self) -> u64 { self.dropped }
    pub fn conflicting_width_slots(&self) -> usize {
        self.calls.values().filter(|widths| widths.len() > 1).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_identity_and_call_widths_never_authorize_an_abi() {
        let mut calls = NativeCallObservations::default();
        calls.observe(688, 12);
        calls.observe(688, 16);
        assert_eq!(calls.conflicting_width_slots(), 1);
        let resolver = CapabilityResolver::new(None, None, None);
        assert_eq!(resolver.resolve().generation.value, EngineGeneration::Unknown);
        assert_eq!(resolver.sound_registry_abi().value, SoundRegistryAbi::Unavailable);
        assert_eq!(resolver.state_tree(), None);
        assert_eq!(resolver.feature_constant(925), None);
        assert_eq!(resolver.canonical_fes_command(341), None);
        for variant in [crate::EngineVariant::V401, crate::EngineVariant::Legacy,
            crate::EngineVariant::Steam, crate::EngineVariant::Extended] {
            let described = resolver.with_fingerprint_variant(Some(&variant));
            assert_eq!(described.resolve().fingerprint_variant, Some(variant.clone()));
            assert_eq!(described.state_tree(), None);
            assert_eq!(described.feature_constant(925), None);
            assert_eq!(described.sound_registry_abi().value, SoundRegistryAbi::Unavailable);
            assert_eq!(described.canonical_fes_command(341), None);
        }
    }

    #[test]
    fn recovered_modern_wrapper_does_not_authorize_a_legacy_receiver() {
        for capture in [390, 401, 434, 445, 460] {
            let spec = StateTreeSpec::from_commands(StateTreeCommands {
                capture, restore: capture + 1, release: capture + 2,
            });
            assert_eq!(spec.generation(), EngineGeneration::ModernStateTree);
            assert_eq!(spec.receiver, StateTreeReceiver::UnsupportedReceiver);
        }
    }

    #[test]
    fn exact_sound_quirks_preserve_reviewed_byte_count_abi() {
        let profiles = crate::native_profile::known_profiles();
        let narrow = CapabilityResolver::new(None, None, Some(&profiles[0]));
        let wide = CapabilityResolver::new(None, None, Some(&profiles[5]));
        assert_eq!(narrow.sound_registry_abi().value, SoundRegistryAbi::Narrow);
        assert_eq!(wide.sound_registry_abi().value, SoundRegistryAbi::WideCharacterCount);
        assert_eq!(narrow.feature_constant(909).unwrap().value, ConstantNativeReturn::Value(0));
        assert_eq!(narrow.feature_constant(688), None);
    }

    #[test]
    fn fes_structural_evidence_precedes_quirks_and_ambiguous_wrappers_fail_closed() {
        let digest = crate::native_profile::known_profiles()[0].pe_sha256;
        assert_eq!(canonical_fes_command_for_evidence(326, [Some(326), Some(310)], digest), Some(341));
        assert_eq!(canonical_fes_command_for_evidence(326, [Some(326); 2], digest), None);
        assert_eq!(canonical_fes_command_for_evidence(326, [None; 2], digest), Some(337));
        assert_eq!(canonical_fes_command_for_evidence(298, [Some(298), Some(310)], ""), Some(341));
    }

    #[test]
    fn native_call_observations_are_bounded_and_preserve_width_conflicts() {
        let mut calls = NativeCallObservations::default();
        for index in 0..(NativeCallObservations::MAX_SLOTS + 5) {
            calls.observe(index as u32, 4);
        }
        for width in 0..20 { calls.observe(0, width); }
        assert_eq!(calls.slots().len(), NativeCallObservations::MAX_SLOTS);
        assert_eq!(calls.slots()[&0].len(), NativeCallObservations::MAX_WIDTHS);
        assert_eq!(calls.conflicting_width_slots(), 1);
        assert!(calls.dropped() > 0);
    }
}
