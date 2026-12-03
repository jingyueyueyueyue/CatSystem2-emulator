//! Borrow the same desktop services for platform-originated task commands.
//! This does not borrow/replace the root VM or synthesize script instructions.
use anyhow::Result;

use super::{HeadlessPlayer, LoggingHost, PlayerFramePhase};

/// Root execution owns the VM and frame cursor independently of the borrowed
/// platform services. No VM is taken out of its owner during a callback.
pub(super) struct RootDispatchBorrow<'a> {
    vm: &'a mut Option<cs2_script::Vm>,
    frame_phase: &'a mut PlayerFramePhase,
    pending_messages: &'a mut std::collections::VecDeque<[u32; 4]>,
    callback_waiting: bool,
}

pub(super) struct RootDispatchOutcome {
    pub(super) execution: cs2_script::Result<Option<cs2_script::ResumeStep>>,
    pub(super) message: Option<[u32; 4]>,
    pub(super) consumed_message: bool,
    pub(super) audio_waiting: bool,
    pub(super) graph_request_pending: bool,
}

impl HeadlessPlayer {
    /// The callback remains unacknowledged while its task awaits audio.
    /// Callers may advance unrelated tasks without advancing this cursor.
    pub(super) fn root_dispatch_waits_for_audio(&mut self) -> Result<bool> {
        let target = self.data_services.tasks.pending_root_dispatch()
            .map_or(self.current_task_id, |(target, _)| target);
        self.with_host(|host| Ok(host.task_waits_for_audio(target)))
    }

    pub(super) fn service_pending_root_dispatch(&mut self, budget: usize) -> Result<bool> {
        let Some((target, mut message)) = self.data_services.tasks.pending_root_dispatch() else {
            return Ok(true);
        };
        if target != self.current_task_id {
            anyhow::bail!("pending platform dispatch targets another external task");
        }
        let original = message;
        let result = self.with_host_and_dispatch(|host, dispatch| {
            let vm = dispatch.vm.as_mut()
                .ok_or_else(|| anyhow::anyhow!("pending root task dispatch has no loaded VM"))?;
            Ok(host.dispatch_external_task_message(vm, &mut message, budget)?)
        });
        match result? {
            Some(cs2_script::ResumeStep::Yield) => Ok(false),
            step => {
                self.data_services.tasks.complete_root_dispatch_step(target, original, message, step)?;
                Ok(true)
            }
        }
    }

