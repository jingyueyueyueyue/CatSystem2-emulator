//! Explicit, bounded compatibility decisions for reviewed optional operations.
//! Unknown native calls, objects, command layouts and control flow have no
//! tolerant-success classification in this policy.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityMode {
    Strict,
    #[default]
    Tolerant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionalOperation {
    /// Type46 file export already completed; registration/activation have not
    /// begun and their observable result remains explicitly false/false.
    ExportSoundSchemeRegistration,
    /// Registration/activation already completed. This operation only displays
    /// a completion notice and has no effect on the actual scheme state.
    ExportSoundCompletionNotice,
    /// Registered modern factory42 is a slider. Its original receiver leaves
    /// the obsolete model-tree output unwritten; no state can be saved here.
    RemovedModelStateTree,
    /// PRELOAD only primes a cache; the actual load keeps its own required
    /// resource/decode contract and is never represented as completed here.
    FesPreloadCache,
    /// Exact-identity review declares this precise object kind and verb to be
    /// a decoration with no result, input registration or control-flow effect.
    DeclaredFesDecoration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequiredOperation { FesObjectConstruction, FesMediaCommand, FesControlCommand, ParticleAlgorithm, FeatureNative }

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(tag = "class", content = "operation", rename_all = "snake_case")]
pub enum CompatibilityOperation { Optional(OptionalOperation), Required(RequiredOperation) }

impl PartialEq<OptionalOperation> for CompatibilityOperation {
    fn eq(&self, other: &OptionalOperation) -> bool { *self == Self::Optional(*other) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilitySeverity { Recoverable, Required }

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct CompatibilityContext {
    pub native_index: Option<u32>,
    pub argument_bytes: Option<usize>,
    pub task_kind: Option<u32>,
    pub fes_object_kind: Option<String>,
    pub fes_command: Option<String>,
    pub script_offset: Option<usize>,
    pub parameter_count: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityAction { Reject, SkipOptional }

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CompatibilityDiagnostic {
    pub code: &'static str,
    pub operation: CompatibilityOperation,
    pub severity: CompatibilitySeverity,
    pub context: CompatibilityContext,
    pub mode: CompatibilityMode,
    pub action: CompatibilityAction,
    pub evidence: &'static str,
    pub detail: String,
}

/// Keeps classification and typed context through anyhow platform boundaries.
/// The live host supplies its mode and records the diagnostic on receipt.
#[derive(Clone, Debug)]
pub struct RequiredCompatibilityFailure(pub CompatibilityDiagnostic);

impl RequiredCompatibilityFailure {
    pub fn new(operation: RequiredOperation, context: CompatibilityContext, detail: impl Into<String>) -> Self {
        Self(CompatibilityMode::Tolerant.required_failure(operation, context, detail))
    }
}
impl std::fmt::Display for RequiredCompatibilityFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.0.code, self.0.detail)
    }
}
impl std::error::Error for RequiredCompatibilityFailure {}

impl CompatibilityMode {
    pub fn optional_failure(
        self, operation: OptionalOperation, detail: impl Into<String>,
    ) -> CompatibilityDiagnostic {
        let (code, evidence) = match operation {
            OptionalOperation::ExportSoundSchemeRegistration => (
                "export_sound_registry_abi_unavailable",
                "type46 files exported; registry receiver not entered; registered=false activated=false",
            ),
            OptionalOperation::ExportSoundCompletionNotice => (
                "export_sound_completion_notice_failed",
                "registered/activated phase committed before notice; notice result has no script payload",
            ),
            OptionalOperation::RemovedModelStateTree => (
                "removed_model_state_tree_receiver",
                "registered factory42 constructs CtrlSlider; recovered command default returns propagation and preserves output; returned failure=0; CSS and task state unchanged",
            ),
            OptionalOperation::FesPreloadCache => (
                "fes_preload_cache_unavailable",
                "PRELOAD is cache priming only; actual image loading and decoding retain their required error contracts",
            ),
            OptionalOperation::DeclaredFesDecoration => (
                "declared_fes_decoration_unavailable",
                "exact-identity review declares this object kind/verb has no query result, input or control-flow effect; no arguments evaluated and no layer state mutated",
            ),
        };
        CompatibilityDiagnostic { code, operation: CompatibilityOperation::Optional(operation), mode: self,
            severity: CompatibilitySeverity::Recoverable, context: CompatibilityContext::default(),
            action: if self == Self::Strict { CompatibilityAction::Reject } else { CompatibilityAction::SkipOptional },
            evidence, detail: detail.into() }
    }

