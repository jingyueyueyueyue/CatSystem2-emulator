//! Frame scheduling and rendering keep explicit service boundaries.
use super::*;

impl HeadlessPlayer {
pub fn run_frames(&mut self, frames: u64, instruction_budget: usize) -> Result<()> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _gpu_session = gpu_raster::enter_context(&self.gpu_context);
        if instruction_budget == 0 {
            bail!("instruction budget must be greater than zero")
        }
        if self.data_services.host_pause.paused {
            // Keep an interrupted frame/VM continuation and the game's pause
            // state intact. Background audio-device failures still propagate.
            self.audio_host.poll().context("poll host-paused audio")?;
            self.trace_visual_progress();
            return Ok(());
        }
        let mut completed_frames = 0;
        self.fast_forward_preview_skipped = false;
        for _ in 0..frames {
            self.flush_scene_effect_feedback()?;
            // A graph native yields with its VM/task/frame continuation intact.
            // All LoggingHost and VM borrows have returned at this safe point.
            self.service_object_graph_request().context("service object graph transaction")?;
            if self.frame_phase == PlayerFramePhase::Start {
            if perf_detail::enabled() {
                self.visual_progress.frame_clock_sampled = self.data_services.top_clock.sampled;
            }
            self.audio_host.poll().context("poll asynchronous audio completions")?;
            if !self.audio_input_deferred {
                self.apply_pending_host_input().context("consume queued platform input")?;
            }
            self.sync_host_fast_forward().context("apply fast-forward resource policy")?;
            self.update_script_prefetch();
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            if !self.data_services.fast_forward {
                self.data_services.ordinary.stage_preloaded_model();
            }
            self.particle_frame_cursor = None;
            self.state.clock.frame = self.state.clock.frame.saturating_add(1);
            if self.data_services.top_clock.sampled == 0 {
                self.state.clock.elapsed_ticks = self.state.clock.elapsed_ticks.saturating_add(1);
            }
            let frame = self.state.clock.frame;
            self.begin_host_device_keys_frame().context("sample configured platform keys")?;
            self.advance_audio_repeats()?;
            if self.capture_script_evidence { self.events.push(LogicEvent {
                frame,
                kind: "logic-frame".into(),
                detail: "headless tick".into(),
            }); }
            self.frame_phase = PlayerFramePhase::Input;
            }
            if self.frame_phase == PlayerFramePhase::Input {
            let _timing = measure_host_phase(HostPhase::ScriptInput);
            let input_complete = self.advance_host_device_keys_scan(instruction_budget)
                .context("scan configured keys and finish input callbacks")?;
            if !input_complete {
                if !self.input_dispatch_waits_for_audio()? { continue; }
                self.audio_input_deferred = true;
                self.frame_phase = PlayerFramePhase::Children;
            } else {
            self.audio_input_deferred = false;
            let frame = self.state.clock.frame;
            self.dispatch_pending_task_input().context("route input to FES tasks")?;
            if let Some(cst) = self.cst.as_mut() {
                if cst.waiting {
                    if let Some(message) = self.pending_messages.pop_front() {
                        if cst.choices.is_some() {
                            cst.pending_choice = Some(message[1] as usize);
                        }
                        cst.resume();
                        if self.capture_script_evidence { self.events.push(LogicEvent {
                            frame,
                            kind: "cst-input".into(),
                            detail: format!("input={} message={message:?}", cst.input),
                        }); }
                    }
                }
                cst.advance(
                    frame,
                    &self.scan.resources,
                    &mut self.shared_values,
                    &mut self.cst_images,
                    &mut self.events,
                )?;
            }
            self.frame_phase = PlayerFramePhase::Children;
            }
            }
            let frame = self.state.clock.frame;
            let waiting_for_input = self.message_wait_address.is_some();
            if waiting_for_input && self.capture_script_evidence {
                self.events.push(LogicEvent {
                    frame,
                    kind: "input-wait".into(),
                    detail: format!(
                        "native 71 address={:#x}",
                        self.message_wait_address.unwrap()
                    ),
                });
            }
            if matches!(self.frame_phase, PlayerFramePhase::Children | PlayerFramePhase::Root) {
            let _timing = measure_host_phase(HostPhase::ScriptRoot);
            if self.vm.is_none() && self.data_services.tasks.fes.is_direct_entry(self.current_task_id)
                && self.frame_phase == PlayerFramePhase::Children
            {
                let root = self.current_task_id;
                let now = self.state.clock.elapsed_ticks as u32;
                if !self.with_host(|host| Ok(host.update_ordinary_children(root, now, 1, instruction_budget)?))? {
                    continue;
                }
                self.frame_phase = PlayerFramePhase::Fes;
            }
            if let Some(dispatch) = self.dispatch_root_frame(instruction_budget)? {
                let host_adapter::RootDispatchOutcome {
                    execution, message, consumed_message, audio_waiting: root_audio_waiting,
                    graph_request_pending,
                } = dispatch;
                if execution.is_ok() && graph_request_pending {
                    // Retry is a native event, not an instruction-budget
                    // result. Freeze this exact Root stage before consuming
                    // messages, advancing media or completing the frame.
                    continue;
                }
                if matches!(&execution, Ok(None)) {
                    self.events.push(LogicEvent {
                        frame, kind: "task-budget-yield".into(),
                        detail: format!("budget={instruction_budget}; retain frame time"),
                    });
                    continue;
                }
                let root_budget_yield = matches!(&execution, Ok(Some(cs2_script::ResumeStep::Yield)));
                if consumed_message {
                    self.pending_messages.pop_front();
                    if let Some(packet) = message {
                        self.events.push(LogicEvent { frame, kind: "message-resume".into(),
                            detail: format!("message={packet:?}") });
                        if self.pending_fes_events.is_empty()
                            && let Some(fes) = self.fes.as_mut()
                        {
                            fes.record_input(packet[0], Some(Point::new(
                                self.state.input.cursor_x, self.state.input.cursor_y)));
                        }
                    }
                }
                let vm = self.vm.as_mut().context("root dispatch lost its VM owner")?;
                if !vm.waiting_for_message() && !vm.has_pending_execution() {
                    self.message_wait_address = None;
                }
                let result = match execution {
                    Ok(Some(cs2_script::ResumeStep::Yield | cs2_script::ResumeStep::Paused)) => Step::Yield,
                    Ok(Some(cs2_script::ResumeStep::Completed { event, .. })) =>
                        event.map_or(Step::Halted, Step::Event),
                    Ok(None) => unreachable!("child budget yield handled before root dispatch"),
                    Err(error) => {
                        let instruction = vm
                            .program()
                            .and_then(|program| program.instruction_at(vm.instruction_pointer))
                            .map(|instruction| format!("opcode={:#04x}", instruction.opcode))
                            .unwrap_or_else(|| "opcode=unknown".to_string());
                        let previous = vm.program().and_then(|program| {
                            program
                                .instructions
                                .iter()
                                .rev()
                                .find(|instruction| instruction.offset < vm.instruction_pointer)
                        });
                        self.events.push(LogicEvent {
                            frame,
                            kind: "vm-error".into(),
                            detail: format!(
                                "pc={:#x} {instruction} prev={:?} sp={} base={} top={} frames={} {error}",
                                vm.instruction_pointer,
                                previous.map(|instruction| {
                                    (instruction.offset, instruction.opcode, instruction.operands.len())
                                }),
                                vm.stack_pointer(),
                                vm.frame_base(),
                                vm.frame_top(),
                                vm.frames().len()
                            ),
                        });
                        self.log.push(format!("KCS stopped: {error}"));
                        return Err(anyhow::anyhow!(error).context("execute KCS game task"));
                    }
                };
                if self.capture_script_evidence { match result {
                    Step::Yield => self.events.push(LogicEvent {
                        frame,
                        kind: "vm-yield".into(),
                        detail: format!("budget={instruction_budget}"),
                    }),
                    Step::Halted => self.events.push(LogicEvent {
                        frame,
                        kind: "vm-halted".into(),
                        detail: format!("pc={}", vm.instruction_pointer),
                    }),
                    Step::Event(event) => self.events.push(LogicEvent {
                        frame,
                        kind: "vm-event".into(),
                        detail: format!(
                            "native_index={} status={}",
                            event.native_index, event.status
                        ),
                    }),
                } }
                if self.capture_script_evidence {
                    self.state.script = ScriptState::from_vm(vm);
                    self.state.script.current_script = self.state.scene.current_script.clone();
                }
                if root_budget_yield && !root_audio_waiting {
                    continue;
                }
            }
            self.frame_phase = PlayerFramePhase::Fes;
            }
            if self.frame_phase == PlayerFramePhase::Fes {
            let _timing = measure_host_phase(HostPhase::ScriptFes);
            if self.data_services.tasks.fes.is_direct_entry(self.current_task_id) {
                let root = self.current_task_id;
                let now = self.state.clock.elapsed_ticks as u32;
                if !self.with_host(|host| Ok(host.advance_direct_fes_entry(root, now, instruction_budget)?
                    || host.task_waits_for_audio(root)))? {
                    continue;
                }
            } else if self.fes.is_some() {
                bail!("legacy FES entry is not installed in the full task driver");
            }
            self.frame_phase = PlayerFramePhase::Particles;
            }
            if self.frame_phase == PlayerFramePhase::Particles {
            if !self.update_particles(self.state.clock.elapsed_ticks, instruction_budget)? {
                continue;
            }
            for released in self.data_services.tasks.take_released_task_ids() {
                self.data_services.image_manager.cancel_image_load(released);
                self.with_host(|host| Ok(host.emote_release_task_hook(released)?))?;
                let channels = self.sound_channels.iter().filter_map(|(&channel, state)|
                    state.pending_start.as_ref().filter(|pending| pending.owner == released).map(|_| channel)).collect::<Vec<_>>();
                for channel in channels { self.with_host(|host| Ok(host.cancel_audio_channel_start(channel)?))?; }
                self.data_services.sound_async.cancelled.remove(&released);
                self.data_services.sound_async.loads.remove(&released);
                self.data_services.sound_async.task_loads.remove(&released);
                self.data_services.messages.release(released);
                self.data_services.message_device.release(released as i32);
                self.release_plane_state(released);
                let wrappers = self.data_services.image_wrapper_owners.iter()
                    .filter_map(|(&handle, &owner)| (owner == released).then_some(handle))
                    .collect::<Vec<_>>();
                for handle in wrappers {
                    self.image_handles.remove(&handle);
                    self.data_services.image_wrapper_owners.remove(&handle);
                    self.data_services.release_image_pixel_identity(handle);
                }
            }
            self.frame_phase = PlayerFramePhase::Messages;
            }
            if self.frame_phase == PlayerFramePhase::Messages {
            self.advance_message_objects().context("update message objects")?;
            self.frame_phase = PlayerFramePhase::Configuration;
            }
            if self.frame_phase == PlayerFramePhase::Configuration {
            {
                let _timing = measure_host_phase(HostPhase::Script);
                if !self.service_pending_root_dispatch(instruction_budget)? {
                    if !self.root_dispatch_waits_for_audio()? { continue; }
                    self.audio_configuration_deferred = true;
                    self.frame_phase = PlayerFramePhase::Render;
                }
            }
            if self.frame_phase == PlayerFramePhase::Configuration {
            if !self.finish_language_frame().context("refresh language and configuration")? {
                if !self.root_dispatch_waits_for_audio()? { continue; }
                self.audio_configuration_deferred = true;
            } else {
                self.audio_configuration_deferred = false;
            }
            self.frame_phase = PlayerFramePhase::Render;
            }
            }
            let retain_scene = !self.data_services.tasks.new_visible_list_sources.is_empty()
                && self.with_host(|host| Ok(host.retain_scene_during_list_setup()))?;
            let exact_scene = self.data_services.frame_capture.enabled != 0
                || self.data_services.tasks.render.has_composition();
            let fast_forward_preview = self.data_services.fast_forward && !exact_scene
                && self.movie_playbacks.is_empty();
            let preview_due = !fast_forward_preview || self.fast_forward_presented_at
                .is_none_or(|presented| presented.elapsed() >= host_pacing::TICK * 2);
            if !retain_scene && preview_due {
                #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
                let pose_ready = self.preflight_scene_emote_poses(exact_scene)?;
                #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
                let pose_ready = true;
                if pose_ready {
                    if self.render_scene().context("render logical scene")? {
                        self.capture_completed_frame();
                        if self.data_services.fast_forward {
                            self.fast_forward_presented_at = Some(std::time::Instant::now());
                        }
                    } else {
                        self.fast_forward_preview_skipped = true;
                    }
                } else if !fast_forward_preview {
                    // Keep the last complete canvas until a new or incompatible
                    // actor's first pose arrives. All earlier phases ran already.
                    break;
                } else {
                    self.fast_forward_preview_skipped = true;
                }
            } else if fast_forward_preview {
                self.fast_forward_preview_skipped = true;
            }
            self.commit_host_device_keys_frame();
            self.data_services.top_clock.sampled = self.data_services.top_clock.requested;
            self.frame_phase = PlayerFramePhase::Start;
            completed_frames += 1;
        }
        if self.capture_script_evidence {
            self.log.push(format!("ran {completed_frames} logical frame(s)"));
        }
        self.trace_visual_progress();
        Ok(())
    }