    pub(super) fn with_host<T>(
        &mut self, call: impl FnOnce(&mut LoggingHost<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_host_and_dispatch(|host, _| call(host))
    }

    pub(super) fn dispatch_root_frame(&mut self, budget: usize) -> Result<Option<RootDispatchOutcome>> {
        if self.vm.is_none() { return Ok(None); }
        self.with_host_and_dispatch(|host, dispatch| {
            let Some(vm) = dispatch.vm.as_mut() else { return Ok(None); };
            let mut message = host.execution.message_wait_address
                .and_then(|_| dispatch.pending_messages.front().copied());
            let mut consumed_message = false;
            let execution = (|| -> cs2_script::Result<Option<cs2_script::ResumeStep>> {
                // Child clocks update before child bodies, then the root
                // body resumes. Continuations reuse this frame's time.
                let mut callback_waiting = dispatch.callback_waiting;
                if *dispatch.frame_phase == PlayerFramePhase::Children {
                    if let Some((target, mut packet)) = host.data_services.tasks.pending_root_dispatch() {
                        if target != host.execution.current_task_id {
                            return Err(crate::native_state_error("pending root message targets another external task"));
                        }
                        let original = packet;
                        match host.dispatch_external_task_message(vm, &mut packet, budget)? {
                            Some(cs2_script::ResumeStep::Yield) => {
                                if !host.task_waits_for_audio(target) { return Ok(None); }
                                callback_waiting = true;
                            }
                            step => host.data_services.tasks.complete_root_dispatch_step(target, original, packet, step)?,
                        }
                    }
                    let root = host.execution.current_task_id;
                    let now = host.execution.task_time;
                    if !host.update_ordinary_children(root, now, 1, budget)? { return Ok(None); }
                    *dispatch.frame_phase = PlayerFramePhase::Root;
                }
                if callback_waiting {
                    // Finish the parked invocation before sampling a later
                    // input/configuration callback behind it.
                    if vm.has_pending_ordinary_resume() {
                        return host.resume_external_task(vm, budget).map(Some);
                    }
                    return Ok(Some(cs2_script::ResumeStep::Yield));
                }
                dispatch.pending_messages.extend(
                    host.drain_root_task_messages_with_vm(host.execution.current_task_id, vm)?,
                );
                if message.is_none() && host.execution.message_wait_address.is_some() {
                    message = dispatch.pending_messages.front().copied();
                }
                if let Some(packet) = message.as_mut() {
                    if let Some(result) = host.dispatch_external_task_message(vm, packet, budget)? {
                        consumed_message = result != cs2_script::ResumeStep::Yield;
                        return Ok(Some(result));
                    }
                    consumed_message = true;
                }
                if vm.execution_mode() != 0 { *host.execution.message_wait_address = None; }
                host.resume_external_task(vm, budget).map(Some)
            })();
            Ok(Some(RootDispatchOutcome {
                execution, message, consumed_message,
                audio_waiting: host.task_waits_for_audio(host.execution.current_task_id) || dispatch.callback_waiting,
                graph_request_pending: host.data_services.tasks.object_graph_request_pending(),
            }))
        })
    }

    fn with_host_and_dispatch<T>(
        &mut self,
        call: impl FnOnce(&mut LoggingHost<'_>, &mut RootDispatchBorrow<'_>) -> Result<T>,
    ) -> Result<T> {
        self.flush_scene_effect_feedback()?;
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _gpu_session = super::gpu_raster::enter_context(&self.gpu_context);
        let back_buffer = self.scene_feedback_canvas();
        let mut dispatch = RootDispatchBorrow {
            vm: &mut self.vm,
            frame_phase: &mut self.frame_phase,
            pending_messages: &mut self.pending_messages,
            callback_waiting: self.audio_input_deferred || self.audio_configuration_deferred,
        };
        let mut host = LoggingHost {
            observation: crate::host_services::ObservationBorrow {
                events: &mut self.events,
                capture_script_evidence: self.capture_script_evidence,
                frame: self.state.clock.frame,
            },
            execution: crate::host_services::ExecutionBorrow {
                configured_shared_slots: self.configured_shared_slots,
                text_encoding: self.script_encoding,
                shared_values: &mut self.shared_values,
                current_parameter: &mut self.current_parameter,
                current_task_id: self.current_task_id,
                pointer_position: [self.state.input.cursor_x, self.state.input.cursor_y],
                task_time: self.state.clock.elapsed_ticks as u32,
                task_origin: 0,
                auto_select: self.auto_select,
                scene_animation_enabled: 1,
                fullscreen: 0,
                fullscreen_mw_pos: 0,
                next_task_id: &mut self.next_task_id,
                task_parents: &mut self.task_parents,
                input_task: &mut self.input_task,
                task_vms: &mut self.task_vms,
                message_wait_address: &mut self.message_wait_address,
                script_random: &mut self.script_random,
                menu_item_requests: &mut self.menu_item_requests,
                debug_mode: self.debug_mode,
                sound_config_enabled: self.sound_config_enabled,
            },
            storage: crate::host_services::StorageBorrow {
                xml_handles: &mut self.xml_handles,
                next_xml_handle: &mut self.next_xml_handle,
                script_replacements: &self.script_replacements,
                string_values: &mut self.string_values,
                backlogs: &mut self.backlogs,
                record_stacks: &mut self.record_stacks,
                system_config_blocks: &mut self.system_config_blocks,
                css_handles: &mut self.css_handles,
                integer_maps: &mut self.integer_maps,
                cst_contexts: &mut self.cst_contexts,
                motion_controllers: &mut self.motion_controllers,
                motion_snapshots: &mut self.motion_snapshots,
                save_root: &self.save_root,
            },
            scene: crate::host_services::SceneBorrow {
                scene_nodes: &mut self.scene_nodes,
                image_handles: &mut self.image_handles,
                image_resources: &mut self.image_resources,
                canvas: Some(&mut self.graphics_canvas),
                back_buffer: Some(&back_buffer),
                particles: &mut self.particles,
            },
            media: crate::host_services::MediaBorrow {
                audio_host: &mut self.audio_host,
                movie_host: Some(&mut self.movie_host),
                movie_playbacks: &mut self.movie_playbacks,
                movie_resources: &mut self.movie_resources,
                sound_channels: &mut self.sound_channels,
                sound_groups: &self.sound_groups,
                sound_config: &mut self.sound_config,
            },
            resources: &self.scan.resources,
            data_services: &mut self.data_services,
        };
        call(&mut host, &mut dispatch)
    }
}

#[cfg(test)]
mod async_callback_tests {
    use super::*;
    use crate::{PlayerFramePhase, SoundChannelState, sound_async};
    use cs2_runtime::{AudioChannel, AudioRequest, AudioStart};
    use cs2_script::{KcsProgram, Operand, Vm};

