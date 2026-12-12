//! Static compatibility evidence. This scanner never runs a VM, a FES block,
//! an executable, a native callback or a platform operation.
use super::{KcsProgramAudit, NativeCallSite, ScriptAudit};
use cs2_runtime::engine_profile::{CapabilityResolver, DeclaredQuirks, EngineProfile, NativeCallObservations, SoundRegistryAbi, StateTreeReceiver};
use cs2_runtime::native_table::OrdinaryNativeTable;
use cs2_runtime::{FesRuntimeAdapter, GameScan};
use cs2_script::{FesEvent, FesProgram};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize)]
pub struct CompatibilityAudit {
    pub schema_version: &'static str,
    pub profile: EngineProfile,
    pub primary_pe_sha256: Option<String>,
    pub startup_entry: Option<String>,
    pub ordinary_table_recovered: bool,
    pub startup_companion_recovered: bool,
    pub script_evidence_authorizes_execution: bool,
    pub coverage: &'static str,
    pub calls_by_candidate_table: BTreeMap<String, NativeCallObservations>,
    pub image_import_bindings: Vec<serde_json::Value>,
    pub risks: Vec<CompatibilityRisk>,
    pub risk_count_before_limit: usize,
    pub risk_limit: usize,
    pub particle_plugins: ParticlePluginSummary,
    pub quirk_review_draft: serde_json::Value,
}

#[derive(Debug,Serialize)]
pub struct ParticlePluginEvidence {
    pub resource:String,
    pub sha256:String,
    pub sdk_version:Option<u32>,
    pub status:&'static str,
    pub callback_model_verified:bool,
    pub execution_authorized:bool,
}
#[derive(Debug,Default,Serialize)]
pub struct ParticlePluginSummary {
    pub scanned:u64,
    pub known_models:u64,
    pub unknown_models:u64,
    pub rejected_sdk:u64,
    pub malformed:u64,
    pub unknown_model_ratio:Option<f64>,
}
pub(super) fn audit_particle_plugin(bytes:&[u8],name:&str,audit:&mut ScriptAudit) {
    let evidence=cs2_player_core::HeadlessPlayer::particle_plugin_model_evidence(bytes);
    let (version,known,status)=match evidence {
        Some((version,known)) if matches!(version,0x20000..=0x20002)=>
            (Some(version),known,if known {"known_callback_model"} else {"unknown_callback_model"}),
        Some((version,known))=>(Some(version),known,"rejected_sdk_version"),
        None=>(None,false,"malformed_pe_or_exports"),
    };
    audit.particle_plugins.push(ParticlePluginEvidence { resource:name.into(),sha256:cs2_script::sha256(bytes),
        sdk_version:version,status,callback_model_verified:known,execution_authorized:false });
}

#[derive(Debug, Serialize)]
pub struct CompatibilityRisk {
    pub code: &'static str,
    pub level: &'static str,
    pub candidate_table: &'static str,
    pub resource: String,
    pub offset: usize,
    pub native_index: Option<u32>,
    pub argument_bytes: Option<u32>,
    pub detail: String,
    pub evidence: &'static str,
}