pub(super) fn advance_audio_repeats(&mut self) -> Result<()> {
        self.advance_sound_fades()?;
        let channels = self.sound_channels.keys().copied().collect::<Vec<_>>();
        for channel in channels {
            let Some(mut state) = self.sound_channels.remove(&channel) else {
                continue;
            };
            if state.pending_start.is_some() {
                self.sound_channels.insert(channel, state);
                continue;
            }
            let active = match state.handle {
                Some(handle) => match self.audio_host.is_active(handle) {
                    Ok(active) => active,
                    Err(error) => {
                        self.sound_channels.insert(channel, state);
                        return Err(error.into());
                    }
                },
                None => false,
            };
            if !active {
                state.handle = None;
                state.paused = false;
                if state.repeat_remaining > 0 {
                    if let Some(resource) = state.resource.clone() {
                        let category = self.with_host(|host| {
                            Ok(host.configured_sound_channel(&resource, state.task.is_speech))
                        })?;
                        match audio::play_loaded_audio(&mut self.audio_host, AudioRequest {
                            channel: category.unwrap_or_else(|| sound_audio_channel(&resource)),
                            resource,
                            volume: state.request_volume(),
                            pan: state.request_pan(),
                            looped: false,
                        }, state.prepared_audio.clone(), 0) {
                            Ok(playback) => {
                                state.handle = Some(playback.handle);
                                state.paused = false;
                                state.repeat_remaining -= 1;
                            }
                            Err(error) => {
                                self.sound_channels.insert(channel, state);
                                return Err(error.into());
                            }
                        }
                    } else {
                        state.repeat_remaining = 0;
                    }
                }
            }
            self.sound_channels.insert(channel, state);
        }
        Ok(())
    }