    #[test]
    fn root_dispatch_error_retains_vm_and_does_not_acknowledge_queued_input() {
        let directory = crate::tests::TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&directory.0, directory.0.join("profile")).unwrap();
        let mut code = vec![0x2b];
        for value in [0x3fff_ffff, 0] {
            let operand = Operand::immediate(value);
            code.push(operand.flags.bits());
            code.extend_from_slice(&operand.payload.to_le_bytes());
        }
        code.push(0x3b);
        let vm = Vm::from_program(KcsProgram::from_code(&code, vec![0; 256], 64).unwrap()).unwrap();
        player.data_services.tasks.set_factory_external(vm.external_binding());
        player.data_services.tasks.register_external_task(player.current_task_id, 0,
            &player.data_services.language.languages).unwrap();
        player.vm = Some(vm);
        player.frame_phase = PlayerFramePhase::Root;
        player.pending_messages.push_back([1, 2, 3, 4]);
        let outcome = player.dispatch_root_frame(16).unwrap().unwrap();
        assert!(outcome.execution.is_err());
        assert!(!outcome.consumed_message);
        assert!(player.vm.is_some());
        assert_eq!(player.pending_messages.front(), Some(&[1, 2, 3, 4]));
        assert_eq!(player.frame_phase, PlayerFramePhase::Root);
    }