#[derive(Debug, Serialize)]
pub struct FesObjectEvidence {
    pub resource: String,
    pub offset: usize,
    pub kind: String,
    pub name: String,
    pub requested_banks: i32,
    pub runtime_declaration_accepted: bool,
    pub platform_construction_verified: bool,
    pub diagnostic: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct FesCommandEvidence {
    pub occurrences: u64,
    pub first_resource: String,
    pub first_offset: usize,
    pub static_name: bool,
    pub host_semantics_verified: bool,
}

pub(super) fn audit_capabilities(scan: &GameScan, scripts: &ScriptAudit) -> CompatibilityAudit {
    let startup_entry = startup_entry(&scan.resources);
    let ordinary = OrdinaryNativeTable::from_game_scan(scan, startup_entry.as_deref());
    let companion = if ordinary.is_none() {
        startup_entry.as_deref().and_then(|entry| OrdinaryNativeTable::startup_companion_natives(scan, entry))
    } else { None };
    let digest = scan.engine.primary_executable.as_ref().map(|binary| binary.sha256.clone());
    let exact = digest.as_deref().and_then(|value| cs2_runtime::native_profile::profile_for_pe_sha256(value, None));
    let declared=load_declared(scan);
    let resolver = CapabilityResolver::new(ordinary.as_ref(), companion.as_ref(), exact)
        .with_fingerprint_variant(Some(&scan.engine.variant))
        .with_declared_quirks(declared.as_ref().ok().and_then(Option::as_ref));
    let mut calls_by_candidate_table = BTreeMap::<String, NativeCallObservations>::new();
    let mut image_import_bindings = Vec::new();
    let mut risks = Vec::new();
    if let Err(error)=&declared {
        risks.push(CompatibilityRisk { code:"declared_compatibility_rejected",level:"evidence-conflict",
            candidate_table:"ordinary",resource:DeclaredQuirks::FILE_NAME.into(),offset:0,native_index:None,
            argument_bytes:None,detail:error.clone(),evidence:"same bounded schema and exact PE/full-sscript identity validation as the runtime" });
    }
    // Keep distinct candidate tables separate, including call-width conflicts.
    // Resource mounts are evidence hints, not proof of runtime registration.
    let mut reviewed = BTreeSet::new();
    for program in scripts.kcs_programs.iter().filter(|program| program.runtime_scope) {
        for call in &program.native_calls {
            if let (Some(index), Some(width)) = (call.index, call.argument_bytes) {
                calls_by_candidate_table.entry(program.host_table_hint.into()).or_default()
                    .observe(index, width as usize);
            }
            if image_import_bound(program.host_table_hint, call, resolver) {
                if image_import_bindings.len() < 128 {
                    image_import_bindings.push(image_import_site(&program.resource, call));
                }
                continue;
            }
            let key = (program.host_table_hint, call.index, call.argument_bytes);
            if !reviewed.insert(key) { continue; }
            if let Some(risk) = native_risk(program, call, resolver) { risks.push(risk); }
        }
    }
    for (table, calls) in &calls_by_candidate_table {
        for (&index, widths) in calls.slots().iter().filter(|(_, widths)| widths.len() > 1) {
            risks.push(CompatibilityRisk { code: "native_argument_width_conflict", level: "evidence-conflict",
                candidate_table: table_name(table), resource: String::new(), offset: 0,
                native_index: Some(index), argument_bytes: None,
                detail: format!("observed argument widths: {:?}; widths do not select an ABI", widths.keys().collect::<Vec<_>>()),
                evidence: "L2 immediate call operands grouped within the same candidate host table" });
        }
    }
    for object in &scripts.fes_objects {
        if !object.runtime_declaration_accepted {
            risks.push(CompatibilityRisk { code: "fes_object_declaration_requires_recovery", level: "recovery-required",
                candidate_table: "fes", resource: object.resource.clone(), offset: object.offset,
                native_index: None, argument_bytes: None,
                detail: object.diagnostic.clone().unwrap_or_else(|| format!("unrecognized kind {}", object.kind)),
                evidence: "pure-data FesRuntimeAdapter declaration validation; no host constructor invoked" });
        }
    }
    for (name, command) in &scripts.fes_commands {
        risks.push(CompatibilityRisk { code: if command.static_name { "fes_command_semantics_not_audited" } else { "fes_command_name_is_dynamic" },
            level: "review-required", candidate_table: "fes", resource: command.first_resource.clone(), offset: command.first_offset,
            native_index: None, argument_bytes: None,
            detail: format!("command {name:?}, {} static occurrences; dispatch contract is not established by its name", command.occurrences),
            evidence: "static FES source/macro expansion with no runtime string values or block execution" });
    }
    let mut particle_plugins=ParticlePluginSummary::default();
    for plugin in &scripts.particle_plugins {
        particle_plugins.scanned+=1;
        match plugin.status {
            "known_callback_model"=>particle_plugins.known_models+=1,
            "unknown_callback_model"=>particle_plugins.unknown_models+=1,
            "rejected_sdk_version"=>particle_plugins.rejected_sdk+=1,
            _=>particle_plugins.malformed+=1,
        }
        if plugin.status!="known_callback_model" {
            risks.push(CompatibilityRisk { code:"ppi_callback_contract_requires_review",level:"recovery-required",
                candidate_table:"particle",resource:plugin.resource.clone(),offset:0,native_index:None,
                argument_bytes:None,detail:format!("{}: SDK={:?}, full digest={}; parameter widths do not select an effect model",
                    plugin.status,plugin.sdk_version,plugin.sha256),evidence:"same structural callback/model recognition as the runtime; no PE code or particle callback executed" });
        }
    }
    let parsed_sdk2=particle_plugins.known_models+particle_plugins.unknown_models;
    particle_plugins.unknown_model_ratio=(parsed_sdk2!=0).then(||particle_plugins.unknown_models as f64/parsed_sdk2 as f64);
    let risk_count_before_limit = risks.len();
    let quirk_review_draft=serde_json::json!({
        "schema":"cs2-quirk-review-draft/v1", "status":"review_required",
        "execution_authorized":false,"exact_pe_sha256":digest,
        "full_sscript_sha256":scan.resources.read("sscript.kcs").ok().map(|bytes|cs2_script::sha256(&bytes)),
        "candidate_feature_slots":risks.iter().filter(|risk|risk.code=="ordinary_feature_body_requires_recovery")
            .filter_map(|risk|risk.native_index).collect::<BTreeSet<_>>(),
        "particle_resources":scripts.particle_plugins.iter().filter(|plugin|plugin.status!="known_callback_model")
            .map(|plugin|&plugin.resource).collect::<Vec<_>>(),
        "required_evidence":["complete registered native or receiver body and return contract",
            "exact PE and/or full script identity plus review source citation",
            "FES result/input/lifetime/control-flow effects before classifying a decoration"],
        "manifest_boundary":"review draft only; not an executable cs2-compatibility.json; observed widths and generation labels never grant capabilities"
    });
    const LIMIT: usize = 2048;
    risks.truncate(LIMIT);
    CompatibilityAudit { schema_version: "1.1.0", profile: resolver.resolve(), primary_pe_sha256: digest,
        startup_entry, ordinary_table_recovered: ordinary.is_some(), startup_companion_recovered: companion.is_some(),
        script_evidence_authorizes_execution: false,
        coverage: "static ordinary constants/state-tree/sound ABI and identity-bound manifest; all PPI callback models use the runtime recognizer; particle/motion KCS registration remains separate; FES declaration validation is not platform-construction or command-semantic coverage; no dynamic execution inferred",
        calls_by_candidate_table, image_import_bindings, risks, risk_count_before_limit, risk_limit: LIMIT,particle_plugins,quirk_review_draft }
}

pub(super) fn image_import_bound(table: &str, call: &NativeCallSite, resolver: CapabilityResolver<'_>) -> bool {
    table == "ordinary" && matches!(call.index, Some(1007 | 1008))
        && call.argument_bytes == Some(4) && resolver.has_image_import()
}

pub(super) fn image_import_site(resource: &str, call: &NativeCallSite) -> serde_json::Value {
    serde_json::json!({
        "resource": resource, "candidate_table": "ordinary", "offset": call.instruction_offset,
        "native_index": call.index, "argument_bytes": call.argument_bytes, "code": "img_import_bound",
        "evidence": "registered 1007/1008 wrapper pair, kind 60 commands 577/578, one task DWORD",
        "reachability_verified": false, "host_interaction_verified": false,
    })
}

fn load_declared(scan:&GameScan)->Result<Option<DeclaredQuirks>,String> {
    use std::io::Read;
    let file=match std::fs::File::open(scan.root.join(DeclaredQuirks::FILE_NAME)) {
        Ok(file)=>file,Err(error) if error.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        Err(error)=>return Err(format!("open compatibility data: {error}")),
    };
    let mut bytes=Vec::new();file.take(DeclaredQuirks::MAX_BYTES as u64+1).read_to_end(&mut bytes)
        .map_err(|error|format!("read compatibility data: {error}"))?;
    let script=scan.resources.read("sscript.kcs").ok().map(|bytes|cs2_script::sha256(&bytes));
    DeclaredQuirks::from_json(&bytes,scan.engine.primary_executable.as_ref().map(|pe|pe.sha256.as_str()),script.as_deref()).map(Some)
}

fn table_name(name: &str) -> &'static str {
    match name { "ordinary" => "ordinary", "particle" => "particle", "motion" => "motion", _ => "unknown" }
}