pub(super) fn dispatch_pending_task_input(&mut self) -> Result<()> {
        self.flush_control_inputs()?;
        self.synchronize_message_input_geometry();
        let point = Point::new(self.state.input.cursor_x, self.state.input.cursor_y);
        self.input_task.pointer_position = [point.x, point.y];
        if !self.host_pointer_motion_routed() {
            self.queue_control_pointer_motion(point)?;
        }
        let selected = self.with_host(|host| {
            Ok(host.execution.input_task.regions.iter()
                .find(|region| region.words[8] != 0 && region.contains([point.x, point.y])
                    && host.host_input_region_ready(region.id()))
                .map(|region| region.id()))
        })?;
        if !self.host_input_selection_routed() && selected != self.input_task.selected_region {
            if let Some(previous) = self.input_task.selected_region {
                // The typed picker drops disabled buttons without an UNFOCUS
                // callback. The fallback must not notify a stale selection.
                if !self.queue_control_region_focus(previous, false)?
                    && self.input_task.regions.iter().any(|region| {
                        region.id() == previous && region.words[8] != 0
                    })
                {
                    self.data_services.tasks.fes.queue_region_focus(previous, false)?;
                }
            }
            if let Some(current) = selected {
                if !self.queue_control_region_focus(current, true)? {
                    self.data_services.tasks.fes.queue_region_focus(current, true)?;
                }
            }
            self.synchronize_plane_pointer_selection(selected);
            self.input_task.selected_region = selected;
        }
        let count = self.pending_fes_events.len();
        for _ in 0..count {
            let Some(pending) = self.pending_fes_events.front().cloned() else { break };
            if pending.physical.as_ref().is_some_and(|event| {
                self.host_input_fallback_disposition(event)
                    != cs2_runtime::message_object::InputFallbackDisposition::Unrouted
            }) {
                self.pending_fes_events.pop_front();
                continue;
            }
            let event = pending.code;
            let target = if event == 4 {
                self.data_services.fes_controls.captured_region().or(selected)
            } else { selected };
            let routed = match target {
                Some(region) if self.queue_control_region_input(region, event, point)? => true,
                Some(region) => self.data_services.tasks.fes.queue_region_input(region, event, Some(point))?,
                None => false,
            };
            self.pending_fes_events.pop_front();
            if !routed && self.fes.is_some() {
                self.pending_fes_events.push_back(pending);
            }
        }
        self.flush_control_inputs()?;
        Ok(())
    }
