//! Script/native dispatch using explicit service borrows.
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use super::*;

#[derive(Clone, Copy)]
enum NativeReceiver {
    ImageManager,
    Task,
    ObjectGraph,
    HgWindow,
    Message,
    Language,
    Data,
    Fallback,
}

#[derive(Clone, Copy)]
struct NativeReceivers {
    conditional: u8,
    receiver: NativeReceiver,
}

impl NativeReceivers {
    const JAVASCRIPT: u8 = 1;
    const EMOTE: u8 = 1 << 1;
    const EFFEKSEER: u8 = 1 << 2;
    const RENDER: u8 = 1 << 3;
    const CANVAS: u8 = 1 << 4;
    const EXPORT: u8 = 1 << 5;
    const ACHIEVEMENT: u8 = 1 << 6;

    fn for_index(index: u32) -> Self {
        static TABLE: std::sync::OnceLock<[NativeReceivers; 1080]> = std::sync::OnceLock::new();
        TABLE.get_or_init(|| std::array::from_fn(|index| Self::classify(index as u32)))
            .get(index as usize).copied().unwrap_or_else(|| Self::classify(index))
    }

    fn classify(index: u32) -> Self {
        let mut conditional = 0;
        for (flag, supports) in [
            (Self::JAVASCRIPT, javascript_native::JavaScriptStore::supports as fn(u32) -> bool),
            (Self::EMOTE, emote_native::EmoteNativeServices::recognizes),
            (Self::EFFEKSEER, effekseer_native::supports),
            (Self::RENDER, native_tasks::RenderTaskStore::supports),
            (Self::CANVAS, canvas_native::CanvasNativeState::supports),
            (Self::EXPORT, native_tasks::ExportTaskStore::supports),
            (Self::ACHIEVEMENT, achievement_native::AchievementState::supports),
        ] {
            if supports(index) { conditional |= flag; }
        }
        let receiver = match index {
            430 | 460 | 681 | 682 => NativeReceiver::ImageManager,
            index if native_tasks::NativeTaskStore::supports(index) => NativeReceiver::Task,
            index if native_tasks::ObjectGraphReceiver::supports(index) => NativeReceiver::ObjectGraph,
            index if native_tasks::HgWindowNative::supports(index) => NativeReceiver::HgWindow,
            index if message_native::MessageNativeServices::supports(index) => NativeReceiver::Message,
            index if language_native::LanguageNativeServices::supports(index) => NativeReceiver::Language,
            index if data_services::DataServices::supports(index) => NativeReceiver::Data,
            _ => NativeReceiver::Fallback,
        };
        Self { conditional, receiver }
    }

    fn supports(self, flag: u8) -> bool { self.conditional & flag != 0 }
}

impl Host for LoggingHost<'_> {
    fn should_yield(&self) -> bool { host_work_budget::should_yield() }

    fn renew_instruction_budget(&self, budget: usize) -> bool {
        host_work_budget::renew_instruction_budget(budget)
    }

    fn call(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let mut detail_timer = perf_detail::SlowTask::kcs_native(self.execution.current_task_id,
            || self.scene.scene_nodes.get(&self.execution.current_task_id).map_or(-1, |node| node.kind as i32),
            index, vm.instruction_pointer);
        if self.observation.capture_script_evidence {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut detail = format!("index={index} arguments={} bytes [", arguments.len());
            detail.reserve(arguments.len() * 2 + 1);
            for &byte in arguments {
                detail.push(char::from(HEX[usize::from(byte >> 4)]));
                detail.push(char::from(HEX[usize::from(byte & 15)]));
            }
            detail.push(']');
            self.observation.events.push(LogicEvent {
                frame: self.observation.frame,
                kind: "native-call".to_string(),
                detail,
            });
        }
        // Keep native event construction visible as a separate profiling cost.
        detail_timer.native_log_finished();
        let next_pc = vm.instruction_pointer;
        let radio_gate = match (index, next_pc) {
            (21, 0x44be9) => Some("plane_token"),
            (213, 0x44c68) => Some("plane_index"),
            (311, 0x44ce4) => Some("plane_motion_state"),
            (514, 0x44d28) => Some("plane_motion_kind"),
            (19, 0x468b9) => Some("stop_case"),
            _ => None,
        }.filter(|_| self.data_services.story_trace
            && ReviewedEngine::Radio.matches(self.css_task_sha())
            && vm.program_code_sha256() == Some("3024880f72c31051d071f6cfb6c1b4125086de3b355691a903293e4dfb826fa6")
            && self.storage.cst_contexts.values().any(|context| context.story.is_scene("00_001")));
        let result = self.dispatch_kcs_native(index, arguments, vm);
        if let Some(gate) = radio_gate {
            let first_word = arguments.get(..4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
            self.observation.events.push(LogicEvent {
                frame: self.observation.frame,
                kind: "radio-plane-command-gate".into(),
                detail: format!("task={} gate={gate} native={index} next_pc={next_pc:#x} result={result:?} first_word={first_word:?}",
                    self.execution.current_task_id),
            });
        }
        result
    }
}