fn native_risk(program: &KcsProgramAudit, call: &NativeCallSite, resolver: CapabilityResolver<'_>) -> Option<CompatibilityRisk> {
    let (code, level, detail, evidence) = if let Some(index) = call.index {
        if program.host_table_hint != "ordinary" {
            ("native_table_binding_not_verified", "review-required",
                format!("slot {index} belongs to candidate {:?} scope; ordinary native meanings are not applied", program.host_table_hint),
                "resource mount/path category only; motion/particle/unknown native registration is independent")
        } else if call.argument_bytes.is_none() {
            ("native_argument_width_is_dynamic", "review-required", format!("ordinary slot {index} argument width is computed at runtime"),
                "KCS 0x2b argument-width operand is not an immediate DWORD")
        } else if resolver.feature_constant(index).is_some() {
            return None;
        } else if matches!(index, 1007 | 1008) {
            ("img_import", "recovery-required", format!("ordinary slot {index} lacks a matching image import ABI"),
                "requires both registered kind-60 wrappers and one task DWORD")
        } else if matches!(index, 688 | 689) {
            match resolver.state_tree() {
                Some(spec) if spec.value.receiver == StateTreeReceiver::RemovedModelKind42 => (
                    "state_tree_model_removed", "optional-unavailable",
                    format!("registered factory42 constructs CtrlSlider; commands {:?} preserve output; Tolerant returns failure=0 without a CSS write", spec.value.commands),
                    "registered factory constructor/vtable and full default receiver leaf; no kcTask3DView receiver"),
                Some(spec) if spec.value.receiver != StateTreeReceiver::UnsupportedReceiver => return None,
                Some(spec) => ("state_tree_receiver_requires_recovery", "recovery-required",
                    format!("wrapper commands {:?} recovered from {:?}; modern target state ABI is not implemented", spec.value.commands, spec.source),
                    "registered wrapper command packets prove dispatch numbering only"),
                None => ("state_tree_wrapper_not_recovered", "recovery-required", "688/689 have no recovered wrapper".into(),
                    "no verified ordinary/companion state-tree wrapper evidence"),
            }
        } else if index == 692 && resolver.sound_registry_abi().value == SoundRegistryAbi::Unavailable {
            ("sound_scheme_registration_unavailable", "optional-unavailable",
                "type46 file export may finish; sound registration/activation remain false without a recovered ABI".into(),
                "no reviewed Windows sound registry A/W and byte-count ABI")
        } else if OrdinaryNativeTable::is_feature_slot(index) {
            ("ordinary_feature_body_requires_recovery", "recovery-required",
                format!("ordinary slot {index} has no verified complete constant body in active evidence"),
                "CapabilityResolver rejected unreviewed/nonconstant body; no generation or width fallback")
        } else {
            ("ordinary_native_outside_profile_coverage", "review-required",
                format!("ordinary slot {index} is outside this audit's reviewed capability subset; no support or failure inferred"),
                "static slot/width observation alone does not establish a native contract")
        }
    } else {
        ("native_index_is_dynamic", "review-required", "native index is computed at runtime; no numeric slot inferred".into(),
            "KCS 0x2b index operand is not an immediate DWORD")
    };
    Some(CompatibilityRisk { code, level, candidate_table: program.host_table_hint,
        resource: program.resource.clone(), offset: call.instruction_offset, native_index: call.index,
        argument_bytes: call.argument_bytes, detail, evidence })
}

