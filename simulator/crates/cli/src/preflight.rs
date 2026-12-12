//! Offline KCS call sites. Host tables are inferred from resource paths.
use super::*;
use serde_json::{Value, json};
use cs2_runtime::{engine_profile::CapabilityResolver, native_table::StartupBindings, resource_router::GameLanguage};

pub fn run(path: &Path) -> Result<Value> {
    let scan = GameRoot::open(path)?.scan_for_playback(GameLanguage::Automatic)?;
    let resources = &scan.resources;
    let entry = compatibility::startup_entry(resources);
    let bindings = StartupBindings::resolve_startup(&scan, entry.as_deref());
    let exact = scan.engine.primary_executable.as_ref()
        .and_then(|pe| cs2_runtime::native_profile::profile_for_pe_sha256(&pe.sha256, None));
    let resolver = CapabilityResolver::new(bindings.ordinary.as_ref(), bindings.companion.as_ref(), exact);
    let mut findings = Vec::new();
    let mut bindings_found = Vec::new();
    let mut reviews = Vec::new();
    let mut errors = Vec::new();
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut parsed = 0usize;
    let mut failed = 0usize;
    let mut inspect = |name: String, bytes: Result<Vec<u8>>| {
        let mut audit = ScriptAudit::default();
        let mut diagnostics = Vec::new();
        match bytes {
            Ok(data) => audit_script(&data, "kcs", &name, &mut audit, &mut diagnostics),
            Err(error) => diagnostics.push(AuditDiagnostic { resource: name, message: error.to_string() }),
        }
        let Some(program) = audit.kcs_programs.pop() else {
            failed += 1;
            if errors.len() < 64 { errors.extend(diagnostics); }
            return;
        };
        parsed += 1;
        if !program.runtime_scope { return; }
        for call in program.native_calls {
            let ordinary = program.host_table_hint == "ordinary";
            if compatibility::image_import_bound(program.host_table_hint, &call, resolver) {
                *counts.entry("img_import_bound").or_default() += 1;
                if bindings_found.len() < 128 {
                    bindings_found.push(compatibility::image_import_site(&program.resource, &call));
                }
                continue;
            }
            let (code, evidence, high) = match call.index {
                None => ("dynamic_index", "0x2b non-immediate index", false),
                Some(_) if !ordinary => ("other_domain", program.host_table_evidence, false),
                Some(index) if resolver.feature_constant(index).is_some() => continue,
                Some(7) => ("explicit_unimplemented", "script_host.rs slot 7 returns UnimplementedNativeCall", true),
                Some(1007 | 1008) if call.argument_bytes.is_none() => ("dynamic_width", "ImgImport width is computed at runtime", false),
                Some(1007 | 1008) => ("img_import", "ImgImport requires registered kind-60 wrappers and one task DWORD", true),
                Some(1086..) => ("outside_reviewed_range", "NativeReceivers::for_index classifies beyond 1080; explicit dispatch through 1085. Verify registration", false),
                Some(_) if call.argument_bytes.is_none() => ("dynamic_width", "0x2b non-immediate argument width", false),
                _ => continue,
            };
            *counts.entry(code).or_default() += 1;
            let output = if high { &mut findings } else { &mut reviews };
            if output.len() < 128 {
                output.push(json!({"resource":program.resource,"candidate_table":program.host_table_hint,
                    "offset":call.instruction_offset,"native_index":call.index,"argument_bytes":call.argument_bytes,
                    "code":code,"evidence":evidence,"reachability_verified":false}));
            }
        }
    };
    for file in resources.files() {
        let path = &file.relative_path;
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("kcs")) || excluded_path(path) { continue; }
        let name = path.to_string_lossy().into_owned();
        let full = resources.root().join(path);
        let bytes = resources.candidates(&name).iter().find(|candidate|
            matches!(&candidate.location, ResourceLocation::File { path } if path == &full))
            .context("missing loose candidate").and_then(|c| Ok(resources.read_candidate(c)?));
        inspect(name, bytes);
    }
    let mut unavailable = 0usize;
    for (i, archive) in resources.archives().iter().enumerate() {
        if excluded_path(&archive.path) { continue; }
        if !matches!(archive.status, ArchiveStatus::Indexed) {
            unavailable += 1;
            continue;
        }
        for (j, member) in archive.entries.iter().enumerate() {
            if extension_bytes(&member.raw_name).as_deref() != Some("kcs") || excluded_resource_name(&member.raw_name) { continue; }
            inspect(format!("{}::{}", archive.path.display(), String::from_utf8_lossy(&member.raw_name)),
                resources.read_archive_entry_at(i, j).map_err(Into::into));
        }
    }
    Ok(json!({"kind":"preflight","scope":"static KCS candidates; reachability and host interaction unverified",
        "scripts_executed":false,"parsed":parsed,"failed":failed,"unavailable_archives":unavailable,
        "counts":counts,"high_risk":findings,"review_only":reviews,"image_import_bindings":bindings_found,"errors":errors,
        "limits":{"per_risk_list":128,"errors":64}}))
}