impl LoggingHost<'_> {
    pub(super) fn dispatch_kcs_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        if self.observation.capture_script_evidence {
            self.data_services.observe_native_call(index, arguments.len());
        }
        let word = |offset: usize| -> Option<u32> {
            arguments
                .get(offset..offset + 4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        };
        let feature_constant = self.data_services.capability_resolver().feature_constant(index)
            .map(|spec| spec.value);
        let receivers = NativeReceivers::for_index(index);
        if let Some(code) = self.data_services.ordinary_native_table.as_ref()
            .and_then(|table| table.immediate_task_message(index))
        {
            return self.immediate_task_message_native(code, arguments);
        }
        if let Some(code) = self.data_services.ordinary_native_table.as_ref()
            .and_then(|table| table.model_transform_set_message(index))
        {
            return self.particle_canvas_model_transform_set_native(code, arguments, vm);
        }
        if index == 670 && self.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.has_camera_relative_position())
        {
            return self.particle_canvas_camera_position_native(arguments, vm);
        }
        if index == 661 && self.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.has_camera_direction_query())
        {
            return self.particle_canvas_camera_direction_native(arguments, vm);
        }
        if index == 660 && self.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.has_model_position_query())
        {
            return self.particle_canvas_model_position_native(arguments, vm);
        }
        if let Some(code) = self.data_services.ordinary_native_table.as_ref()
            .and_then(|table| table.model_local_transform_query_message(index))
        {
            return self.particle_canvas_model_local_transform_native(code, arguments, vm);
        }
        if let Some(code) = self.data_services.ordinary_native_table.as_ref()
            .and_then(|table| table.model_visibility_message(index))
        {
            return self.particle_canvas_model_path_native(code, arguments, vm);
        }
        if index == 687 && self.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.has_model_clear_overrides())
        {
            return self.particle_canvas_model_path_native(373, arguments, vm);
        }
        if index == 686 && self.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.has_model_freeze_transform())
        {
            let code = 371 + u32::from(read_u32(arguments, 8)? != 0);
            return self.particle_canvas_model_path_native(code, arguments, vm);
        }
        if self.data_services.particle_external.legacy_kc_view() && matches!(index, 543 | 547 | 578 | 579 | 580 | 652) {
            return self.particle_canvas_native(index, arguments, vm);
        }
        if self.data_services.particle_external.legacy_kc_view() && matches!(index, 552 | 554 | 555) {
            return self.particle_canvas_motion_native(index, arguments, vm);
        }
        if let Some(code) = self.data_services.ordinary_native_table.as_ref()
            .and_then(|table| table.model_motion_message(index))
        {
            return self.particle_canvas_motion_message_native(code, arguments, vm);
        }
        if receivers.supports(NativeReceivers::JAVASCRIPT) && arguments.len() >= 4 {
            let requested = read_u32(arguments, 0)?;
            let target = if requested == 0 && matches!(index, 976 | 1006) {
                self.execution.task_parents.get(&self.execution.current_task_id).copied().unwrap_or(0)
            } else { requested };
            if self.data_services.tasks.message_task_state(target)
                .is_some_and(|(kind, _, _)| kind == 55)
                && feature_constant.is_none()
            {
                return self.javascript_native(index, arguments, vm)
                    .map_err(|cause| self.task_error(target, cause));
            }
        }
        if receivers.supports(NativeReceivers::EMOTE)
            && self.data_services.emote.state.backend_ready()
        {
            return self.emote_native(index, arguments, vm);
        }
        if receivers.supports(NativeReceivers::EFFEKSEER)
            && effekseer_native::identified(self.data_services.ordinary_native_table.as_ref())
        {
            return self.effekseer_native(index, arguments, vm);
        }
        if let Some(result) = self.emote_geometry_native(index, arguments)? {
            return Ok(result);
        }
        if receivers.supports(NativeReceivers::RENDER) && feature_constant.is_none() {
            return self.render_tasks_native(index, arguments, vm);
        }
        if receivers.supports(NativeReceivers::CANVAS) && feature_constant.is_none() {
            return self.canvas_native(index, arguments, vm);
        }
        if receivers.supports(NativeReceivers::EXPORT) && arguments.len() >= 4
            && self.data_services.tasks.message_task_state(read_u32(arguments, 0)?)
                .is_some_and(|(kind, deletion, _)| matches!(kind, 45 | 46) && deletion == 0)
            && feature_constant.is_none()
        {
            return self.export_task_native(index, arguments, vm);
        }
        if index == 576 {
            return self.restore_css_task_native(arguments);
        }
        if let Some(result) = self.css_model_native(index, arguments, vm)? {
            return Ok(result);
        }
        if let Some(result) = self.css_owner_lifecycle_native(index, arguments)? {
            return Ok(result);
        }
        if receivers.supports(NativeReceivers::ACHIEVEMENT) && feature_constant.is_none() {
            return self.achievement_native(index, arguments, vm);
        }
        if matches!(index, 1018..=1023) && feature_constant.is_none() {
            return self.tweet_native(index, arguments, vm);
        }
        if let Some(result) = feature_constant {
            return Ok(result.native_return());
        }
        if index == 925 && arguments.is_empty() {
            const KANMI_SSCRIPT_SHA256: &str =
                cs2_runtime::engine_identity_quirks::KanmiParticleProducer::SSCRIPT;
            let verified = match self.data_services.kanmi_native925_verified {
                Some(verified) => verified,
                None => {
                    let verified = self.verified_kanmi_sound_loop_source()?
                        && self.data_services.compatibility_digests.category(self.resources, b"kcs", "sscript")
                            .ok().flatten().is_some_and(|digest| digest.as_ref() == KANMI_SSCRIPT_SHA256);
                    self.data_services.kanmi_native925_verified = Some(verified);
                    verified
                }
            };
            if verified && !self.data_services.emote.state.backend_ready() {
                return Ok(NativeReturn::Value(0));
            }
        }
        if cs2_runtime::native_table::OrdinaryNativeTable::is_feature_slot(index) {
            use cs2_runtime::compatibility_policy::{CompatibilityContext, RequiredOperation};
            let kind = self.data_services.tasks.records.get(&self.execution.current_task_id).map(|record| record.kind);
            let _ = self.required_compatibility_error(RequiredOperation::FeatureNative,
                CompatibilityContext { native_index: Some(index), argument_bytes: Some(arguments.len()),
                    task_kind: kind, ..Default::default() },
                format!("ordinary native{index} has no verified complete constant body or implemented receiver; call width cannot determine native status/result behavior"));
            return Err(cs2_script::ScriptError::UnimplementedNativeCall { index });
        }
        match receivers.receiver {
            NativeReceiver::ImageManager => return self.image_manager_native(index, arguments, vm),
            NativeReceiver::Task => return self.task_values_native(index, arguments),
            NativeReceiver::ObjectGraph => return self.portable_object_graph_native(index, arguments),
            NativeReceiver::HgWindow => return self.hg_window_native(arguments),
            NativeReceiver::Message => return self.call_message_native(index, arguments, vm),
            NativeReceiver::Language => return self.data_services.language.call(
                index, arguments, vm, self.execution.current_task_id),
            NativeReceiver::Data => return self.data_services.call(index, arguments, vm, self.resources,
                self.storage.css_handles, self.storage.integer_maps, self.storage.next_xml_handle,
                self.execution.text_encoding == ScriptTextEncoding::Utf8, self.execution.text_encoding),
            NativeReceiver::Fallback => {}
        }
        if let Some(result) = self.effekseer_rotation_native(index, arguments)? {
            return Ok(result);
        }
        if let Some(result) = self.effekseer_base_native(index, arguments)? {
            return Ok(result);
        }
        if let Some(result) = self.movie_plane_native(index, arguments, vm)? {
            return Ok(result);
        }
        if let Some(result) = self.particle_camera_native(index, arguments)? {
            return Ok(result);
        }
        if index == 116 && let Some(result) = self.image_wrapper_copy_native116(arguments)? {
            return Ok(result);
        }
        if let Some(result) = self.legacy_utate_native90(index, arguments)? {
            return Ok(result);
        }
        if let Some(result) = self.plane_native(index, arguments, vm)? {
            return Ok(result);
        }
        match index {
            741 | 852 | 999 | 1050 => self.settings_option_native(index),
            1077..=1079 => self.settings_control_native(index, arguments),
            29..=32 => self.file_native(index, arguments, vm),
            11 => self.calendar_native(arguments, vm),
            786 => self.weekday_native(arguments),
            10 | 1039 => self.clipboard_native(index, arguments, vm),
            441 => self.frame_capture_native(arguments, vm),
            1052 => self.dictionary_prefix_native(arguments, vm),
            651 => self.reset_task_property_native(arguments),
            739 => self.doubled_device_offset_native(arguments, vm),
            700 if self.data_services.ordinary_native_table.as_ref()
                .is_some_and(|table| table.has_legacy_display_rectangle()) =>
                self.display_rectangle_native(arguments, vm),
            787 => self.display_rectangle_native(arguments, vm),
            874 => self.pack_words_native(arguments),
            875 => self.unpack_words_native(arguments, vm),
            49 => self.find_string_native(arguments, vm),
            196 | 197 | 198 | 200 | 203 => self.transition_native(index, arguments, vm),
            111 | 112 | 114 | 117 => self.image_pixels_native(index, arguments, vm),
            1007 | 1008 => self.image_import_native(index, arguments),
            1009 => self.image_export_native1009(arguments, vm),
            257..=259 | 263 | 339 | 455 | 462 | 463 | 464 | 622..=625 | 657 | 663 | 732 | 862 | 879..=881 =>
                self.list_batch_native(index, arguments, vm),
            626 | 627 if self.data_services.ordinary_native_table.as_ref()
                .is_some_and(|table| table.has_legacy_list_affine(index)) =>
                self.list_contract_native(index, arguments),
            113 | 118 | 119 | 121 | 241 | 251 | 362..=364 | 369..=376 | 536..=538 | 558 | 641 | 1026 => {
                self.image_wrapper_native(index, arguments, vm)
            }
            367 => self.image_global_blit_native(arguments),
            468 | 564 => self.image_transform_native(index, arguments),
            869..=873 | 877 | 878 => self.database_native(index, arguments, vm),
            1055..=1061 => self.emocon_native(index, arguments, vm),
            447..=449 => self.fes_native(index, arguments, vm),
            647 => self.fes_pause_native(arguments),
            256 | 260 | 261 | 262 | 340..=342 | 534 => self.fes_list_native(index, arguments),
            0 | 2 | 3 => Ok(NativeReturn::Continue),
            457 | 628 | 845..=847 => self.window_control_native(index, arguments),
            549 => self.vm_context_native(vm),
            577 => self.top_clock_native(arguments),
            7 => Err(cs2_script::ScriptError::UnimplementedNativeCall { index }),
            4 => Ok(NativeReturn::Value(self.host_millis())),
            5 if arguments.is_empty() => Ok(NativeReturn::Value(
                self.execution.task_time.wrapping_sub(self.execution.task_origin),
            )),
            5 => Err(native_state_error("native 5 requires zero argument bytes")),
            9 if arguments.len() == 4 => {
                let notify = u32::from_le_bytes(arguments.try_into().unwrap()) == 0;
                self.data_services.host_quit_requested = true;
                self.observation.events.push(LogicEvent {
                    frame: self.observation.frame,
                    kind: "window-close-request".into(),
                    detail: format!("notify={notify}"),
                });
                Ok(NativeReturn::Continue)
            }
            9 => Err(native_state_error(
                "native 9 requires exactly 4 argument bytes",
            )),
            439 if self.data_services.ordinary_native_table.is_none()
                && self.data_services.startup_companion_natives.as_ref()
                    .is_some_and(|companion| companion.native439_continue)
                && arguments.len() == 8 && read_u32(arguments, 4)? <= 1 =>
                Ok(NativeReturn::Continue),
            // The packed Kanmi producer uses the reserved slot as a statement
            // with an owner ID and a Boolean. Bind only the verified producer.
            439 if ReviewedEngine::KanmiPacked.matches(self.data_services.particle_message_pe_sha256) && vm.program_code_sha256() == Some(
                "7a068090a8d37c7a446a74e98448458e3d6ed75d94bb1a00022eaeb07d7a3921",
            ) && arguments.len() == 8 && read_u32(arguments, 4)? <= 1 =>
                Ok(NativeReturn::Continue),
            429 | 439 | 543..=548 | 550..=556 | 559..=563 | 573 | 575
            | 578..=581 | 626 | 627 | 642..=644 | 652 | 660 | 661
            | 670..=673 | 686 | 687 => reserved_native::call(
                self.data_services.ordinary_native_table.as_ref(), index,
            ),
            141
            | 169
            | 170
            | 172
            | 173
            | 180
            | 182
            | 184
            | 185
            | 187..=191
            | 574
            | 656
            | 965
            | 966
            | 974..=976
            | 1006
            | 1025
            | 1047
            | 1048 => Ok(NativeReturn::Continue),
            65 => Ok(NativeReturn::YieldVoid),
            171
            | 174..=179
            | 181
            | 183
            | 186
            | 236
            | 432
            | 1027..=1030 => Ok(NativeReturn::Value(0)),
            33 if arguments.is_empty() => {
                Ok(NativeReturn::Value(self.execution.script_random.next_integer()))
            }
            34 if arguments.is_empty() => {
                Ok(NativeReturn::Value(self.execution.script_random.next_float_bits()))
            }
            6 if arguments.len() == 4 => Ok(NativeReturn::Value(word(0).unwrap())),
            6 => Err(native_state_error(
                "native 6 requires exactly 4 argument bytes",
            )),
            35 if arguments.len() == 12 => {
                let target = word(0).unwrap();
                let source = word(4).unwrap();
                let length = usize::try_from(word(8).unwrap()).unwrap_or(0);
                cs2_runtime::native_copy_memory(
                    vm, target, source, length, self.data_services.memory_copy_mode,
                )?;
                Ok(NativeReturn::Continue)
            }
            35 => Err(native_state_error(
                "native 35 requires exactly 12 argument bytes",
            )),
            1 | 1040 if arguments.len() >= 4 => {
                let source = vm.read_string(word(0).unwrap())?;
                let text = expand_kcs_format(vm, &source, 0)?;
                if self.data_services.story_trace {
                    let kind = match text.as_slice() {
                        b"[input]" => Some(0x02),
                        b"[page]" => Some(0x03),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        for context in self.storage.cst_contexts.values_mut() {
                            context.story.observe_page(self.observation.frame, kind);
                        }
                    }
                }
                if let Some(event) = self.observation.events.last_mut() {
                    event.detail.push_str(&format!(" debug={:?}", String::from_utf8_lossy(&text)));
                }
                Ok(NativeReturn::Continue)
            }
            8 if arguments.len() == 8 => {
                let [width, height] = self.scene.canvas.as_ref()
                    .map(|canvas| [canvas.width(), canvas.height()])
                    .unwrap_or([0, 0]);
                vm.write(word(0).unwrap(), &width.to_le_bytes())?;
                vm.write(word(4).unwrap(), &height.to_le_bytes())?;
                Ok(NativeReturn::Continue)
            }
            8 => Err(native_state_error(
                "native 8 requires exactly 8 argument bytes",
            )),
            13..=16 => self.cst_string_copy_native(index, arguments, vm),
            17 if arguments.len() == 4 => Ok(NativeReturn::Value(
                vm.read_string(word(0).unwrap())?.len() as u32,
            )),
            17 => Err(native_state_error(
                "native 17 requires exactly 4 argument bytes",
            )),
            18 if arguments.len() == 4 => {
                let source = vm.read_string(word(0).unwrap())?;
                Ok(NativeReturn::Value(
                    expand_kcs_format(vm, &source, 0)?.len() as u32,
                ))
            }
            18 => Err(native_state_error(
                "native 18 requires exactly 4 argument bytes",
            )),
            19..=24 => self.string_scalar_native(index, arguments, vm),
            25 | 46 => self.string_number_native(index, arguments, vm),
            26 if arguments.len() == 4 => {
                let source = expand_kcs_format(vm, &vm.read_string(word(0).unwrap())?, 0)?;
                Ok(NativeReturn::Value(parse_kcs_float_prefix(&source)))
            }
            26 => Err(native_state_error(
                "native 26 requires exactly 4 argument bytes",
            )),
            38 | 40 => self.string_token_native(index, arguments, vm),
            41..=45 => self.string_table_native(index, arguments, vm),
            47 | 48 if arguments.len() >= 4 => {
                let source = vm.read_string(word(0).unwrap())?;
                let source = if index == 48 {
                    expand_kcs_format(vm, &source, 0)?
                } else {
                    source
                };
                Ok(NativeReturn::Value(cp932_char_count(&source) as u32))
            }
            519 => self.string_argument_native519(arguments, vm),
            539 if arguments.len() == 12 => {
                let source_address = word(0).unwrap();
                let target = word(4).unwrap();
                let maximum = word(8).unwrap() as i32;
                Ok(NativeReturn::Value(self.integer_sequence_native(
                    vm,
                    source_address,
                    target,
                    maximum,
                )?))
            }
            539 => Err(native_state_error(
                "native 539 requires exactly 12 argument bytes",
            )),
            540 if arguments.len() == 8 => Ok(NativeReturn::Value(self.word_offset_native(
                vm,
                word(0).unwrap(),
                word(4).unwrap(),
            )?)),
            540 => Err(native_state_error(
                "native 540 requires exactly 8 argument bytes",
            )),
            598 => self.string_resource_name_native598(arguments, vm),
            397 if arguments.len() >= 8 => {
                let y = f32::from_bits(word(0).unwrap());
                let x = f32::from_bits(word(4).unwrap());
                Ok(NativeReturn::Value(y.atan2(x).to_bits()))
            }
            461 => {
                let bits = read_u32(arguments, 0)?;
                let value = f32::from_bits(bits);
                // Original promotes f32 to the double CRT log10 entry and
                // rounds once on return. Preserve quieted NaN payloads.
                let output = if value.is_nan() {
                    bits | 0x0040_0000
                } else if value < 0.0 {
                    0xffc0_0000
                } else {
                    (f64::from(value).log10() as f32).to_bits()
                };
                Ok(NativeReturn::Value(output))
            }
            50..=64
                if (matches!(index, 59 | 61) && arguments.len() == 8)
                    || (!matches!(index, 59 | 61) && arguments.len() == 4) =>
            {
                let first = word(0).unwrap();
                let second = word(4).unwrap_or(0);
                Ok(NativeReturn::Value(native_scalar(index, first, second)))
            }
            50..=64 => Err(native_state_error(
                "scalar native argument byte count is invalid",
            )),
            213 if arguments.len() >= 4 => {
                let source = vm.read_string(word(0).unwrap())?;
                let value = self.eval_script_expression(&source, false)?;
                Ok(NativeReturn::Value(value as u32))
            }
            318 if arguments.len() == 20 => {
                let from = f32::from_bits(word(0).unwrap());
                let to = f32::from_bits(word(4).unwrap());
                let start = f32::from_bits(word(8).unwrap());
                let end = f32::from_bits(word(12).unwrap());
                let now = f32::from_bits(word(16).unwrap());
                let value = if start >= now {
                    from
                } else if now >= end {
                    to
                } else {
                    let elapsed = now - start;
                    let duration = end - start;
                    from + ((to - from) * (elapsed / duration))
                };
                Ok(NativeReturn::Value(value.to_bits()))
            }
            318 => Err(native_state_error(
                "native 318 requires exactly 20 argument bytes",
            )),
            319 if arguments.len() == 4 => {
                let value = f32::from_bits(word(0).unwrap());
                let rounded = (value + 0.5).floor();
                Ok(NativeReturn::Value(float_to_i32(rounded) as u32))
            }
            319 => Err(native_state_error(
                "native 319 requires exactly 4 argument bytes",
            )),
            320 if arguments.len() == 8 => {
                prepare_spline(vm, word(0).unwrap(), word(4).unwrap())?;
                Ok(NativeReturn::Continue)
            }
            320 => Err(native_state_error(
                "native 320 requires exactly 8 argument bytes",
            )),
            630 => self.fes_named_block_native(arguments, vm),
            629 => self.system_open_native(arguments, vm),
            445 => self.system_dialog_native(arguments, vm),
            600 | 601 => self.wallpaper_native(index, arguments, vm),
            284 => self.sound_exists_native284(arguments, vm),
            514 => self.motion_contains_native514(arguments, vm),
            703 | 704 => self.image_records_native(index, arguments, vm),
            705 => self.image_resize_native705(arguments),
            706 | 709 => self.list_entry_record_native(index, arguments, vm),
            707 | 708 => self.list_contract_native(index, arguments),
            294..=317 | 388 | 440 | 535 | 586 => self.motion_native(index, arguments, vm),
            387 => self.append_data_object_native(arguments),
            390 => self.clone_data_container_native(arguments),
            325..=338 | 608 | 982 | 1033 | 1037 | 1038 => self.cst_native(index, arguments, vm),
            991 | 992 | 994 => self.cst_snapshot_native(index, arguments, vm),
            978 | 979 | 980 | 993 => self.cst_container_native(index, arguments),
            981 => self.copy_cst_attached_data_native981(arguments),
            990 | 1031 => self.save_file_native(index, arguments, vm),
            1064 => self.cst_option_native1064(arguments, vm),
            379..=384 => self.cst_window_native(index, arguments, vm),
            567 => self.write_text_file_native567(arguments, vm),
            934 => self.cst_alias_native(arguments, vm),
            451 | 645 | 646 | 649 | 650 | 882 | 883 => self.fes_data_native(index, arguments, vm),
            1045 | 1046 => utf8_text_native(index, arguments, vm),
            1051 => self.cst_speaker_search_native(arguments, vm),
            696..=700 | 785 | 850 | 851 | 876 | 977 | 1034 | 1081 | 1082 => {
                self.backlog_native(index, arguments, vm)
            }
            // The EX-era movie query is registered as a constant-zero callback.
            1080 if arguments.len() == 8 => Ok(NativeReturn::Value(0)),
            1063 => cp932_utf8_native(vm, arguments),
            265 => self.load_movie_native(arguments, vm),
            201 | 214 | 215 | 903..=905 => self.media_family_native(index, arguments, vm),
            674 => self.resource_category_native674(arguments, vm),
            266..=270 | 1083..=1085 => self.control_movie_native(index, arguments),
            417 | 788 | 997 | 998 => self.movie_options_native(index, arguments),
            271 | 669 | 693 => self.load_particle_native(index, arguments, vm),
            272 | 273 | 274 | 275 | 426 | 427 => self.control_particle_native(index, arguments, vm),
            710..=737 => self.image_resource_native(index, arguments, vm),
            863..=868 => self.record_stack_native(index, arguments, vm),
            145 | 146 | 147 | 148 | 154 | 285 | 286 | 401 | 403 | 404 | 937 => {
                self.input_native(index, arguments, vm)
            }
            36 if arguments.len() == 12 => {
                let target = word(0).unwrap();
                let value = word(4).unwrap() as u8;
                let count = usize::try_from(word(8).unwrap()).unwrap_or(0);
                if count > 64 * 1024 * 1024 {
                    return Err(native_state_error("native 36 fill exceeds 64 MiB"));
                }
                if count != 0 {
                    vm.write(target, &vec![value; count])?;
                }
                Ok(NativeReturn::Continue)
            }
            36 => Err(native_state_error(
                "native 36 requires exactly 12 argument bytes",
            )),
            37 if arguments.len() == 12 => {
                let target = word(0).unwrap();
                let value = word(4).unwrap() as i32;
                let show_sign = word(8).unwrap() != 0;
                let text = format_grouped_integer(value, show_sign);
                write_kcs_terminated(vm, target, text.as_bytes(), 2)?;
                Ok(NativeReturn::Continue)
            }
            37 => Err(native_state_error(
                "native 37 requires exactly 12 argument bytes",
            )),
            66 => self.create_task_native(arguments, vm),
            143 => self.load_ordinary_native(arguments, vm),
            452 | 453 => self.task_property_native(index, arguments),
            454 => self.task_context_native(arguments, vm),
            570..=572 => self.message_list_native(index, arguments),
            279..=283 | 287 | 288 => self.scene_tool_native(index, arguments, vm),
            450 | 666 => self.fes_control_native(index, arguments, vm),
            115 => self.image_blit_native(arguments),
            67 if arguments.len() == 4 => self.delete_task_native(arguments),
            67 => Err(native_state_error(
                "native 67 requires exactly 4 argument bytes",
            )),
            72 | 73 if arguments.len() == 16 => self.cross_task_memory_native(index, arguments, vm),
            72 | 73 => Err(native_state_error(
                "cross-task memory native requires exactly 16 argument bytes",
            )),
            69 | 70 if arguments.len() == 16 => self.task_message_native(index, arguments, vm),
            69 | 70 => Err(native_state_error(
                "task message native requires exactly 16 argument bytes",
            )),
            75 if arguments.len() == 4 => {
                let requested = word(0).unwrap() as usize;
                let mut descendants = self
                    .execution.task_parents
                    .iter()
                    .filter_map(|(&id, &parent)| {
                        if id == self.execution.current_task_id
                            || !self.data_services.tasks.task_is_registered(id)
                        {
                            return None;
                        }
                        let mut current = parent;
                        for _ in 0..1024 {
                            if current == self.execution.current_task_id {
                                return Some(id);
                            }
                            if current == 0 {
                                break;
                            }
                            current = *self.execution.task_parents.get(&current)?;
                        }
                        None
                    })
                    .collect::<Vec<_>>();
                descendants.sort_by_key(|id| *id as i32);
                Ok(NativeReturn::Value(
                    descendants.get(requested).copied().unwrap_or(u32::MAX),
                ))
            }
            75 => Err(native_state_error(
                "native 75 requires exactly 4 argument bytes",
            )),
            108 if arguments.len() == 8 => {
                let target = word(0).unwrap();
                let value = word(4).unwrap();
                self.observation.events.push(LogicEvent {
                    frame: self.observation.frame,
                    kind: "task-response".into(),
                    detail: format!("target={target} value={value}"),
                });
                Ok(NativeReturn::Continue)
            }
            108 => Err(native_state_error(
                "native 108 requires exactly 8 argument bytes",
            )),
            109 if arguments.len() == 4 => {
                let target = word(0).unwrap();
                Ok(NativeReturn::Value(u32::from(
                    target == 0
                        || self.execution.task_parents.contains_key(&target)
                        || self.scene.scene_nodes.contains_key(&target),
                )))
            }
            109 => Err(native_state_error(
                "native 109 requires exactly 4 argument bytes",
            )),
            110 if arguments.len() == 8 => {
                let target = word(0).unwrap();
                let value = word(4).unwrap();
                self.observation.events.push(LogicEvent {
                    frame: self.observation.frame,
                    kind: "task-value".into(),
                    detail: format!("target={target} value={value}"),
                });
                Ok(NativeReturn::Continue)
            }
            110 => Err(native_state_error(
                "native 110 requires exactly 8 argument bytes",
            )),
            79 if arguments.len() >= 16 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 79 target task is missing",
                    },
                )?;
                node.size = [
                    f32::from_bits(word(4).unwrap()),
                    f32::from_bits(word(8).unwrap()),
                ];
                node.color = word(12).unwrap();
                node.initialized = true;
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            80 if arguments.len() >= 4 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 80 target task is missing",
                    },
                )?;
                node.initialized = true;
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            83 if arguments.len() >= 4 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 83 target task is missing",
                    },
                )?;
                node.initialized = false;
                node.visible = false;
                self.scene.particles.remove(&id);
                self.data_services.particle_external.release(id);
                self.data_services.particle_external.release_canvas(id);
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            84 if arguments.len() >= 20 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 84 target task is missing",
                    },
                )?;
                node.position = [
                    f32::from_bits(word(4).unwrap()),
                    f32::from_bits(word(8).unwrap()),
                    f32::from_bits(word(12).unwrap()),
                ];
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            218 if arguments.len() == 20 => {
                let target = word(0).unwrap();
                let mut current = [0; 16];
                vm.read_into(target, &mut current)?;
                let mut rectangle = [0_i32; 4];
                for (slot, bytes) in rectangle.iter_mut().zip(current.chunks_exact(4)) {
                    *slot = i32::from_le_bytes(bytes.try_into().unwrap());
                }
                let clip = [
                    word(4).unwrap() as i32,
                    word(8).unwrap() as i32,
                    word(12).unwrap() as i32,
                    word(16).unwrap() as i32,
                ];
                let left = rectangle[0].max(clip[0]);
                let top = rectangle[1].max(clip[1]);
                let right = rectangle[2].min(clip[2]);
                let bottom = rectangle[3].min(clip[3]);
                let result = if left < right && top < bottom {
                    [left, top, right, bottom]
                } else {
                    [0; 4]
                };
                let mut output = Vec::with_capacity(16);
                for value in result {
                    output.extend_from_slice(&value.to_le_bytes());
                }
                vm.write(target, &output)?;
                Ok(NativeReturn::Continue)
            }
            218 => Err(native_state_error(
                "native 218 requires exactly 20 argument bytes",
            )),
            352 if arguments.len() >= 4 => {
                let address = word(0).unwrap();
                let mut vector = read_f32_vector(vm, address)?;
                normalize_f32_vector(&mut vector);
                write_f32_vector(vm, address, vector)?;
                Ok(NativeReturn::Continue)
            }
            353 | 354 if arguments.len() >= 8 => {
                let target = word(0).unwrap();
                let source = word(4).unwrap();
                let left = read_f32_vector(vm, target)?;
                let right = read_f32_vector(vm, source)?;
                let vector = if index == 353 {
                    std::array::from_fn(|slot| left[slot] + right[slot])
                } else {
                    std::array::from_fn(|slot| left[slot] - right[slot])
                };
                write_f32_vector(vm, target, vector)?;
                Ok(NativeReturn::Continue)
            }
            355 | 356 if arguments.len() >= 4 => {
                let vector = read_f32_vector(vm, word(0).unwrap())?;
                let length_squared = vector
                    .into_iter()
                    .fold(0.0_f32, |sum, component| sum + component * component);
                let value = if index == 355 {
                    length_squared.sqrt()
                } else {
                    length_squared
                };
                Ok(NativeReturn::Value(value.to_bits()))
            }
            357 if arguments.len() >= 8 => {
                let target = word(0).unwrap();
                let scale = f32::from_bits(vm.read_u32(word(4).unwrap())?);
                let vector = read_f32_vector(vm, target)?;
                write_f32_vector(vm, target, vector.map(|component| component * scale))?;
                Ok(NativeReturn::Continue)
            }
            358 if arguments.len() >= 8 => {
                let target = word(0).unwrap();
                let matrix = read_f32_matrix(vm, word(4).unwrap())?;
                let vector = read_f32_vector(vm, target)?;
                let mut output = [0.0_f32; 4];
                for row in 0..4 {
                    output[row] = (0..4)
                        .map(|column| matrix[row * 4 + column] * vector[column])
                        .fold(0.0, |sum, value| sum + value);
                }
                write_f32_vector(vm, target, output)?;
                Ok(NativeReturn::Continue)
            }
            88 if arguments.len() >= 8 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 88 target task is missing",
                    },
                )?;
                node.position[2] = f32::from_bits(word(4).unwrap());
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            92 if arguments.len() >= 8 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 92 target task is missing",
                    },
                )?;
                node.visible = word(4).unwrap() != 0;
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            100 if arguments.len() >= 12 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 100 target task is missing",
                    },
                )?;
                node.overlay_color = if word(8).unwrap() == 0 {
                    0
                } else {
                    word(4).unwrap()
                };
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            101 if arguments.len() >= 20 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 101 target task is missing",
                    },
                )?;
                node.scale = [
                    f32::from_bits(word(4).unwrap()),
                    f32::from_bits(word(8).unwrap()),
                    f32::from_bits(word(12).unwrap()),
                ];
                self.data_services.planes.observe_existing(index, arguments, self.scene.scene_nodes)?;
                Ok(NativeReturn::Continue)
            }
            104 if arguments.len() >= 28 => {
                let id = word(0).unwrap();
                let node = self.scene.scene_nodes.get_mut(&id).ok_or(
                    cs2_script::ScriptError::InvalidStructuredText {
                        offset: 0,
                        message: "native 104 target task is missing",
                    },
                )?;
                node.position = [
                    word(4).unwrap() as i32 as f32,
                    word(8).unwrap() as i32 as f32,
                    word(12).unwrap() as i32 as f32,
                ];
                node.size = [word(16).unwrap() as f32, word(20).unwrap() as f32];
                node.visible = word(24).unwrap() != 0;
                node.initialized = true;
                Ok(NativeReturn::Continue)
            }
            105 if arguments.len() >= 8 => {
                let id = word(0).unwrap();
                let enabled = word(4).unwrap() != 0;
                if let Some(node) = self.scene.scene_nodes.get_mut(&id) {
                    node.visible = enabled;
                }
                Ok(NativeReturn::Continue)
            }
            848 | 849 if arguments.len() >= 8 => {
                let id = word(0).unwrap();
                let enabled = word(4).unwrap() != 0;
                if let Some(node) = self.scene.scene_nodes.get_mut(&id) {
                    node.initialized = enabled;
                }
                Ok(NativeReturn::Continue)
            }
            68 if arguments.is_empty() => Ok(NativeReturn::Value(self.execution.current_task_id)),
            68 => Err(native_state_error("native 68 requires zero argument bytes")),
            76 if arguments.is_empty() => Ok(NativeReturn::Value(
                self.execution.task_parents
                    .get(&self.execution.current_task_id)
                    .copied()
                    .unwrap_or(0),
            )),
            76 => Err(native_state_error("native 76 requires zero argument bytes")),
            149 if arguments.len() == 8 => {
                vm.write(word(0).unwrap(), &self.execution.pointer_position[0].to_le_bytes())?;
                vm.write(word(4).unwrap(), &self.execution.pointer_position[1].to_le_bytes())?;
                Ok(NativeReturn::Continue)
            }
            149 => Err(native_state_error(
                "native 149 requires exactly 8 argument bytes",
            )),
            71 if arguments.len() == 4 => {
                let address = word(0).unwrap();
                vm.wait_for_message(address)?;
                *self.execution.message_wait_address = Some(address);
                Ok(NativeReturn::YieldVoid)
            }
            400 => self.load_sound_loop_native(arguments, vm),
            935 => self.load_sound_native(arguments, vm),
            936 => self.load_sound_group_native(arguments, vm),
            156 => self.control_sound_native(156, arguments, vm),
            157 => self.control_sound_native(157, arguments, vm),
            158 => self.control_sound_native(158, arguments, vm),
            159 => self.control_sound_native(159, arguments, vm),
            160 => self.control_sound_native(160, arguments, vm),
            161 => self.control_sound_native(161, arguments, vm),
            162 => self.control_sound_native(162, arguments, vm),
            163 => self.control_sound_native(163, arguments, vm),
            164 => self.control_sound_native(164, arguments, vm),
            165 => self.control_sound_native(165, arguments, vm),
            166..=168 | 347..=349 => self.control_sound_native(index, arguments, vm),
            207 if arguments.len() == 4 => {
                let mut matrix = [0.0_f32; 16];
                for index in [0, 5, 10, 15] {
                    matrix[index] = 1.0;
                }
                let mut bytes = Vec::with_capacity(64);
                for value in matrix {
                    bytes.extend_from_slice(&value.to_bits().to_le_bytes());
                }
                vm.write(word(0).unwrap(), &bytes)?;
                Ok(NativeReturn::Continue)
            }
            207 => Err(native_state_error(
                "native 207 requires exactly 4 argument bytes",
            )),
            243 if arguments.len() >= 8 => {
                let handle = word(0).unwrap();
                if handle == 0 { return Ok(NativeReturn::Value(0)); }
                let record_id = word(4).unwrap();
                if self.storage.string_values.len() > 1_000_000 {
                    return Err(native_state_error("shared string count exceeds storage limit"));
                }
                let length = self.storage.string_values.values().try_fold(12usize, |length, value| {
                    length.checked_add(5)?.checked_add(value.len())
                        .filter(|&length| length <= 64 * 1024 * 1024)
                }).ok_or_else(|| native_state_error("shared strings save exceeds 64 MiB"))?;
                let mut data = Vec::with_capacity(length);
                data.extend_from_slice(&(self.storage.string_values.len() as u32).to_le_bytes());
                for (&index, value) in self.storage.string_values.iter() {
                    data.extend_from_slice(&index.to_le_bytes());
                    let span = value.len() + 1;
                    let start = data.len();
                    data.resize(start + span, 0);
                    let text = trim_nul(value);
                    data[start..start + text.len()].copy_from_slice(text);
                }
                data.extend_from_slice(&[0; 8]);
                self.storage.css_handles
                    .get_mut(&handle)
                    .ok_or_else(|| audio_script_error("CSS container handle is invalid"))?
                    .append(record_id, &data)
                    .map_err(|_| audio_script_error("shared strings save failed"))?;
                Ok(NativeReturn::Value(1))
            }
            515 | 675 | 885 | 894 if arguments.is_empty() => {
                let handle = self.allocate_handle();
                self.storage.integer_maps.insert(handle, BTreeMap::new());
                Ok(NativeReturn::Value(handle))
            }
            516 | 676 | 886 | 895 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle != 0 && self.storage.integer_maps.remove(&handle).is_none() {
                    return Err(audio_script_error("integer map handle is invalid"));
                }
                Ok(NativeReturn::Continue)
            }
            517 if arguments.len() >= 12 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Continue);
                }
                let key = vm.read_string(word(4).unwrap())?;
                let map = self
                    .storage.integer_maps
                    .get_mut(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?;
                if map.len() >= 1_000_000 && !map.contains_key(&key) {
                    return Err(audio_script_error("integer map entry limit exceeded"));
                }
                map.entry(key).or_insert(word(8).unwrap());
                Ok(NativeReturn::Continue)
            }
            518 if arguments.len() >= 8 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(u32::MAX));
                }
                let key = vm.read_string(word(4).unwrap())?;
                let map = self
                    .storage.integer_maps
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?;
                Ok(NativeReturn::Value(
                    map.get(&key).copied().unwrap_or(u32::MAX),
                ))
            }
            887 | 896 if arguments.len() >= 12 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Continue);
                }
                let key = expand_kcs_format(vm, &vm.read_string(word(4).unwrap())?, 0)?;
                let key = trim_nul(&key).to_vec();
                let map = self
                    .storage.integer_maps
                    .get_mut(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?;
                if !map.contains_key(&key) {
                    let span = key.len().checked_add(4).map(|length| length & !3)
                        .and_then(|length| length.checked_add(4))
                        .ok_or_else(|| native_state_error("ordered map key size overflows"))?;
                    if map.len() >= 1_000_000 || (data_services::DataServices::dictionary_size(map)? as usize)
                        .checked_add(span).is_none_or(|length| length > 64 * 1024 * 1024)
                    {
                        return Err(native_state_error("ordered map storage/count limit exceeded"));
                    }
                }
                // Float887 moves the original four value bytes without any
                // arithmetic; preserve NaN payloads and negative zero.
                map.insert(key, word(8).unwrap());
                Ok(NativeReturn::Continue)
            }
            888 | 897 if arguments.len() >= 8 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let key = expand_kcs_format(vm, &vm.read_string(word(4).unwrap())?, 0)?;
                let key = trim_nul(&key);
                let map = self
                    .storage.integer_maps
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?;
                Ok(NativeReturn::Value(map.get(key).copied().unwrap_or(0)))
            }
            889 | 898 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Continue);
                }
                self.storage.integer_maps
                    .get_mut(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?
                    .clear();
                Ok(NativeReturn::Continue)
            }
            890 | 899 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let map = self
                    .storage.integer_maps
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?;
                let size = map.keys().try_fold(4_u32, |size, key| {
                    let key_size = u32::try_from(key.len().checked_add(4)? & !3).ok()?;
                    size.checked_add(key_size)?.checked_add(4)
                });
                Ok(NativeReturn::Value(size.unwrap_or(u32::MAX)))
            }
            893 | 902 if arguments.len() >= 12 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let index = word(4).unwrap() as usize;
                let target = word(8).unwrap();
                let map = self
                    .storage.integer_maps
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("integer map handle is invalid"))?;
                if let Some(key) = map.keys().nth(index) {
                    write_kcs_terminated(vm, target, key, 1)?;
                    Ok(NativeReturn::Value(1))
                } else {
                    Ok(NativeReturn::Value(0))
                }
            }
            253 if arguments.len() >= 8 => {
                let handle = word(0).unwrap();
                if handle == 0 { return Ok(NativeReturn::Value(0)); }
                let record_id = word(4).unwrap();
                let Some(data) = self
                    .storage.css_handles
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("CSS container handle is invalid"))?
                    .try_record(record_id)
                    .map_err(|_| audio_script_error("shared strings CSS record is malformed"))?
                    .map(ToOwned::to_owned)
                else {
                    return Ok(NativeReturn::Value(0));
                };
                let count = read_u32(&data, 0)
                    .map_err(|_| audio_script_error("shared strings record is malformed"))?
                    as usize;
                if count > 1_000_000 {
                    return Err(native_state_error("shared strings record count exceeds limit"));
                }
                let mut cursor = 4usize;
                let mut restored = BTreeMap::new();
                for _ in 0..count {
                    let index = read_u32(&data, cursor)
                        .map_err(|_| audio_script_error("shared strings record is truncated"))?;
                    cursor += 4;
                    let end = data[cursor..]
                        .iter()
                        .position(|byte| *byte == 0)
                        .map(|offset| cursor + offset)
                        .ok_or_else(|| audio_script_error("shared string is unterminated"))?;
                    restored.entry(index).or_insert_with(|| data[cursor..end].to_vec());
                    cursor = end + 1;
                }
                self.data_services.cst_text_origins.clear_after_shared_strings_restore();
                *self.storage.string_values = restored;
                Ok(NativeReturn::Value(1))
            }
            323 => {
                let handle = self.allocate_handle();
                let mut languages = self.data_services.language.languages.prefixes.iter()
                    .map(|name| trim_nul(name).to_vec()).collect::<Vec<_>>();
                languages.sort();
                languages.dedup();
                self.storage.cst_contexts.insert(handle, CstContextState {
                    languages, ..CstContextState::default()
                });
                Ok(NativeReturn::Value(handle))
            }
            324 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Continue);
                }
                self.storage.cst_contexts
                    .remove(&handle)
                    .ok_or_else(|| audio_script_error("CST context handle is invalid"))?;
                Ok(NativeReturn::Continue)
            }
            385 if arguments.len() == 16 || arguments.len() >= 20 => {
                let container_handle = word(0).unwrap();
                let record_id = word(4).unwrap();
                let context_handle = word(8).unwrap();
                if container_handle == 0 || context_handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let table_index = word(12).unwrap();
                let layout = match word(16) {
                    Some(include_data) => CstTableLayout::Current {
                        include_data: include_data != 0,
                    },
                    None => CstTableLayout::Legacy,
                };
                let entries = self
                    .storage.cst_contexts
                    .get(&context_handle)
                    .ok_or_else(|| audio_script_error("CST context handle is invalid"))?
                    .table(table_index);
                let bytes = serialize_cst_table_with_layout(entries, layout)?;
                let container = self
                    .storage.css_handles
                    .get_mut(&container_handle)
                    .ok_or_else(|| audio_script_error("CSS container handle is invalid"))?;
                container
                    .append(record_id, &bytes)
                    .map_err(|_| audio_script_error("CST table append failed"))?;
                Ok(NativeReturn::Value(1))
            }
            386 if arguments.len() >= 16 => {
                let container_handle = word(0).unwrap();
                let record_id = word(4).unwrap();
                let context_handle = word(8).unwrap();
                if container_handle == 0 || context_handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let table_index = word(12).unwrap();
                if !self.storage.cst_contexts.contains_key(&context_handle) {
                    return Err(audio_script_error("CST context handle is invalid"));
                }
                let bytes = self
                    .storage.css_handles
                    .get(&container_handle)
                    .ok_or_else(|| audio_script_error("CSS container handle is invalid"))?
                    .try_record(record_id)
                    .map_err(|_| save_script_error("CST CSS record storage is malformed"))?
                    .map(ToOwned::to_owned);
                let Some(bytes) = bytes else {
                    return Ok(NativeReturn::Value(0));
                };
                let entries = if bytes.is_empty() {
                    Vec::new()
                } else {
                    parse_cst_table(&bytes)?
                };
                if table_index == 0 && entries.iter().any(|entry| !entry.data.is_empty()) {
                    return Err(save_script_error(
                        "CST registration data restore needs the absent second input block in the original ABI",
                    ));
                }
                self.storage.cst_contexts
                    .get_mut(&context_handle)
                    .ok_or_else(|| audio_script_error("CST context handle is invalid"))?
                    .replace_table(table_index, entries);
                Ok(NativeReturn::Value(1))
            }
            276 if arguments.len() >= 8 => {
                let index = word(0).unwrap();
                let address = word(4).unwrap();
                let value = vm.read_string(address)?;
                self.data_services.cst_text_origins.publish(self.execution.current_task_id, address, index, &value);
                self.storage.string_values.insert(index, value);
                Ok(NativeReturn::Continue)
            }
            277 if arguments.len() >= 8 => {
                let result = self.read_shared_string_native277(arguments, vm)?;
                if self.data_services.story_trace {
                    let slot = read_u32(arguments, 0)?;
                    let length = self.storage.string_values.get(&slot).map(Vec::len);
                    self.observation.events.push(LogicEvent {
                        frame: self.observation.frame,
                        kind: "shared-string-read".into(),
                        detail: format!("slot={slot} length={length:?}"),
                    });
                }
                Ok(result)
            }
            278 if arguments.len() >= 4 => self.expand_shared_string_native278(arguments, vm),
            242 | 243 | 244 | 245 | 248 | 252 | 253 | 254 | 389 if word(0) == Some(0) =>
                Ok(NativeReturn::Value(0)),
            246 | 469 if word(0) == Some(0) => Ok(NativeReturn::Continue),
            238 if arguments.len() >= 4 => {
                let handle = self.allocate_handle();
                self.storage.css_handles
                    .insert(handle, CssFile::new(word(0).unwrap()));
                Ok(NativeReturn::Value(handle))
            }
            246 if arguments.len() >= 4 => {
                self.storage.css_handles.remove(&word(0).unwrap())
                    .ok_or_else(|| audio_script_error("CSS handle is invalid or already released"))?;
                Ok(NativeReturn::Continue)
            }
            247 if arguments.len() >= 4 => {
                let filename_source = vm.read_string(word(0).unwrap())?;
                let filename = expand_kcs_format(vm, &filename_source, 0)?;
                let filename = self.execution.text_encoding.decode(trim_nul(&filename));
                if self.data_services.save_writes.has_pending()
                    && save_path(self.storage.save_root, &filename).is_ok_and(|path| self.data_services.save_writes.busy(&path))
                {
                    return Ok(NativeReturn::Retry);
                }
                let daydream_trace = self.data_services.story_trace
                    && ReviewedEngine::Daydream.matches(self.css_task_sha());
                let slot_event = if filename != "save0000.dat" {
                    None
                } else if daydream_trace {
                    Some("daydream-slot-open")
                } else if self.trace_neko_cstl() {
                    Some("neko-slot-open")
                } else if self.data_services.story_trace
                    && vm.program().is_some_and(story_semantics::rebellions::verified_sscript)
                {
                    Some("rebellions-slot-open")
                } else {
                    None
                };
                let (file, digest) = match read_save_css(self.storage.save_root, &filename) {
                    Ok(bytes) => match CssFile::from_css_deferred(&bytes) {
                        Ok(file) => {
                            let digest = (file.is_some() && slot_event.is_some())
                                .then(|| particle_plugin_digest::sha256(&bytes));
                            (file, digest)
                        }
                        Err(error) => {
                            self.observation.events.push(LogicEvent { frame: self.observation.frame, kind: "save-file-error".into(),
                                detail: format!("native247 {filename:?}: {error}") });
                            (None, None)
                        }
                    },
                    Err(_) => (None, None),
                };
                let handle = file
                    .map(|file| {
                        let handle = self.allocate_handle();
                        self.storage.css_handles.insert(handle, file);
                        handle
                    })
                    .unwrap_or(0);
                if let Some(slot) = filename.strip_prefix("save").and_then(|name| name.strip_suffix(".dat"))
                    && let Ok(slot) = slot.parse::<u32>()
                {
                    self.observation.events.push(LogicEvent { frame: self.observation.frame, kind: "save-slot-read".into(),
                        detail: format!("task={} pc={:#x} slot={slot} handle={handle}",
                            self.execution.current_task_id, vm.instruction_pointer) });
                }
                if let (Some(kind), Some(digest)) = (slot_event, digest) {
                    self.observation.events.push(LogicEvent { frame: self.observation.frame, kind: kind.into(),
                        detail: format!("native=247 slot=0 file={filename:?} handle={handle} sha256={digest}") });
                }
                Ok(NativeReturn::Value(handle))
            }
            244 if arguments.len() >= 16 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let record_id = word(4).unwrap();
                let length = usize::try_from(word(8).unwrap()).unwrap_or(0);
                let source = word(12).unwrap();
                if vm.read_u8(source).is_err() { return Ok(NativeReturn::Value(0)); }
                let bytes = vm.read(source, length)?;
                let Some(file) = self.storage.css_handles.get_mut(&handle) else {
                    return Err(audio_script_error("CSS handle is invalid"));
                };
                file.append(record_id, &bytes)
                    .map_err(|_| audio_script_error("CSS record append failed"))?;
                Ok(NativeReturn::Value(1))
            }
            245 if arguments.len() >= 8 => {
                self.legacy_data_save_native(read_u32(arguments, 0)?, read_u32(arguments, 4)?, vm)
            }
            242 if arguments.len() >= 12 => {
                let target_handle = word(0).unwrap();
                if target_handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let record_id = word(4).unwrap();
                let source_handle = word(8).unwrap();
                if source_handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let snapshot = self
                    .storage.css_handles
                    .get(&source_handle)
                    .ok_or_else(|| audio_script_error("CSS source handle is invalid"))?
                    .snapshot()
                    .map_err(|_| audio_script_error("CSS snapshot serialization failed"))?;
                let target = self
                    .storage.css_handles
                    .get_mut(&target_handle)
                    .ok_or_else(|| audio_script_error("CSS target handle is invalid"))?;
                target
                    .append(record_id, &snapshot)
                    .map_err(|_| audio_script_error("CSS snapshot append failed"))?;
                Ok(NativeReturn::Value(1))
            }
            252 if arguments.len() >= 8 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let record_id = word(4).unwrap();
                let Some(snapshot) = self
                    .storage.css_handles
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("CSS handle is invalid"))?
                    .try_record(record_id)
                    .map_err(|_| audio_script_error("CSS nested record query failed"))?
                else {
                    return Ok(NativeReturn::Value(0));
                };
                let file = CssFile::from_snapshot(snapshot)
                    .map_err(|_| audio_script_error("CSS snapshot restoration failed"))?;
                let new_handle = self.allocate_handle();
                self.storage.css_handles.insert(new_handle, file);
                Ok(NativeReturn::Value(new_handle))
            }
            248 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let tag = self
                    .storage.css_handles
                    .get(&handle)
                    .ok_or_else(|| audio_script_error("CSS handle is invalid"))?
                    .tag;
                Ok(NativeReturn::Value(tag))
            }
            254 if arguments.len() >= 16 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let file = self.storage.css_handles.get(&handle)
                    .ok_or_else(|| audio_script_error("CSS handle is invalid"))?;
                let record_id = word(4).unwrap();
                let target = word(8).unwrap();
                let capacity = word(12).unwrap() as usize;
                if vm.read_u8(target).is_err() { return Ok(NativeReturn::Value(0)); }
                let Some(record) = file.try_record(record_id)
                    .map_err(|_| audio_script_error("CSS record query failed"))?
                else {
                    return Ok(NativeReturn::Value(0));
                };
                let count = record.len().min(capacity);
                vm.write(target, &record[..count])?;
                Ok(NativeReturn::Value(count as u32))
            }
            389 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Value(0));
                }
                let file = self
                    .storage.css_handles
                    .get_mut(&handle)
                    .ok_or_else(|| audio_script_error("CSS handle is invalid"))?;
                file.clear();
                Ok(NativeReturn::Value(1))
            }
            469 if arguments.len() >= 8 => {
                let handle = word(0).unwrap();
                if handle == 0 {
                    return Ok(NativeReturn::Continue);
                }
                let file = self.storage.css_handles.get_mut(&handle)
                    .ok_or_else(|| audio_script_error("CSS handle is invalid"))?;
                let record_id = word(4).unwrap();
                file.try_remove(record_id)
                    .map_err(|_| audio_script_error("CSS record removal failed"))?;
                Ok(NativeReturn::Continue)
            }
            393 if arguments.len() == 4 => {
                let value = word(0).unwrap();
                self.execution.menu_item_requests.push((self.execution.current_task_id, value));
                Ok(NativeReturn::Continue)
            }
            393 => Err(native_state_error(
                "native 393 requires exactly 4 argument bytes",
            )),
            465 if arguments.is_empty() => Ok(NativeReturn::Value(self.execution.debug_mode)),
            465 => Err(native_state_error(
                "native 465 requires zero argument bytes",
            )),
            565 => Ok(NativeReturn::Value(self.data_services.frame_capture.enabled)),
            566 => Ok(NativeReturn::Value(self.data_services.frame_capture.next_index)),
            789 if arguments.is_empty() => {
                Ok(NativeReturn::Value(self.execution.configured_shared_slots as u32))
            }
            789 => Err(native_state_error(
                "native 789 requires zero argument bytes",
            )),
            790 if arguments.len() == 16 => {
                self.flag_range_native(arguments, vm)
            }
            790 => Err(native_state_error(
                "native 790 requires exactly 16 argument bytes",
            )),
            938 if arguments.is_empty() => Ok(NativeReturn::Value(self.execution.sound_config_enabled)),
            938 => Err(native_state_error(
                "native 938 requires zero argument bytes",
            )),
            939..=942 if arguments.is_empty() => {
                let value = match index {
                    939 => self.media.sound_config.master_volume,
                    940 => self.media.sound_config.master_play_enabled,
                    941 => self.media.sound_config.master_system_voice,
                    942 => Some(if self.media.sound_config.master_mute == -1 {
                        0
                    } else {
                        self.media.sound_config.master_mute
                    }),
                    _ => unreachable!(),
                }
                .ok_or_else(|| native_state_error("sound master setting is absent"))?;
                Ok(NativeReturn::Value(value as u32))
            }
            939..=942 => Err(native_state_error(
                "sound master query requires zero argument bytes",
            )),
            943..=964 | 995 | 1000 | 1001 if arguments.len() == 4 => {
                let source = vm.read_string(word(0).unwrap())?;
                let name = expand_kcs_format(vm, &source, 0)?;
                let name = trim_nul(&name);
                let value = if index == 964 || index == 995 {
                    self.media.sound_config
                        .effective_file_volume(name, index == 995)
                        .ok_or_else(|| {
                            native_state_error("sound master volume is not configured")
                        })?
                } else if index == 1000 {
                    self.media.sound_config
                        .file_part(name)
                        .map_or(0, |part| part.same_id)
                } else if index == 1001 {
                    self.media.sound_config.file_part(name).map_or(-1, |part| part.id)
                } else {
                    let mode = (index - 943) / 7;
                    let field = (index - 943) % 7;
                    let part = match mode {
                        0 => self.media.sound_config.file_part(name),
                        1 => self.media.sound_config.type_part(name),
                        _ => self.media.sound_config.group_part(name),
                    };
                    match field {
                        0 => part.map_or(100, |part| part.volume),
                        1 => part.map_or(i32::from(mode != 1), |part| part.play_enabled),
                        2 => part.map_or(i32::from(mode != 1), |part| part.system_voice),
                        3 => part.map_or(100, |part| part.master_volume),
                        4 => part.map_or(100, |part| part.voice_volume),
                        5 => part.map_or(-1, |part| part.skip_volume),
                        6 => part.map_or(if mode == 2 { 0 } else { 100 }, |part| {
                            if part.mute == -1 { 0 } else { part.mute }
                        }),
                        _ => unreachable!(),
                    }
                };
                Ok(NativeReturn::Value(value as u32))
            }
            943..=964 | 995 | 1000 | 1001 => Err(native_state_error(
                "sound named query requires a format string address",
            )),
            1002 if arguments.len() == 8 => {
                let target = word(0).unwrap();
                let source = word(4).unwrap();
                let input = vm.read_string(source)?;
                let mut output = expand_kcs_format(vm, &input, 0)?;
                for (find, replacement) in self.storage.script_replacements {
                    if find.is_empty() {
                        return Err(native_state_error("native 1002 replacement key is empty"));
                    }
                    output = replace_all_non_overlapping(&output, find, replacement);
                }
                write_kcs_terminated(vm, target, &output, 1)?;
                self.data_services.cst_text_origins.note_speaker_replacement(
                    self.execution.current_task_id, target, source, &input, &output,
                );
                Ok(NativeReturn::Continue)
            }
            1002 => Err(native_state_error(
                "native 1002 requires exactly 8 argument bytes",
            )),
            605..=607 | 844 => self.legacy_sound_native(index, arguments, vm),
            359 if arguments.len() == 16 => self.configuration_export(arguments, vm),
            360 if arguments.len() == 12 => self.configuration_import(arguments, vm),
            359 | 360 => Err(cs2_script::ScriptError::InvalidStructuredText {
                offset: 0,
                message: "system native argument byte count is invalid",
            }),
            361 => self.save_configuration_native(),
            590 if arguments.len() >= 4 => {
                let expanded = expand_kcs_format(vm, &vm.read_string(word(0).unwrap())?, 0)?;
                let name = self.execution.text_encoding.decode(trim_nul(&expanded));
                if let Some(event) = self.observation.events.last_mut() {
                    event.detail.push_str(&format!(" xml_resource={name:?}"));
                }
                let bytes = match self.resources.read(&name) {
                    Ok(bytes) => bytes,
                    Err(RuntimeError::ResourceNotFound(_)) => return Ok(NativeReturn::Value(0)),
                    Err(_) => return Err(native_state_error("XML resource read failed")),
                };
                let first_path = configuration::adv_boot_first_path(&name);
                let Ok(document) = ConfigXml::parse_runtime_with_first_path(&bytes, first_path) else {
                    return Ok(NativeReturn::Value(0));
                };
                let handle = *self.storage.next_xml_handle;
                *self.storage.next_xml_handle = self.storage.next_xml_handle.saturating_add(1).max(1);
                self.storage.xml_handles.insert(handle, document);
                if first_path.is_some() && let Some(event) = self.observation.events.last_mut()
                {
                    event.detail.push_str(&format!(" xml_handle={handle} xml_boot_policy=first"));
                }
                Ok(NativeReturn::Value(handle))
            }
            591 if arguments.len() >= 4 => {
                let handle = word(0).unwrap();
                if handle != 0 && self.storage.xml_handles.remove(&handle).is_none() {
                    return Err(native_state_error("XML handle is invalid or has a different type"));
                }
                Ok(NativeReturn::Continue)
            }
            592 if arguments.len() >= 8 && word(0) == Some(0) => {
                Ok(NativeReturn::Value(word(4).unwrap()))
            }
            592 if arguments.len() >= 12 => {
                let handle = word(0).unwrap();
                let default = word(4).unwrap();
                if handle == 0 { return Ok(NativeReturn::Value(default)); }
                let path_source = vm.read_string(word(8).unwrap())?;
                let path = expand_kcs_format(vm, &path_source, 0)?;
                if let Some(event) = self.observation.events.last_mut() {
                    event
                        .detail
                        .push_str(&format!(" xml_path={:?} default={default}", String::from_utf8_lossy(trim_nul(&path))));
                }
                let document = self.storage.xml_handles.get(&handle)
                    .ok_or_else(|| native_state_error("XML handle is invalid or has a different type"))?;
                let path = trim_nul(&path);
                let mut parts: Vec<_> = path.split(|&byte| byte == b'/').filter(|part| !part.is_empty()).collect();
                if parts.is_empty() { return Ok(NativeReturn::Value(default)); }
                if parts.iter().any(|part| part.len() > 511) {
                    return Err(native_state_error("XML query path segment exceeds 511 bytes"));
                }
                if document.root == b"document" && parts[0] != b"document" {
                    parts.insert(0, b"document");
                }
                let value = document.integer(&parts, default as i32) as u32;
                if parts.as_slice() == configuration::ADV_BOOT_PATH
                    && let Some(event) = self.observation.events.last_mut()
                {
                    let hit = document.text(&parts).is_some();
                    event.detail.push_str(&format!(" xml_handle={handle} xml_hit={hit} xml_result={value}"));
                }
                Ok(NativeReturn::Value(value))
            }
            593 if arguments.len() >= 4 && word(0) == Some(0) => Ok(NativeReturn::Continue),
            593 if arguments.len() >= 12 => {
                let handle = word(0).unwrap();
                if handle == 0 { return Ok(NativeReturn::Continue); }
                let target = word(4).unwrap();
                let path_source = vm.read_string(word(8).unwrap())?;
                let path = expand_kcs_format(vm, &path_source, 0)?;
                let document = self.storage.xml_handles.get(&handle)
                    .ok_or_else(|| native_state_error("XML handle is invalid or has a different type"))?;
                {
                    let mut parts: Vec<_> = trim_nul(&path).split(|&byte| byte == b'/')
                        .filter(|part| !part.is_empty()).collect();
                    if parts.iter().any(|part| part.len() > 511) {
                        return Err(native_state_error("XML query path segment exceeds 511 bytes"));
                    }
                    if parts.is_empty() { return Ok(NativeReturn::Continue); }
                    if document.root == b"document" && parts[0] != b"document" {
                        parts.insert(0, b"document");
                    }
                    if let Some(text) = document.text(&parts) {
                        let mut output = text.to_vec();
                        output.push(0);
                        vm.write(target, &output)?;
                    }
                }
                Ok(NativeReturn::Continue)
            }
            _ => Err(cs2_script::ScriptError::UnimplementedNativeCall { index }),
        }
    }
}