    fn callback_player() -> (std::path::PathBuf, HeadlessPlayer, u32,
        std::sync::mpsc::Sender<cs2_runtime::RuntimeResult<()>>)
    {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("cs2-audio-callback-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut player = HeadlessPlayer::open_with_save_root(&directory, directory.join("profile")).unwrap();
        let mut code = Vec::new();
        for (opcode, values) in [(0x25, vec![0]), (0x2b, vec![71, 4]),
            (0x25, vec![6]), (0x25, vec![1]), (0x2b, vec![157, 8])]
        {
            code.push(opcode);
            for value in values {
                let operand = Operand::immediate(value);
                code.push(operand.flags.bits());
                code.extend_from_slice(&operand.payload.to_le_bytes());
            }
        }
        code.push(0x3b);
        let vm = Vm::from_program(KcsProgram::from_code(&code, vec![0; 256], 64).unwrap()).unwrap();
        player.data_services.tasks.set_factory_external(vm.external_binding());
        player.data_services.tasks.register_external_task(player.current_task_id, 0,
            &player.data_services.language.languages).unwrap();
        player.vm = Some(vm);
        assert!(player.advance_host_frame_with_retries(1000).unwrap());
        assert!(player.vm.as_ref().unwrap().waiting_for_message());
        let root = player.current_task_id;
        let sibling = player.with_host(|host| Ok(host.create_task_object(0, root, b"sibling", b"")?)).unwrap();
        let (completion, gate) = std::sync::mpsc::channel();
        let AudioStart::Pending(ticket) = player.audio_host.begin_test_pending_start(AudioRequest {
            channel: AudioChannel::SoundEffect, resource: "callback.ogg".into(),
            volume: 1.0, pan: 0.0, looped: false,
        }, gate).unwrap() else { panic!("test driver must remain pending"); };
        player.sound_channels.insert(6, SoundChannelState { resource: Some("callback.ogg".into()),
            pending_start: Some(sound_async::PendingSoundStart { started: std::time::Instant::now(), owner: root, index: 157,
                value: 1, configured: Some(AudioChannel::SoundEffect), transition: None,
                operation: sound_async::Operation::Start(ticket) }), ..Default::default() });
        assert!(!player.with_host(|host| Ok(host.send_fes_task_message(root, [2, 0, 0, 0])?)).unwrap());
        (directory, player, sibling, completion)
    }

    fn exercise_callback_wait(mut player: HeadlessPlayer, sibling: u32,
        completion: std::sync::mpsc::Sender<cs2_runtime::RuntimeResult<()>>, configuration: bool)
    {
        if configuration { player.frame_phase = PlayerFramePhase::Configuration; }
        let before = player.state.clock.frame;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        let mut completed = 0;
        let mut input_queued = false;
        while std::time::Instant::now() < deadline {
            assert!(player.advance_host_frame_with_retries(1000).unwrap(),
                "audio callback must leave room for complete animation frames");
            assert!(player.data_services.tasks.pending_root_dispatch().is_some());
            assert!(player.sound_channels[&6].handle.is_none());
            if player.audio_input_deferred {
                if !input_queued {
                    let sampled = player.data_services.messages.physical_buttons.clone();
                    player.apply_host_input(cs2_runtime::InputEvent::KeyDown(cs2_runtime::InputKey::Keyboard(13))).unwrap();
                    player.apply_host_input(cs2_runtime::InputEvent::KeyUp(cs2_runtime::InputKey::Keyboard(13))).unwrap();
                    assert_eq!(player.data_services.messages.physical_buttons, sampled);
                    input_queued = true;
                }
                assert_eq!(player.data_services.pending_host_input.len(), 2);
                assert!(!player.state.input.key_pressed(13));
            }
            completed += 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(completed > 5);
        assert!(player.state.clock.frame >= before + 5);
        let sibling_now = player.with_host(|host| Ok(host.data_services.tasks.task_clock(sibling).unwrap().current)).unwrap();
        assert_eq!(u64::from(sibling_now), player.state.clock.elapsed_ticks);
        completion.send(Ok(())).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while (player.data_services.tasks.pending_root_dispatch().is_some()
            || player.audio_input_deferred || player.audio_configuration_deferred)
            && std::time::Instant::now() < deadline
        {
            player.advance_host_frame_with_retries(1000).unwrap();
            std::thread::yield_now();
        }
        assert!(player.data_services.tasks.pending_root_dispatch().is_none());
        assert!(player.sound_channels[&6].handle.is_some());
        assert!(!player.audio_input_deferred);
        assert!(!player.audio_configuration_deferred);
        assert!(input_queued);
        assert_eq!(player.data_services.pending_host_input.len(), 2,
            "the completing callback must finish before later input is sampled");
        player.advance_host_frame_with_retries(1000).unwrap();
        assert!(player.data_services.pending_host_input.is_empty());
    }

    #[test]
    fn async_input_root_callback_keeps_sibling_frames_advancing_for_500ms() {
        let (directory, player, sibling, completion) = callback_player();
        exercise_callback_wait(player, sibling, completion, false);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn async_configuration_root_callback_keeps_sibling_frames_advancing_for_500ms() {
        let (directory, player, sibling, completion) = callback_player();
        exercise_callback_wait(player, sibling, completion, true);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