pub(super) fn audit_fes_program(program: &FesProgram, name: &str, audit: &mut ScriptAudit) {
    match program.initialization_plan() {
        Ok(plan) => {
            let mut adapter = FesRuntimeAdapter::new();
            for definition in plan.definitions {
                let result = adapter.dispatch(FesEvent::CreateObject(definition.clone()));
                audit.fes_objects.push(FesObjectEvidence { resource: name.into(), offset: definition.offset,
                    kind: String::from_utf8_lossy(&definition.kind).into_owned(), name: String::from_utf8_lossy(&definition.name).into_owned(),
                    requested_banks: definition.banks, runtime_declaration_accepted: result.is_ok(), platform_construction_verified: false,
                    diagnostic: result.err().map(|error| error.to_string()) });
            }
        }
        Err(error) => audit.fes_objects.push(FesObjectEvidence { resource: name.into(), offset: 0,
            kind: "<invalid-initialization-plan>".into(), name: String::new(), requested_banks: 0,
            runtime_declaration_accepted: false, platform_construction_verified: false, diagnostic: Some(error.to_string()) }),
    }
    let empty_strings = BTreeMap::new();
    for line in program.blocks.iter().flat_map(|block| &block.lines) {
        let expanded_macro = program.expand_macros(&line.bytes).ok();
        let dynamic_head = expanded_macro.as_deref().and_then(|bytes|
            bytes.trim_ascii_start().split(u8::is_ascii_whitespace).next())
            .is_some_and(|head| head.windows(4).any(|bytes| bytes.eq_ignore_ascii_case(b"$str")));
        let parameters = program.command_parameters(&line.bytes, &empty_strings);
        let head = if dynamic_head { "<dynamic-command>".into() } else { parameters.as_ref().ok().and_then(|values| values.first())
            .map(|value| String::from_utf8_lossy(value).to_ascii_lowercase())
            .unwrap_or_else(|| "<unresolved-command>".into()) };
        let static_name = !dynamic_head && !head.contains('$') && parameters.is_ok();
        let entry = audit.fes_commands.entry(head).or_insert(FesCommandEvidence { occurrences: 0,
            first_resource: name.into(), first_offset: line.offset, static_name, host_semantics_verified: false });
        entry.occurrences += 1;
        entry.static_name &= static_name;
    }
}