    pub fn required_failure(self, operation: RequiredOperation, context: CompatibilityContext,
        detail: impl Into<String>) -> CompatibilityDiagnostic {
        let code = match operation {
            RequiredOperation::FesObjectConstruction => "fes_required_object_receiver_unavailable",
            RequiredOperation::FesMediaCommand => "fes_required_media_command_unavailable",
            RequiredOperation::FesControlCommand => "fes_required_control_command_unavailable",
            RequiredOperation::ParticleAlgorithm => "particle_required_callback_model_unavailable",
            RequiredOperation::FeatureNative => "feature_required_native_body_unavailable",
        };
        CompatibilityDiagnostic { code, operation: CompatibilityOperation::Required(operation),
            severity: CompatibilitySeverity::Required, context, mode: self, action: CompatibilityAction::Reject,
            evidence: "unreviewed receiver can affect results, input, task ownership or control flow; no optional-effect contract authorizes skipping",
            detail: detail.into() }
    }
}

/// Events are few and outside dispatch hot paths. Bound retained diagnostics
/// without changing the decision when an explicit audit run exceeds the cap.
#[derive(Clone, Debug, Default)]
pub struct CompatibilityPolicy {
    pub mode: CompatibilityMode,
    diagnostics: Vec<CompatibilityDiagnostic>,
    dropped: u64,
    occurrences: std::collections::BTreeMap<CompatibilityOperation, u64>,
}

impl CompatibilityPolicy {
    pub const MAX_DIAGNOSTICS: usize = 256;
    /// Retain the first four and then power-of-two occurrences per operation.
    /// Return true only when callers should also publish a text event.
    pub fn record(&mut self, diagnostic: CompatibilityDiagnostic) -> bool {
        self.record_for_event(diagnostic).is_some()
    }

    pub fn record_for_event(&mut self, diagnostic: CompatibilityDiagnostic) -> Option<&CompatibilityDiagnostic> {
        let occurrence = self.occurrences.entry(diagnostic.operation).or_default();
        *occurrence = occurrence.saturating_add(1);
        let publish = *occurrence <= 4 || occurrence.is_power_of_two();
        if publish && self.diagnostics.len() < Self::MAX_DIAGNOSTICS {
            self.diagnostics.push(diagnostic);
            self.diagnostics.last()
        } else {
            self.dropped = self.dropped.saturating_add(1);
            None
        }
    }
    pub fn diagnostics(&self) -> &[CompatibilityDiagnostic] { &self.diagnostics }
    pub fn dropped(&self) -> u64 { self.dropped }
    pub fn occurrences(&self) -> &std::collections::BTreeMap<CompatibilityOperation, u64> { &self.occurrences }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_rejects_and_tolerant_skips_only_reviewed_optional_operations() {
        for operation in [OptionalOperation::ExportSoundSchemeRegistration, OptionalOperation::ExportSoundCompletionNotice,
            OptionalOperation::RemovedModelStateTree, OptionalOperation::FesPreloadCache, OptionalOperation::DeclaredFesDecoration] {
            let strict = CompatibilityMode::Strict.optional_failure(operation, "fixture");
            let tolerant = CompatibilityMode::Tolerant.optional_failure(operation, "fixture");
            assert_eq!(strict.action, CompatibilityAction::Reject);
            assert_eq!(tolerant.action, CompatibilityAction::SkipOptional);
            assert_eq!(strict.code, tolerant.code);
            assert!(!strict.evidence.is_empty());
        }
    }

    #[test]
    fn diagnostic_capacity_does_not_affect_strict_decisions() {
        let mut policy = CompatibilityPolicy::default();
        for _ in 0..(CompatibilityPolicy::MAX_DIAGNOSTICS + 2) {
            policy.record(CompatibilityMode::Strict.optional_failure(
                OptionalOperation::ExportSoundSchemeRegistration, "fixture"));
        }
        assert!(policy.diagnostics().len() < 16);
        assert_eq!(policy.diagnostics().len() as u64 + policy.dropped(), (CompatibilityPolicy::MAX_DIAGNOSTICS + 2) as u64);
        assert_eq!(policy.occurrences()[&CompatibilityOperation::Optional(OptionalOperation::ExportSoundSchemeRegistration)], 258);
        assert!(policy.diagnostics().iter().all(|event| event.action == CompatibilityAction::Reject));
    }

    #[test]
    fn tolerant_required_receiver_failure_remains_typed_rejection() {
        let context = CompatibilityContext { task_kind: Some(34), fes_object_kind: Some("BUTTON".into()),
            fes_command: Some("unknown_query".into()), parameter_count: Some(3), ..Default::default() };
        let diagnostic = CompatibilityMode::Tolerant.required_failure(RequiredOperation::FesControlCommand, context.clone(), "fixture");
        assert_eq!(diagnostic.action, CompatibilityAction::Reject);
        assert_eq!(diagnostic.severity, CompatibilitySeverity::Required);
        assert_eq!(diagnostic.context, context);
    }
}