impl LoggingHost<'_> {
    pub(super) fn cross_task_memory_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let target_task = read_u32(arguments, 0)?;
        let target_address = read_u32(arguments, 4)?;
        let count = usize::try_from(read_u32(arguments, 8)?)
            .map_err(|_| native_state_error("cross-task memory length is not representable"))?;
        if count > 64 * 1024 * 1024 {
            return Err(native_state_error(
                "cross-task memory request exceeds the 64 MiB limit",
            ));
        }
        let current_address = read_u32(arguments, 12)?;
        if target_task == self.execution.current_task_id {
            let (destination, source) = if index == 72 {
                (current_address, target_address)
            } else {
                (target_address, current_address)
            };
            cs2_runtime::native_copy_memory(
                vm, destination, source, count, self.data_services.memory_copy_mode,
            )?;
            return Ok(NativeReturn::Continue);
        }
        let live_callers = &mut self.data_services.tasks.synchronous_callers;
        let synchronous = live_callers.contains_key(&target_task);
        let other = live_callers.get_mut(&target_task)
            .or_else(|| self.execution.task_vms.get_mut(&target_task))
            .ok_or_else(|| native_state_error("cross-task VM owner is unavailable"))?;
        if index == 72 {
            cs2_runtime::native_copy_between_vms(
                vm, current_address, other, target_address, count, self.data_services.memory_copy_mode,
            )?;
        } else {
            cs2_runtime::native_copy_between_vms(
                other, target_address, vm, current_address, count, self.data_services.memory_copy_mode,
            )?;
        }
        if synchronous {
            self.observation.events.push(LogicEvent {
                frame: self.observation.frame,
                kind: "synchronous-task-memory".into(),
                detail: format!("native={index} receiver={} caller={target_task} bytes={count}",
                    self.execution.current_task_id),
            });
        }
        Ok(NativeReturn::Continue)
    }

    pub(super) fn record_stack_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let handle = read_u32(arguments, 0)?;
        let required = if matches!(index, 864 | 867) { 4 } else { 8 };
        if arguments.len() != required && !(index != 863 && handle == 0 && arguments.len() == 4) {
            return Err(native_state_error(
                "record stack argument byte count is invalid",
            ));
        }
        if index == 863 {
            let stride = handle;
            let growth = read_u32(arguments, 4)?;
            let capacity = usize::try_from(stride)
                .ok()
                .and_then(|stride| {
                    usize::try_from(growth)
                        .ok()
                        .and_then(|growth| stride.checked_mul(growth))
                })
                .ok_or_else(|| native_state_error("record stack allocation overflows"))?;
            if capacity > 64 * 1024 * 1024 {
                return Err(native_state_error("record stack allocation exceeds 64 MiB"));
            }
            let handle = self.allocate_handle();
            self.storage.record_stacks.insert(
                handle,
                DesktopRecordStack {
                    stride,
                    count: 0,
                    growth,
                    capacity: growth,
                    bytes: vec![0; capacity],
                },
            );
            return Ok(NativeReturn::Value(handle));
        }
        if handle == 0 {
            return Ok(if matches!(index, 864 | 868) {
                NativeReturn::Continue
            } else {
                NativeReturn::Value(0)
            });
        }
        if index == 864 {
            if self.storage.record_stacks.remove(&handle).is_none() {
                return Err(native_state_error("record stack handle is invalid"));
            }
            return Ok(NativeReturn::Continue);
        }
        if index == 868 {
            let source = read_u32(arguments, 4)?;
            if source == 0 {
                return Ok(NativeReturn::Continue);
            }
            let source = self
                .storage.record_stacks
                .get(&source)
                .cloned()
                .ok_or_else(|| native_state_error("record stack source handle is invalid"))?;
            let target = self
                .storage.record_stacks
                .get_mut(&handle)
                .ok_or_else(|| native_state_error("record stack target handle is invalid"))?;
            *target = source;
            return Ok(NativeReturn::Continue);
        }
        let stack = self
            .storage.record_stacks
            .get_mut(&handle)
            .ok_or_else(|| native_state_error("record stack handle is invalid"))?;
        if index == 867 {
            return Ok(NativeReturn::Value(stack.count));
        }
        let address = read_u32(arguments, 4)?;
        if index == 865 {
            if stack.count as i32 >= stack.capacity as i32 {
                let capacity = stack
                    .capacity
                    .checked_add(stack.growth)
                    .ok_or_else(|| native_state_error("record stack capacity overflows"))?;
                let length = usize::try_from(stack.stride)
                    .ok()
                    .and_then(|stride| {
                        usize::try_from(capacity)
                            .ok()
                            .and_then(|capacity| stride.checked_mul(capacity))
                    })
                    .ok_or_else(|| native_state_error("record stack allocation overflows"))?;
                if length > 64 * 1024 * 1024 {
                    return Err(native_state_error("record stack allocation exceeds 64 MiB"));
                }
                stack.bytes.resize(length, 0);
                stack.capacity = capacity;
            }
            if vm.read_u8(address).is_err() {
                return Ok(NativeReturn::Value(0));
            }
            let stride = usize::try_from(stack.stride)
                .map_err(|_| native_state_error("record stack stride is invalid"))?;
            let start = usize::try_from(stack.count)
                .ok()
                .and_then(|count| count.checked_mul(stride))
                .ok_or_else(|| native_state_error("record stack offset overflows"))?;
            let bytes = vm.read(address, stride)?;
            stack
                .bytes
                .get_mut(start..start + stride)
                .ok_or_else(|| native_state_error("record stack capacity is insufficient"))?
                .copy_from_slice(&bytes);
            stack.count = stack.count.wrapping_add(1);
        } else {
            if stack.count as i32 <= 0 || vm.read_u8(address).is_err() {
                return Ok(NativeReturn::Value(0));
            }
            let stride = usize::try_from(stack.stride)
                .map_err(|_| native_state_error("record stack stride is invalid"))?;
            let count = stack.count - 1;
            let start = usize::try_from(count)
                .ok()
                .and_then(|count| count.checked_mul(stride))
                .ok_or_else(|| native_state_error("record stack offset overflows"))?;
            vm.write(address, &stack.bytes[start..start + stride])?;
            stack.count = count;
        }
        Ok(NativeReturn::Value(1))
    }

    pub(super) fn input_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let required = match index {
            145 | 286 | 404 | 937 => 0,
            146 | 147 | 148 | 154 | 403 => 8,
            285 | 401 => 4,
            _ => return Err(native_state_error("input native index is unsupported")),
        };
        if arguments.len() != required {
            return Err(native_state_error(
                "input native argument byte count is invalid",
            ));
        }
        let word = |offset| read_u32(arguments, offset);
        match index {
            145 => {
                let id = self.execution.current_task_id;
                self.execution.input_task.regions.retain(|region| region.id() != id);
            }
            146 => {
                let id = word(0)?;
                let priority = word(4)? as i32;
                if let Some(region) = self
                    .execution.input_task
                    .regions
                    .iter_mut()
                    .find(|region| region.id() == id)
                {
                    region.words[1] = priority as u32;
                }
            }
            147 => {
                let id = word(0)?;
                let address = word(4)?;
                let bounds = if address == 0 {
                    [0; 4]
                } else {
                    let mut bytes = [0; 16];
                    vm.read_into(address, &mut bytes)?;
                    std::array::from_fn(|index| {
                        i32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
                            as u32
                    })
                };
                if let Some(region) = self
                    .execution.input_task
                    .regions
                    .iter_mut()
                    .find(|region| region.id() == id)
                {
                    region.words[3..7].copy_from_slice(&bounds);
                }
            }
            148 => {
                let id = word(0)?;
                let mask = word(4)?;
                if let Some(region) = self
                    .execution.input_task
                    .regions
                    .iter_mut()
                    .find(|region| region.id() == id)
                {
                    region.words[2] = mask;
                }
            }
            154 => {
                self.execution.input_task.auto_hide = word(0)?;
                self.execution.input_task.idle_limit = word(4)?;
            }
            285 => {
                let key = usize::try_from(word(0)?)
                    .map_err(|_| native_state_error("input key index is invalid"))?;
                if key >= self.execution.input_task.key_masks.len() {
                    return Err(native_state_error("input key index exceeds 0..79"));
                }
                let mut value = 0;
                for mask in self.execution.input_task.key_masks[key] {
                    value |= mask;
                }
                return Ok(NativeReturn::Value(value));
            }
            286 => {
                for region in &mut self.execution.input_task.regions {
                    region.words[7] = 0;
                }
                self.execution.input_task.selected_region = None;
                self.execution.input_task.pointer_position = [-1; 2];
            }
            401 => self.execution.input_task.cursor_requested = word(0)?,
            403 => {
                let key = usize::try_from(word(0)?)
                    .map_err(|_| native_state_error("input key index is invalid"))?;
                if key >= self.execution.input_task.key_enabled.len() {
                    return Err(native_state_error("input key index exceeds 0..79"));
                }
                self.execution.input_task.key_enabled[key] = word(4)? != 0;
            }
            404 => {
                self.execution.input_task.key_enabled.fill(true);
            }
            937 => self.execution.input_task.wheel_repeat = 0,
            _ => unreachable!(),
        }
        Ok(NativeReturn::Continue)
    }

    pub(super) fn image_resource_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        if index == 736 {
            if let Some(value) = self.image_record_fill_native736(arguments)? {
                return Ok(value);
            }
        }
        if index == 710 {
            return self.load_image_resource_native710(arguments, vm);
        }
        if index == 735 {
            return self.image_resource_copy_native735(arguments);
        }
        if index == 733 {
            if arguments.len() != 8 {
                return Err(native_state_error(
                    "native 733 requires exactly 8 argument bytes",
                ));
            }
            let width = read_u32(arguments, 0)?;
            let height = read_u32(arguments, 4)?;
            if width > i32::MAX as u32 || height > i32::MAX as u32 {
                return Err(native_state_error("native 733 image dimensions exceed signed coordinates"));
            }
            let length = (width as usize).checked_mul(height as usize)
                .and_then(|length| length.checked_mul(4))
                .filter(|&length| length <= 128 * 1024 * 1024)
                .ok_or_else(|| native_state_error("native 733 image exceeds 128 MiB"))?;
            let mut pixels = Vec::new();
            pixels.try_reserve_exact(length)
                .map_err(|_| native_state_error("native 733 pixel allocation failed"))?;
            pixels.resize(length, 0);
            let image = RgbaFrame::from_native_rgba8(width, height, pixels,
                cs2_renderer::FrameMetadata::raster([0; 2]))
                .map_err(|_| native_state_error("native 733 image dimensions are invalid"))?;
            let handle = self.allocate_handle();
            self.scene.image_resources.insert(
                handle,
                DesktopImageResource {
                    geometry: image_manager::ResourceGeometry::from_frame(&image),
                    image,
                    owner: Some(self.execution.current_task_id),
                    references: 1,
                    has_source_layer: false,
                    updated: true,
                    uses_alpha: false,
                    auxiliary: 0,
                    attributes: BTreeMap::new(),
                },
            );
            return Ok(NativeReturn::Value(handle));
        }
        let handle = read_u32(arguments, 0)?;
        if index == 736 && handle == 0 {
            if arguments.len() != 24 {
                return Err(native_state_error(
                    "native 736 requires exactly 24 argument bytes",
                ));
            }
            let x = read_u32(arguments, 4)? as i32;
            let y = read_u32(arguments, 8)? as i32;
            let width = read_u32(arguments, 12)? as i32;
            let height = read_u32(arguments, 16)? as i32;
            let color = packed_color(read_u32(arguments, 20)?);
            let Some(canvas) = self.scene.canvas.as_deref_mut() else {
                return Err(native_state_error(
                    "native 736 canvas target is unavailable",
                ));
            };
            canvas
                .fill_rect(
                    Rect::new(x, y, width.max(0) as u32, height.max(0) as u32),
                    color,
                )
                .map_err(|_| native_state_error("native 736 canvas clear failed"))?;
            return Ok(NativeReturn::Continue);
        }
        if handle == 0 {
            return Ok(if matches!(index, 717..=720 | 724) {
                NativeReturn::Value(1)
            } else {
                NativeReturn::Continue
            });
        }
        if index == 711 {
            let resource = self
                .scene.image_resources
                .get_mut(&handle)
                .ok_or_else(|| native_state_error("native 711 image resource handle is invalid"))?;
            if resource.owner == Some(self.execution.current_task_id) {
                resource.owner = None;
            }
            resource.references = resource.references.saturating_sub(1);
            if resource.references == 0 {
                self.scene.image_resources.remove(&handle);
                self.release_image_resource_layers(handle);
            }
            return Ok(NativeReturn::Continue);
        }
        let required = match index {
            712 | 714 | 715 | 717 | 718 | 719 | 720 | 726 | 730 => 12,
            713 => 16,
            721 => 4,
            722 | 723 | 727 | 728 | 737 => 8,
            724 => 28,
            735 => 40,
            736 => 24,
            _ => {
                return Err(native_state_error(
                    "native image resource index is outside the supported table",
                ));
            }
        };
        if arguments.len() != required {
            return Err(native_state_error(
                "native image resource argument byte count is invalid",
            ));
        }
        // Native no-op guards precede even a nonzero resource lookup.
        if (index == 713 && [read_u32(arguments, 4)?, read_u32(arguments, 8)?,
                read_u32(arguments, 12)?] == [100; 3])
            || (index == 737 && !matches!(read_u32(arguments, 4)?, 1..=3)) {
            return Ok(NativeReturn::Continue);
        }
        if index == 736 {
            let x = read_u32(arguments, 4)? as i32;
            let y = read_u32(arguments, 8)? as i32;
            let width = read_u32(arguments, 12)? as i32;
            let height = read_u32(arguments, 16)? as i32;
            let color = packed_color(read_u32(arguments, 20)?);
            let resource = self
                .scene.image_resources
                .get(&handle)
                .ok_or_else(|| native_state_error("native 736 image resource is invalid"))?
                .clone();
            let top = (resource.image.height() as i32)
                .wrapping_sub(y)
                .wrapping_sub(height);
            let image = if resource.image.is_empty() { resource.image.clone() } else { fill_frame_rect(
                &resource.image,
                Rect::new(x, top, width.max(0) as u32, height.max(0) as u32),
                color,
            )? }
            .with_raw_metadata(resource.image.metadata())
            .with_hg_attributes(resource.image.hg_attributes().clone());
            let resource = self.scene.image_resources.get_mut(&handle).unwrap();
            resource.image = image;
            resource.updated = true;
            self.synchronize_list_resource(handle)
                .map_err(|_| native_state_error("resource fill list synchronization failed"))?;
            return Ok(NativeReturn::Continue);
        }
        let original = self
            .scene.image_resources
            .get(&handle)
            .ok_or_else(|| native_state_error("native image resource handle is invalid"))?
            .clone();
        if matches!(index, 713 | 723 | 726 | 727 | 730) && !original.has_source_layer {
            return Err(native_state_error(
                "image operation requires a resource with a source layer",
            ));
        }
        if self.transform_image_resource_layers(handle, index, arguments)? {
            return Ok(NativeReturn::Continue);
        }
        if index == 721 {
            return Ok(NativeReturn::Value(u32::from(original.uses_alpha)));
        }
        if index == 722 {
            let resource = self.scene.image_resources.get_mut(&handle).unwrap();
            resource.uses_alpha = read_u32(arguments, 4)? != 0;
            resource.updated = true;
            return Ok(NativeReturn::Continue);
        }
        if index == 724 {
            let values = original.attributes.get(&read_u32(arguments, 4)?).copied();
            let Some(values) = values else {
                return Ok(NativeReturn::Value(0));
            };
            for (address, value) in arguments[8..].chunks_exact(4).zip(values) {
                vm.write(
                    u32::from_le_bytes(address.try_into().unwrap()),
                    &value.to_le_bytes(),
                )?;
            }
            return Ok(NativeReturn::Value(1));
        }
        if index == 728 {
            self.scene.image_resources.get_mut(&handle).unwrap().auxiliary = read_u32(arguments, 4)?;
            return Ok(NativeReturn::Continue);
        }
        let mut image = original.image.clone();
        let mut metadata = image.metadata();
        match index {
            712 => {
                vm.write(read_u32(arguments, 4)?, &image.width().to_le_bytes())?;
                vm.write(read_u32(arguments, 8)?, &image.height().to_le_bytes())?;
                return Ok(NativeReturn::Continue);
            }
            713 => {
                image = adjust_rgb_frame(
                    &image,
                    [
                        read_u32(arguments, 4)?,
                        read_u32(arguments, 8)?,
                        read_u32(arguments, 12)?,
                    ],
                )?;
            }
            714 => {
                let canvas = image_manager::native_canvas_dimensions(&image);
                vm.write(
                    read_u32(arguments, 4)?,
                    &canvas[0].to_le_bytes(),
                )?;
                vm.write(
                    read_u32(arguments, 8)?,
                    &canvas[1].to_le_bytes(),
                )?;
                return Ok(NativeReturn::Continue);
            }
            715 => {
                vm.write(
                    read_u32(arguments, 4)?,
                    &(metadata.offset[0] as u32).to_le_bytes(),
                )?;
                vm.write(
                    read_u32(arguments, 8)?,
                    &(metadata.offset[1] as u32).to_le_bytes(),
                )?;
                return Ok(NativeReturn::Continue);
            }
            717 => {
                vm.write(
                    read_u32(arguments, 4)?,
                    &(original.geometry.base[0] as u32).to_le_bytes(),
                )?;
                vm.write(
                    read_u32(arguments, 8)?,
                    &(original.geometry.base[1] as u32).to_le_bytes(),
                )?;
                return Ok(NativeReturn::Value(1));
            }
            718 => metadata.canvas_size = [read_u32(arguments, 4)?, read_u32(arguments, 8)?],
            719 => {
                metadata.offset = [
                    read_u32(arguments, 4)? as i32,
                    read_u32(arguments, 8)? as i32,
                ]
            }
            720 => {
                metadata.base = [
                    read_u32(arguments, 4)? as i32,
                    read_u32(arguments, 8)? as i32,
                ]
            }
            723 => {
                let degrees = read_u32(arguments, 4)? as i32;
                image = image
                    .rotate_right_angle(degrees)
                    .map_err(|_| native_state_error("native 723 image rotation failed"))?
                    .ok_or_else(|| {
                        native_state_error("native 723 rotation angle is unsupported")
                    })?;
            }
            726 => image = blur_frame(&image, read_u32(arguments, 4)?, read_u32(arguments, 8)?)?,
            727 => {
                // docs/graphics.md:140: nonzero horizontal, zero vertical.
                image = if read_u32(arguments, 4)? != 0 {
                    image
                        .flip_horizontal()
                        .map_err(|_| native_state_error("native 727 image flip failed"))?
                } else {
                    image
                        .flip_vertical()
                        .map_err(|_| native_state_error("native 727 image flip failed"))?
                };
            }
            730 => {
                image = self.resize_image_canvas(
                    &image, [read_u32(arguments, 4)?, read_u32(arguments, 8)?],
                )?;
            }
            737 => {
                let filter = match read_u32(arguments, 4)? {
                    1 => FrameFilter::Mono,
                    2 => FrameFilter::Sepia,
                    3 => FrameFilter::Negative,
                    _ => return Ok(NativeReturn::Continue),
                };
                image = image
                    .apply_filter(filter)
                    .map_err(|_| native_state_error("native 737 image filter failed"))?
                    .with_raw_metadata(metadata);
            }
            _ => {}
        }
        if matches!(index, 718..=720) {
            // These setters store raw DWORDs. In particular a zero canvas
            // axis remains zero until a native canvas getter resolves it.
            image = image.with_raw_metadata(metadata);
        }
        let resource = self.scene.image_resources.get_mut(&handle).unwrap();
        resource.image = image;
        resource.updated = true;
        resource.uses_alpha = if matches!(index, 718..=720 | 730 | 737) {
            // Resampling preserves the native Alpha classification cache.
            original.uses_alpha
        } else { resource.image.has_alpha() };
        self.synchronize_list_resource(handle)
            .map_err(|_| native_state_error("resource list pixel synchronization failed"))?;
        Ok(if matches!(index, 718..=720) {
            NativeReturn::Value(1)
        } else {
            NativeReturn::Continue
        })
    }

    pub(super) fn motion_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        if index == 294 {
            let handle = self.allocate_handle();
            self.storage.motion_controllers
                .insert(handle, MotionControllerState::default());
            return Ok(NativeReturn::Value(handle));
        }

        if let Some(result) = self.legacy_utate_motion_properties_native(index, arguments, vm)? {
            return Ok(result);
        }

        let expected = match index {
            295 | 296 | 303 | 311 | 314 | 317 => 4,
            297 | 298 | 305 | 308 | 309 | 310 | 312 | 313 => 8,
            306 => 16,
            299..=302 => 40,
            304 => 28,
            388 => 16,
            315 | 316 if matches!(arguments.len(), 4 | 8) => arguments.len(),
            315 | 316 => {
                return Err(native_state_error(
                    "motion native argument byte count is invalid",
                ));
            }
            307 => 12,
            440 => 4,
            535 => 32,
            586 => 8,
            _ => {
                return Err(native_state_error(
                    "motion native index is outside the supported table",
                ));
            }
        };
        if arguments.len() != expected {
            return Err(native_state_error(
                "motion native argument byte count is invalid",
            ));
        }

        if matches!(index, 304 | 535) {
            return self.motion_start_native(index, arguments, vm);
        }
        if index == 388 {
            return self.motion_restore_native(arguments);
        }
        if matches!(index, 315..=317) {
            return self.motion_snapshot_native(index, arguments);
        }

        let handle = read_u32(arguments, 0)?;
        if matches!(index, 296 | 311 | 586) {
            self.trace_campanella_motion_controller(index, handle, vm);
        }
        let query = matches!(index, 307 | 309..=311);
        if handle == 0 {
            return Ok(if query {
                NativeReturn::Value(0)
            } else {
                NativeReturn::Continue
            });
        }

        if index == 295 {
            if self.storage.motion_controllers.remove(&handle).is_none() {
                return Err(native_state_error("motion controller handle is invalid"));
            }
            return Ok(NativeReturn::Continue);
        }

        let controller = self
            .storage.motion_controllers
            .get_mut(&handle)
            .ok_or_else(|| native_state_error("motion controller handle is invalid"))?;
        let mut args = [0_u32; 10];
        for (target, bytes) in args.iter_mut().zip(arguments.chunks_exact(4)) {
            *target = u32::from_le_bytes(bytes.try_into().unwrap());
        }

        match index {
            296 => controller.tasks.clear(),
            297 => {
                controller.tasks.remove(&args[1]);
            }
            298 => {
                let group = args[1] as i32;
                controller.tasks.retain(|_, task| task.group != group);
            }
            299 | 301 => {
                let properties = read_motion_properties(vm, &args[1..])?;
                if index == 299 {
                    controller.base_properties = properties;
                } else {
                    controller.properties = properties;
                }
            }
            300 | 302 => {
                let properties = if index == 300 {
                    controller.base_properties
                } else {
                    controller.properties
                };
                let mut outputs = Vec::new();
                for (group, (start, length)) in motion_property_groups().into_iter().enumerate() {
                    let address = args[group + 1];
                    if index == 302 && group == 8 && vm.read_u8(address).is_err() {
                        continue;
                    }
                    let bytes = properties[start..start + length]
                        .iter()
                        .flat_map(|value| value.to_le_bytes())
                        .collect::<Vec<_>>();
                    outputs.push((address, bytes));
                }
                for (address, bytes) in outputs {
                    vm.write(address, &bytes)?;
                }
            }
            303 => controller.base_properties = controller.properties,
            305 => {
                let task_id = args[1];
                let origin = args[2];
                for (id, task) in &mut controller.tasks {
                    if task_id == 0 || task_id == *id {
                        task.origin = origin;
                    }
                }
            }
            306 => {
                if let Some(task) = controller.tasks.get_mut(&args[1]) {
                    let count = usize::try_from(args[3]).unwrap_or(0).min(256);
                    let bytes = if count == 0 {
                        Vec::new()
                    } else {
                        vm.read(args[2], count * 4)?
                    };
                    task.parameters = [0; 256];
                    for (target, bytes) in task.parameters.iter_mut().zip(bytes.chunks_exact(4)) {
                        *target = u32::from_le_bytes(bytes.try_into().unwrap());
                    }
                }
            }
            307 => {
                let mut services = DesktopMotionServices {
                    random: self.execution.script_random,
                    events: self.observation.events,
                    frame: self.observation.frame,
                };
                return advance_motion_controller(controller, args[1], args[2] != 0,
                    false, &mut services, 10_000);
            }
            440 => {
                let mut services = DesktopMotionServices {
                    random: self.execution.script_random,
                    events: self.observation.events,
                    frame: self.observation.frame,
                };
                return advance_motion_controller(controller, u32::MAX, false,
                    true, &mut services, 10_000);
            }
            308 => controller.speed_bits = args[1],
            586 => controller.external_value = args[1],
            309 => {
                return Ok(NativeReturn::Value(
                    controller
                        .tasks
                        .get(&args[1])
                        .map_or(0, |task| task.running as u32),
                ));
            }
            310 | 311 => {
                let group = (index == 310).then_some(args[1] as i32);
                return Ok(NativeReturn::Value(u32::from(
                    controller.tasks.values().any(|task| {
                        group.is_none_or(|group| group == task.group) && task.running != 0
                    }),
                )));
            }
            312 => {
                if let Some(task) = controller.tasks.get_mut(&args[1]) {
                    task.finishing = 1;
                }
            }
            313 | 314 => {
                let group = (index == 313).then_some(args[1] as i32);
                for task in controller.tasks.values_mut() {
                    if group.is_none_or(|group| group == task.group) {
                        task.finishing = 1;
                    }
                }
            }
            _ => unreachable!("motion index was filtered above"),
        }
        Ok(NativeReturn::Continue)
    }

    pub(super) fn eval_script_expression(&mut self, source: &[u8], fallback: bool) -> cs2_script::Result<i32> {
        let mut local = std::mem::take(&mut self.data_services.tasks.expression_locals);
        local.resize(512, 0);
        local.fill(0);
        if let Some(locals) = self.current_local_values() {
            for (target, &source) in local.iter_mut().zip(locals) { *target = source as i32; }
        }
        let named = BTreeMap::new();
        let current = *self.execution.current_parameter as i32;
        let mut view = cs2_script::expression::ExpressionView::from_shared_words(
            self.execution.shared_values, &mut local, &named, current,
        );
        let value = if fallback {
            view.evaluate_fallback(source)
        } else {
            view.evaluate_kcs_parameter(source)
        };
        self.commit_expression_locals(&local);
        self.data_services.tasks.expression_locals = local;
        value
    }

    pub(super) fn integer_sequence_native(
        &mut self,
        vm: &mut Vm,
        source_address: u32,
        destination: u32,
        maximum: i32,
    ) -> cs2_script::Result<u32> {
        let Ok(first) = vm.read_u8(source_address) else { return Ok(0); };
        if vm.read_u8(destination).is_err() {
            return Ok(0);
        }
        if first != b'[' {
            if maximum <= 0 {
                return Ok(0);
            }
            let source = vm.read_string(source_address)?;
            if !source.is_ascii() {
                return Err(native_state_error(
                    "native 539 expression requires ASCII input",
                ));
            }
            let value = self.eval_script_expression(&source, true)?;
            vm.write(destination, &(value as u32).to_le_bytes())?;
            return Ok(1);
        }

        let mut scan = source_address.wrapping_add(1);
        loop {
            let byte = vm.read_u8(scan)?;
            if matches!(byte, 0 | b',') {
                break;
            }
            scan = scan.wrapping_add(1);
        }
        let mut cursor = source_address.wrapping_add(1);
        let mut written = 0_u32;
        if vm.read_u8(scan)? == b',' {
            while (written as i32) < maximum {
                let next = vm.read_u8(cursor)?;
                if matches!(next, 0 | b']') {
                    break;
                }
                let expression = read_native_expression(vm, &mut cursor, b",]")?;
                if !expression.is_ascii() {
                    return Err(native_state_error(
                        "native 539 expression requires ASCII input",
                    ));
                }
                let value = self.eval_script_expression(&expression, true)?;
                vm.write(
                    destination.wrapping_add(written.wrapping_mul(4)),
                    &(value as u32).to_le_bytes(),
                )?;
                written = written.wrapping_add(1);
                if vm.read_u8(cursor)? == b',' {
                    cursor = cursor.wrapping_add(1);
                } else {
                    break;
                }
            }
        } else {
            let first = read_native_expression(vm, &mut cursor, b"-]")?;
            if !first.is_ascii() {
                return Err(native_state_error(
                    "native 539 range expression requires ASCII input",
                ));
            }
            let mut value = self.eval_script_expression(&first, true)?;
            if vm.read_u8(cursor)? == b'-' {
                cursor = cursor.wrapping_add(1);
            }
            let last = read_native_expression(vm, &mut cursor, b"]")?;
            if !last.is_ascii() {
                return Err(native_state_error(
                    "native 539 range expression requires ASCII input",
                ));
            }
            let end = self.eval_script_expression(&last, true)?;
            while value <= end && (written as i32) < maximum {
                vm.write(
                    destination.wrapping_add(written.wrapping_mul(4)),
                    &(value as u32).to_le_bytes(),
                )?;
                written = written.wrapping_add(1);
                value = value.wrapping_add(1);
            }
        }
        Ok(written)
    }

    pub(super) fn word_offset_native(&mut self, vm: &Vm, address: u32, count: u32) -> cs2_script::Result<u32> {
        if count == 0 {
            return Ok(0);
        }
        let mut offset = 0_u32;
        for _ in 0..count {
            loop {
                let byte = vm.read_u8(address.wrapping_add(offset))?;
                if byte == 0 {
                    return Ok(u32::MAX);
                }
                if byte == b' ' {
                    break;
                }
                offset = offset.wrapping_add(1);
            }
            while vm.read_u8(address.wrapping_add(offset))? == b' ' {
                offset = offset.wrapping_add(1);
            }
        }
        Ok(offset)
    }

    pub(super) fn ordinary_motion_layout(&self) -> motion_vm::ExternalLayout {
        if matches!(self.css_task_sha().and_then(ReviewedEngine::from_sha256), Some(ReviewedEngine::Campanella | ReviewedEngine::Tsunaban))
        {
            motion_vm::ExternalLayout::Campanella
        } else {
            motion_vm::ExternalLayout::Default
        }
    }

    pub(super) fn motion_start_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let controller_handle = read_u32(arguments, 0)?;
        if controller_handle == 0 {
            return Ok(NativeReturn::Value(0));
        }
        if !self.storage.motion_controllers.contains_key(&controller_handle) {
            return Err(native_state_error("motion controller handle is invalid"));
        }

        let name_address = read_u32(arguments, 4)?;
        let mut name = expand_kcs_format(vm, &vm.read_string(name_address)?, 0)?;
        name.truncate(
            name.iter()
                .position(|&byte| byte == 0)
                .unwrap_or(name.len()),
        );
        if name.is_empty() {
            return Ok(NativeReturn::Value(0));
        }
        let decoded = ScriptTextEncoding::Cp932.decode(&name);
        let resolved_name = self.resources.category_names(b"mot", &decoded)
            .map_err(|_| native_state_error("motion resource category resolution failed"))?
            .into_iter().next().ok_or_else(|| native_state_error("motion category resolved no name"))?;
        let Some(candidate) = self.resources.resolve_mode_candidate(&resolved_name, cs2_runtime::resource_router::ResourceMode::LooseFirst)
            .map_err(|_| native_state_error("motion resource routing/read failed"))? else {
            return Ok(NativeReturn::Value(0));
        };
        let program = self.data_services.tasks.script_programs.load(self.resources, candidate,
            "motion resource routing/read failed")?;

        let parameter_count = usize::try_from(read_u32(arguments, 12)?)
            .unwrap_or(0)
            .min(256);
        let mut parameter_buffer = [0; 256 * 4];
        let parameter_bytes = &mut parameter_buffer[..parameter_count * 4];
        if !parameter_bytes.is_empty() {
            vm.read_into(read_u32(arguments, 8)?, parameter_bytes)?;
        }
        let mut parameters = [0_u32; 256];
        for (target, bytes) in parameters.iter_mut().zip(parameter_bytes.chunks_exact(4)) {
            *target = u32::from_le_bytes(bytes.try_into().unwrap());
        }

        let saved_data =
            if read_u32(arguments, 20)? != 0 && vm.read_u8(read_u32(arguments, 16)?).is_ok() {
                vm.read(
                    read_u32(arguments, 16)?,
                    usize::try_from(read_u32(arguments, 20)?).unwrap_or(0),
                )?
            } else {
                Vec::new()
            };
        let basename = resolved_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&resolved_name);
        let (name, _, invalid) = encoding_rs::SHIFT_JIS.encode(basename);
        if invalid { return Err(native_state_error("motion task basename is not representable in CP932")); }
        let name = name.into_owned();
        let group = read_u32(arguments, 24)? as i32;
        let flags = if index == 535 {
            read_u32(arguments, 28)?
        } else {
            0
        };
        let external_value = self
            .storage.motion_controllers
            .get(&controller_handle)
            .map_or(0, |controller| controller.external_value);
        let properties = self.storage.motion_controllers[&controller_handle].properties;
        let runner = motion_vm::MotionRunner::with_external_layout(
            motion_vm::MotionProgram::from_program(program)?,
            motion_vm::MotionStart {
                name: &name, parameters, external_value, properties,
                base_time: 0, saved_data: &saved_data, snapshot_flags: flags,
            },
            self.ordinary_motion_layout(),
        )?;
        let controller = self
            .storage.motion_controllers
            .get_mut(&controller_handle)
            .ok_or_else(|| native_state_error("motion controller handle is invalid"))?;
        let id = controller.next_task_id;
        controller.next_task_id = controller.next_task_id.saturating_add(1).max(1);
        controller.tasks.insert(
            id,
            MotionTaskState {
                name,
                group,
                parameters,
                saved_data,
                snapshot_flags: flags,
                external_value,
                origin: 0,
                elapsed: 0,
                running: 1,
                finishing: 0,
                runner,
            },
        );
        Ok(NativeReturn::Value(id))
    }

    pub(super) fn motion_restore_native(&mut self, arguments: &[u8]) -> cs2_script::Result<NativeReturn> {
        let container = read_u32(arguments, 0)?;
        if container == 0 {
            return Ok(NativeReturn::Value(0));
        }
        if arguments.len() != 16 {
            return Err(native_state_error(
                "native 388 requires exactly 16 argument bytes",
            ));
        }
        let record = read_u32(arguments, 4)?;
        let controller_handle = read_u32(arguments, 8)?;
        let now = read_u32(arguments, 12)?;
        let bytes = self
            .storage.css_handles
            .get(&container)
            .ok_or_else(|| native_state_error("native 388 CSS container handle is invalid"))?
            .record(record)
            .map(ToOwned::to_owned);
        let Some(bytes) = bytes else {
            return Ok(NativeReturn::Value(0));
        };
        if bytes.len() < 8 {
            return Err(native_state_error(
                "native 388 motion snapshot is truncated",
            ));
        }
        let total_size = snapshot_word(&bytes, 0)?;
        let count = snapshot_word(&bytes, 4)?;
        if total_size as usize > bytes.len() || total_size < 8 {
            return Err(native_state_error(
                "native 388 motion snapshot size is invalid",
            ));
        }
        if count > 1_000_000 {
            return Err(native_state_error(
                "native 388 motion snapshot record count exceeds the limit",
            ));
        }
        if controller_handle != 0 {
            if !self.storage.motion_controllers.contains_key(&controller_handle) {
                return Err(native_state_error("motion controller handle is invalid"));
            }
            self.storage.motion_controllers
                .get_mut(&controller_handle)
                .unwrap()
                .tasks
                .clear();
        }

        let snapshot_handle = self.allocate_handle();
        self.storage.motion_snapshots.insert(
            snapshot_handle,
            MotionSnapshotState {
                controller: controller_handle,
                size: bytes.len(),
                storage: bytes.clone(),
            },
        );

        let layout = self.ordinary_motion_layout();
        let mut offset = 8usize;
        for _ in 0..count {
            let record_size = snapshot_word(&bytes, offset)? as usize;
            if record_size == 0 {
                offset = offset
                    .checked_add(0x454)
                    .ok_or_else(|| native_state_error("native 388 record offset overflows"))?;
                continue;
            }
            if record_size < 0x454 {
                return Err(native_state_error(
                    "native 388 motion snapshot record is too small",
                ));
            }
            let end = offset
                .checked_add(record_size)
                .ok_or_else(|| native_state_error("native 388 record size overflows"))?;
            if end > total_size as usize || end > bytes.len() {
                return Err(native_state_error(
                    "native 388 motion snapshot record is truncated",
                ));
            }
            if controller_handle != 0 {
                let name = decode_motion_snapshot_name(&bytes[offset..end])?;
                if !name.is_empty() {
                    let group = snapshot_word(&bytes, offset + 0x44)? as i32;
                    let mut parameters = [0_u32; 256];
                    for (target, chunk) in parameters
                        .iter_mut()
                        .zip(bytes[offset + 0x48..offset + 0x448].chunks_exact(4))
                    {
                        *target = u32::from_le_bytes(chunk.try_into().unwrap());
                    }
                    let saved_length = snapshot_word(&bytes, offset + 0x448)? as usize;
                    let saved_start = offset + 0x454;
                    let saved_end = saved_start.checked_add(saved_length).ok_or_else(|| {
                        native_state_error("native 388 saved data size overflows")
                    })?;
                    if saved_end > end {
                        return Err(native_state_error(
                            "native 388 saved data exceeds record bounds",
                        ));
                    }
                    let snapshot_flags = snapshot_word(&bytes, offset + 0x450)?;
                    let delta = snapshot_word(&bytes, offset + 0x44c)?;
                    if let Some(program) = load_motion_program(self.resources,
                        &mut self.data_services.tasks.script_programs, &name)? {
                        let basename = name
                            .rsplit(|byte| matches!(*byte, b'/' | b'\\'))
                            .next()
                            .unwrap_or(&name)
                            .to_vec();
                        let controller =
                            self.storage.motion_controllers.get_mut(&controller_handle).unwrap();
                        let external_value = controller.external_value;
                        let saved_data = bytes[saved_start..saved_end].to_vec();
                        let runner = motion_vm::MotionRunner::with_external_layout(
                            motion_vm::MotionProgram::from_program(program)?,
                            motion_vm::MotionStart {
                                name: &basename, parameters, external_value,
                                properties: controller.properties, base_time: 0,
                                saved_data: &saved_data, snapshot_flags,
                            },
                            layout,
                        )?;
                        let id = controller.next_task_id;
                        controller.next_task_id = controller.next_task_id.saturating_add(1).max(1);
                        controller.tasks.insert(
                            id,
                            MotionTaskState {
                                name: basename,
                                group,
                                parameters,
                                saved_data,
                                snapshot_flags,
                                external_value,
                                origin: now.wrapping_sub(delta),
                                elapsed: 0,
                                running: 1,
                                finishing: 0,
                                runner,
                            },
                        );
                    }
                }
            }
            offset = end;
        }
        Ok(NativeReturn::Value(snapshot_handle))
    }

    pub(super) fn motion_snapshot_native(
        &mut self,
        index: u32,
        arguments: &[u8],
    ) -> cs2_script::Result<NativeReturn> {
        let handle = read_u32(arguments, 0)?;
        if index == 317 {
            if handle != 0 && self.storage.motion_snapshots.remove(&handle).is_none() {
                return Err(native_state_error("motion snapshot handle is invalid"));
            }
            return Ok(NativeReturn::Continue);
        }
        if handle == 0 {
            return Ok(NativeReturn::Value(0));
        }
        if index == 315 {
            let controller = self
                .storage.motion_controllers
                .get(&handle)
                .ok_or_else(|| native_state_error("motion controller handle is invalid"))?;
            let now = arguments
                .get(4..8)
                .map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
            let bytes = serialize_motion_snapshot(controller, now)?;
            let snapshot_handle = self.allocate_handle();
            self.storage.motion_snapshots.insert(
                snapshot_handle,
                MotionSnapshotState {
                    controller: handle,
                    size: bytes.len(),
                    storage: bytes,
                },
            );
            return Ok(NativeReturn::Value(snapshot_handle));
        }

        let (controller_handle, previous_capacity) = {
            let snapshot = self
                .storage.motion_snapshots
                .get(&handle)
                .ok_or_else(|| native_state_error("motion snapshot handle is invalid"))?;
            (snapshot.controller, snapshot.storage.len())
        };
        let controller = self
            .storage.motion_controllers
            .get(&controller_handle)
            .ok_or_else(|| native_state_error("motion controller handle is invalid"))?;
        let now = arguments
            .get(4..8)
            .map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
        let bytes = serialize_motion_snapshot(controller, now)?;
        let snapshot = self.storage.motion_snapshots.get_mut(&handle).unwrap();
        if bytes.len() > previous_capacity {
            snapshot.storage.resize(bytes.len(), 0);
        }
        snapshot.storage[..bytes.len()].copy_from_slice(&bytes);
        snapshot.size = bytes.len();
        Ok(NativeReturn::Value(1))
    }

    pub(super) fn cst_native(
        &mut self,
        index: u32,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        let handle = read_u32(arguments, 0)?;
        if handle == 0 {
            return Ok(match index {
                330 | 331 | 336 | 337 => NativeReturn::Continue,
                329 | 982 => NativeReturn::Value(u32::MAX),
                _ => NativeReturn::Value(0),
            });
        }
        let expected = match index {
            // Ordinary 332 queries by (context, name), with no value DWORD.
            // All three reference native-call TSVs record eight bytes.
            325 | 332 | 338 => 8,
            326 | 328 | 329 => 12,
            327 | 1037 | 336 | 337 => 16,
            1033 | 1038 => 20,
            330 | 331 | 608 | 982 => 4,
            333 => 16,
            334 | 335 => 20,
            _ => {
                return Err(native_state_error(
                    "CST native index is outside the supported table",
                ));
            }
        };
        if arguments.len() != expected {
            return Err(native_state_error(
                "CST native argument byte count is invalid",
            ));
        }
        if !self.storage.cst_contexts.contains_key(&handle) {
            return Err(native_state_error("CST context handle is invalid"));
        }
        if index == 325 {
            return self.load_cst_context(handle, read_u32(arguments, 4)?, vm);
        }
        if index == 338 {
            let context = &self.storage.cst_contexts[&handle];
            write_kcs_terminated(vm, read_u32(arguments, 4)?, &context.source_name, 1)?;
            return Ok(NativeReturn::Value(context.source_line));
        }
        if matches!(index, 327 | 1033 | 1037 | 1038) {
            return self.read_cst_record(index, arguments, vm);
        }
        if index == 982 {
            return Ok(NativeReturn::Value(
                self.storage.cst_contexts[&handle].history.len().wrapping_sub(1) as u32,
            ));
        }
        if index == 608 {
            return Ok(NativeReturn::Value(
                self.storage.cst_contexts[&handle].document.as_ref()
                    .map_or(u32::MAX, |document| document.inputs.len() as u32),
            ));
        }
        let context = self
            .storage.cst_contexts
            .get_mut(&handle)
            .ok_or_else(|| native_state_error("CST context handle is invalid"))?;
        match index {
            326 => {
                let input = read_u32(arguments, 4)? as i32;
                let record = read_u32(arguments, 8)? as i32;
                let value = context.document.as_ref().map_or(u32::MAX, |document| {
                    let kind = document.record_kind(input, record);
                    if self.data_services.story_trace && matches!(kind, 0x02 | 0x03)
                        && input >= 0 && record >= 0
                    {
                        if let Ok(absolute) = i32::try_from(document.inputs[input as usize].start + record as usize) {
                            context.story.observe_wait(self.observation.frame, kind, input, absolute);
                        }
                    }
                    kind
                });
                Ok(NativeReturn::Value(value))
            }
            328 | 329 | 332 => {
                let mut name = expand_kcs_format(vm, &vm.read_string(read_u32(arguments, 4)?)?, 0)?;
                normalize_cst_name(&mut name);
                if index != 332 && name.len() >= 32 {
                    return Err(native_state_error("CST registration name exceeds 31 bytes"));
                }
                if index == 332 {
                    let value = context
                        .registrations
                        .iter()
                        .find(|entry| cst_name_matches(&entry.name, &name))
                        .map_or(0, |entry| entry.value);
                    return Ok(NativeReturn::Value(value));
                }
                if name.is_empty() {
                    return Ok(NativeReturn::Value(if index == 328 { 1 } else { u32::MAX }));
                }
                let mut fixed_name = [0_u8; 32];
                fixed_name[..name.len()].copy_from_slice(&name);
                let value = read_u32(arguments, 8)?;
                if index == 328 {
                    if let Some(entry) = context
                        .registrations
                        .iter_mut()
                        .find(|entry| cst_name_matches(&entry.name, &name))
                    {
                        entry.value = entry.value.max(value);
                    } else {
                        context.registrations.push(CstRegistration {
                            name: fixed_name,
                            value,
                            attachments: Vec::new(),
                            data: Default::default(),
                        });
                    }
                    Ok(NativeReturn::Value(1))
                } else {
                    if let Some(entry) = context
                        .history
                        .last_mut()
                        .filter(|entry| cst_name_matches(&entry.name, &name))
                    {
                        entry.value = entry.value.max(value);
                    } else {
                        context.history.push(CstRegistration {
                            name: fixed_name,
                            value,
                            attachments: Vec::new(),
                            data: Default::default(),
                        });
                    }
                    Ok(NativeReturn::Value(context.history.len() as u32 - 1))
                }
            }
            330 => {
                context.registrations.clear();
                Ok(NativeReturn::Continue)
            }
            331 => {
                context.history.clear();
                Ok(NativeReturn::Continue)
            }
            333 => {
                let requested = read_u32(arguments, 4)? as usize;
                let selected = context
                    .history
                    .is_empty()
                    .then_some(0)
                    .or_else(|| Some(requested.min(context.history.len() - 1)));
                let (name, value) = selected
                    .and_then(|index| context.history.get(index))
                    .map_or((&[][..], u32::MAX), |entry| {
                        (trim_nul(&entry.name), entry.value)
                    });
                write_kcs_terminated(vm, read_u32(arguments, 8)?, name, 1)?;
                vm.write(read_u32(arguments, 12)?, &value.to_le_bytes())?;
                Ok(NativeReturn::Value(
                    selected
                        .filter(|index| context.history.get(*index).is_some())
                        .unwrap_or(u32::MAX as usize) as u32,
                ))
            }
            334 | 335 => {
                let requested = read_u32(arguments, 4)? as usize;
                let position = read_u32(arguments, 8)?;
                let id = read_u32(arguments, 12)?;
                let address = read_u32(arguments, 16)?;
                let selected = requested.min(context.history.len().saturating_sub(1));
                if index == 334 {
                    let value = vm.read_string(address)?;
                    let Some(entry) = context.history.get_mut(selected) else {
                        return Ok(NativeReturn::Value(0));
                    };
                    cst_detail_set(entry, position, id, &value);
                    Ok(NativeReturn::Value(1))
                } else {
                    let Some(entry) = context.history.get(selected) else {
                        return Ok(NativeReturn::Value(0));
                    };
                    if entry.attachments.is_empty() {
                        return Ok(NativeReturn::Value(0));
                    }
                    let value = cst_detail_get(entry, position, id)?;
                    write_kcs_terminated(vm, address, value.as_deref().unwrap_or_default(), 1)?;
                    Ok(NativeReturn::Value(u32::from(value.is_some())))
                }
            }
            336 | 337 => {
                let requested = read_u32(arguments, 4)? as usize;
                let position = read_u32(arguments, 8)?;
                let address = read_u32(arguments, 12)?;
                let input = vm.read_string(address)?;
                let mut output = Vec::new();
                let mut cursor = 0;
                while cursor < input.len() {
                    if let Some((consumed, id)) = cst_string_marker(&input[cursor..]) {
                        if index == 336 {
                            let selected = requested.min(context.history.len().saturating_sub(1));
                            if let (Some(entry), Some(value)) = (
                                context.history.get_mut(selected),
                                self.storage.string_values.get(&id),
                            ) {
                                cst_detail_set(entry, position, id, value);
                            }
                        } else {
                            let selected = requested.min(context.history.len().saturating_sub(1));
                            if let Some(entry) = context.history.get(selected) {
                                if let Some(value) = cst_detail_get(entry, position, id)? {
                                    output.extend_from_slice(&value);
                                }
                            }
                        }
                        cursor += consumed;
                    } else {
                        if index == 337 {
                            output.push(input[cursor]);
                        }
                        cursor += 1;
                    }
                    if output.len() > 64 * 1024 * 1024 {
                        return Err(native_state_error("CST detail expansion exceeds 64 MiB"));
                    }
                }
                if index == 337 {
                    write_kcs_terminated(vm, address, &output, 2)?;
                }
                Ok(NativeReturn::Continue)
            }
            _ => unreachable!("CST index was filtered above"),
        }
    }

}