pub(super) fn apply_media_settings(&mut self) -> Result<()> {
        let path = self.save_root.join("setup.xml");
        let disabled = match fs::read(&path) {
            Ok(bytes) => ConfigXml::parse_runtime(&bytes)
                .with_context(|| format!("parse movie settings {}", path.display()))?
                .integer(&[b"document", b"ETC", b"disablemovie"], 0) != 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        self.movie_host.set_enabled(!disabled);
        Ok(())
    }
/// Configuration hosts apply an already parsed user document. A missing
    /// disablemovie field resets the flag according to the platform contract.
    pub fn apply_platform_configuration(&mut self, document: &ConfigXml) -> Result<()> {
        let disabled = xml_integer(document, "document/ETC/disablemovie").unwrap_or(0) != 0;
        self.movie_host.set_enabled(!disabled);
        self.apply_message_settings_xml(document)?;
        self.with_host(|host| Ok(host.apply_legacy_sound_settings_xml(document)?))?;
        self.with_host(|host| host.apply_fes_user_document(document))?;
        self.data_services.configuration.apply_user(document);
        self.data_services.language.apply_user_config_xml(document);
        self.initialize_enabled_speech().context("apply speech provider configuration")?;
        Ok(())
    }
pub(super) fn update_particles(&mut self, frame: u64, _budget: usize) -> Result<bool> {
        // Execution belongs to kind16's task-tree body. This final pass only
        // publishes already committed frames and never resumes a particle VM.
        self.particle_snapshot = ParticleSnapshot {
            frame,
            objects: self.particles.len(),
            points: self
                .particles
                .values()
                .filter(|particle| particle.enabled)
                .flat_map(|particle| particle.points.iter().copied())
                .collect(),
        };
        Ok(true)
    }
}
