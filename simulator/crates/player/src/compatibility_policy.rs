//! Public policy controls and structured diagnostics for optional host actions.
use cs2_runtime::compatibility_policy::{CompatibilityAction, CompatibilityContext, CompatibilityDiagnostic,
    CompatibilityMode, OptionalOperation, RequiredOperation};

pub(super) fn record_diagnostic(policy: &mut cs2_runtime::compatibility_policy::CompatibilityPolicy,
    events: &mut Vec<crate::LogicEvent>, frame: u64, task: u32, diagnostic: CompatibilityDiagnostic) {
    let Some(diagnostic) = policy.record_for_event(diagnostic) else { return; };
    let detail = format!("code={} operation={:?} severity={:?} mode={:?} action={:?} task={} context={:?} evidence={} detail={}",
        diagnostic.code, diagnostic.operation, diagnostic.severity, diagnostic.mode, diagnostic.action,
        task, diagnostic.context, diagnostic.evidence, diagnostic.detail);
    events.push(crate::LogicEvent { frame, kind: "compatibility-decision".into(), detail });
}

impl crate::LoggingHost<'_> {
    pub(crate) fn skip_optional_operation(&mut self, operation: OptionalOperation, detail: String) -> cs2_script::Result<()> {
        self.skip_optional_operation_with_context(operation, CompatibilityContext::default(), detail)
    }

    pub(crate) fn skip_optional_operation_with_context(&mut self, operation: OptionalOperation,
        context: CompatibilityContext, detail: String) -> cs2_script::Result<()> {
        let mut diagnostic = self.data_services.compatibility_policy.mode.optional_failure(operation, detail);
        diagnostic.context = context;
        let rejected = diagnostic.action == CompatibilityAction::Reject;
        record_diagnostic(&mut self.data_services.compatibility_policy, self.observation.events,
            self.observation.frame, self.execution.current_task_id, diagnostic);
        if rejected { return Err(crate::native_state_error("strict compatibility policy rejected an optional operation; see structured diagnostic")); }
        Ok(())
    }

    pub(crate) fn required_compatibility_error(&mut self, operation: RequiredOperation,
        context: CompatibilityContext, detail: String) -> cs2_script::ScriptError {
        let diagnostic = self.data_services.compatibility_policy.mode.required_failure(operation, context, detail);
        let error = crate::native_state_error_owned(format!("{}: {}", diagnostic.code, diagnostic.detail));
        record_diagnostic(&mut self.data_services.compatibility_policy, self.observation.events,
            self.observation.frame, self.execution.current_task_id, diagnostic);
        error
    }

    pub(crate) fn annotate_compatibility_failure(&mut self, error: anyhow::Error) -> anyhow::Error {
        if let Some(failure) = error.downcast_ref::<cs2_runtime::compatibility_policy::RequiredCompatibilityFailure>() {
            let mut diagnostic = failure.0.clone();
            diagnostic.mode = self.data_services.compatibility_policy.mode;
            record_diagnostic(&mut self.data_services.compatibility_policy, self.observation.events,
                self.observation.frame, self.execution.current_task_id, diagnostic);
        }
        error
    }
}

impl crate::HeadlessPlayer {
    pub fn set_compatibility_mode(&mut self, mode: CompatibilityMode) {
        self.data_services.compatibility_policy.mode = mode;
    }

    pub fn compatibility_mode(&self) -> CompatibilityMode {
        self.data_services.compatibility_policy.mode
    }

    pub fn compatibility_diagnostics(&self) -> &[CompatibilityDiagnostic] {
        self.data_services.compatibility_policy.diagnostics()
    }

    pub fn compatibility_diagnostics_dropped(&self) -> u64 {
        self.data_services.compatibility_policy.dropped()
    }

    pub fn compatibility_occurrences(&self) -> &std::collections::BTreeMap<
        cs2_runtime::compatibility_policy::CompatibilityOperation, u64> {
        self.data_services.compatibility_policy.occurrences()
    }
}