impl LoggingHost<'_> {
    pub(super) fn apply_particle_parameters(&mut self, target: u32, parameters: [u8; 128]) -> cs2_script::Result<()> {
        if let Some(particle) = self.scene.particles.get_mut(&target) {
            particle.parameters = parameters;
            if let Some(runner) = particle.runner.as_mut() { runner.set_parameters(parameters)?; }
        }
        Ok(())
    }

    pub(super) fn apply_particle_command(
        &mut self,
        target: u32,
        command: u32,
        value: Option<u32>,
    ) -> cs2_script::Result<Option<u32>> {
        if command == 323 {
            self.release_particle_program(target);
            return Ok(None);
        }
        let Some(particle) = self.scene.particles.get_mut(&target) else { return Ok(None) };
        match command {
            321 => {
                if particle.external_draw != 0 && !particle.external_extent_bound {
                    return Err(particle_script_error("external particle has no real extent binding"));
                }
                if let Some(plugin) = particle.plugin.as_mut() {
                    let canvas = self.scene.canvas.as_ref().ok_or_else(|| particle_script_error("particle plugin start has no real canvas"))?;
                    let viewport = [canvas.width(), canvas.height()];
                    plugin.start(&particle.parameters, viewport, self.resources, self.execution.script_random)?;
                    particle.rendered = Some(std::sync::Arc::new(plugin.snapshot(particle.opacity)));
                } else {
                    let runner = particle.runner.as_mut().ok_or_else(||
                        particle_script_error("particle has no executable KCS/plugin program"))?;
                    runner.start()?;
                    particle.rendered = Some(std::sync::Arc::new(runner.render_snapshot()));
                }
                particle.enabled = true;
                particle.elapsed = 0;
                particle.points = super::ParticlePoints::Empty;
            }
            322 => {
                if let Some(runner) = particle.runner.as_mut() { runner.stop(); }
                if let Some(plugin) = particle.plugin.as_mut() { plugin.stop(); }
                particle.enabled = false;
                particle.points = super::ParticlePoints::Empty;
                particle.rendered = None;
            }
            324 => return Ok(Some(u32::from(particle.enabled))),
            326 => {
                let value = value.unwrap_or_default();
                particle.opacity = if (value as i32) < 255 { value } else { 256 };
                if let Some(runner) = particle.runner.as_mut() { runner.set_opacity(value); }
                if let Some(snapshot) = particle.rendered.as_mut() { std::sync::Arc::make_mut(snapshot).opacity = particle.opacity; }
            }
            327 => {
                let value = value.unwrap_or_default();
                particle.transform_source = if value == 0 { u32::MAX } else { value };
            }
            _ => {}
        }
        Ok(None)
    }

    pub(super) fn allocate_handle(&mut self) -> u32 {
        let handle = *self.storage.next_xml_handle;
        *self.storage.next_xml_handle = self.storage.next_xml_handle.saturating_add(1).max(1);
        handle
    }

    pub(crate) fn select_sound_group_channel(
        &mut self,
        group_key: u32,
        by_key: bool,
    ) -> cs2_script::Result<Option<u32>> {
        if self.media.sound_groups.is_empty() {
            return Err(audio_script_error(
                "native 936 sound groups are not configured",
            ));
        }
        let group = if by_key {
            self.media.sound_groups
                .iter()
                .find(|group| group.key == group_key)
        } else {
            self.media.sound_groups
                .iter()
                .filter(|group| group.id == 0)
                .min_by_key(|group| group.key)
        };
        let Some(group) = group else {
            return Ok(None);
        };
        let first = group.range[0].clamp(0, 64) as u32;
        let last = group.range[1].clamp(0, 64) as u32;
        if first > last || first >= 64 {
            return Ok(None);
        }
        let mut first_channel = None;
        for channel in first..=last.min(63) {
            if self.media.sound_channels.get(&channel).is_some_and(|state| state.pending_start.is_some()) {
                continue;
            }
            first_channel.get_or_insert(channel);
            let active = match self
                .media.sound_channels
                .get(&channel)
                .and_then(|state| state.handle)
            {
                Some(handle) => self
                    .media.audio_host
                    .is_active(handle)
                    .map_err(|_| audio_script_error("native 936 channel status query failed"))?,
                None => false,
            };
            if !active {
                if let Some(state) = self.media.sound_channels.get_mut(&channel) {
                    state.handle = None;
                    state.paused = false;
                }
                return Ok(Some(channel));
            }
        }
        Ok(first_channel)
    }


}