pub(super) fn startup_entry(resources: &cs2_runtime::ResourceIndex) -> Option<String> {
    for name in ["config/startup.xml", "startup.xml", "system/config/startup.xml", "system/startup.xml"] {
        let Ok(bytes) = resources.read(name) else { continue; };
        let Ok(config) = cs2_formats::ConfigXml::parse_runtime(&bytes) else { continue; };
        if let Some(start) = config.text(&[b"document", b"SCRIPT", b"start"]) {
            let start = String::from_utf8_lossy(start).replace('\\', "/");
            if !start.is_empty() { return Some(start); }
        }
    }
    ["main.kcs", "system/main.kcs", "start.kcs", "system/start.kcs"]
        .into_iter().find(|name| resources.find(name).is_some()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_fes_unknown_objects_and_commands_are_evidence_not_execution_permission() {
        let program = FesProgram::from_text(b"#DEFINE\nIMAGE image\nUNKNOWN_KIND unknown\n#START\nunknown_command image\n$str1 image\n").unwrap();
        let mut scripts = ScriptAudit::default();
        audit_fes_program(&program, "synthetic.fes", &mut scripts);
        assert_eq!(scripts.fes_objects.len(), 2);
        assert!(scripts.fes_objects[0].runtime_declaration_accepted);
        assert!(!scripts.fes_objects[1].runtime_declaration_accepted);
        assert!(scripts.fes_objects.iter().all(|object| !object.platform_construction_verified));
        assert!(!scripts.fes_commands["unknown_command"].host_semantics_verified);
        assert!(!scripts.fes_commands["<dynamic-command>"].static_name);
    }

    #[test]
    fn same_native_number_in_particle_and_motion_scopes_is_not_an_ordinary_feature() {
        let call = NativeCallSite { instruction_offset: 7, index: Some(925), argument_bytes: Some(4),
            index_flags: 3, index_payload: 925, argument_flags: 3, argument_payload: 4 };
        let resolver = CapabilityResolver::new(None, None, Some(&cs2_runtime::native_profile::known_profiles()[0]));
        for scope in ["motion", "particle", "unknown"] {
            let program = KcsProgramAudit { resource: format!("{scope}/synthetic.kcs"), runtime_scope: true,
                program_version_raw: 0, program_version: "0.0".into(), host_table_hint: scope,
                host_table_evidence: "synthetic mount hint", instruction_count: 1, native_calls: Vec::new() };
            let risk = native_risk(&program, &call, resolver).unwrap();
            assert_eq!(risk.code, "native_table_binding_not_verified");
            assert_eq!(risk.candidate_table, scope);
        }
    }
}
