
    use super::*;

    #[test]
    fn interactive_native_evidence_gate_preserves_results_and_errors() {
        let root = std::env::temp_dir().join(format!("cs2-native-evidence-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut player = HeadlessPlayer::open_with_save_root(&root, root.join("profile")).unwrap();
        player.capture_script_evidence = false;
        let mut vm = Vm::new();
        // A deterministic numeric native proves that disabling diagnostics
        // still dispatches the call and returns its actual value.
        let value = player.with_host(|host| Ok(host.call(319, &1.25_f32.to_bits().to_le_bytes(), &mut vm)?)).unwrap();
        assert!(matches!(value, NativeReturn::Value(1)));
        assert!(!player.events.iter().any(|event| event.kind == "native-call"));
        let failure = player.with_host(|host| Ok(host.call(u32::MAX, &[], &mut vm)?));
        assert!(failure.is_err(), "native errors must remain observable without evidence capture");
        assert!(!player.events.iter().any(|event| event.kind == "native-call"));
        player.capture_script_evidence = true;
        player.with_host(|host| Ok(host.call(319, &1.25_f32.to_bits().to_le_bytes(), &mut vm)?)).unwrap();
        let event = player.events.iter().find(|event| event.kind == "native-call").unwrap();
        assert_eq!(event.detail, "index=319 arguments=4 bytes [0000a03f]");
        drop(player);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn frame_work_budget_retains_real_kcs_invocation_and_tick() {
        let root = std::env::temp_dir().join(format!("cs2-native-budget-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut player = HeadlessPlayer::open_with_save_root(&root, root.join("profile")).unwrap();
        let mut code = vec![0x2b];
        for value in [0, 0] { let operand = cs2_script::Operand::immediate(value);
            code.push(operand.flags.bits()); code.extend_from_slice(&operand.payload.to_le_bytes()); }
        code.push(0x3b);
        let vm = Vm::from_program(KcsProgram::from_code(&code, vec![0; 64], 32).unwrap()).unwrap();
        player.data_services.tasks.register_external_task(player.current_task_id, 0, &player.data_services.language.languages).unwrap();
        player.vm = Some(vm);
        player.set_host_iteration_work_budget(Some(std::time::Duration::ZERO));
        assert!(!player.advance_host_frame_with_retries(1000).unwrap());
        assert_eq!(player.host_frame_retry_delay_ms(), 0);
        assert!(player.frame_in_progress(), "deadline must leave the invocation unfinished");
        assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 0);
        let tick = player.state.clock.elapsed_ticks;
        player.set_host_iteration_work_budget(None);
        assert!(player.advance_host_frame(1000).unwrap());
        assert_eq!(player.host_frame_retry_delay_ms(), 1);
        assert!(!player.frame_in_progress());
        assert_eq!(player.state.clock.elapsed_ticks, tick, "retry cannot consume another game tick");
        assert_eq!(player.events.iter().filter(|event| event.kind == "native-call" && event.detail.starts_with("index=0 ")).count(), 1);
        drop(player);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn visual_progress_reports_real_player_clock_and_hold_without_changing_ticks() {
        let root = std::env::temp_dir().join(format!("cs2-visual-clock-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut player = HeadlessPlayer::open_with_save_root(&root, root.join("profile")).unwrap();
        player.run_frames(1, 1000).unwrap();
        assert!(player.visual_progress.last.is_none(), "unprofiled frames must not create trace state");
        let (_, detail) = perf_detail::HostPerfDetails::capture(false, || player.run_frames(1, 1000).unwrap());
        let rows = detail.rows(91, player.state.clock.frame, 1);
        assert!(rows.contains("visual_clock session=91"), "{rows}");
        assert!(rows.contains("clock_sampled=0"), "{rows}");
        let (_, quiet) = perf_detail::HostPerfDetails::capture(false, || player.run_frames(1, 1000).unwrap());
        assert!(!quiet.rows(91, player.state.clock.frame, 2).contains("visual_clock"), "stable clocks must be rate limited");
        let tick = player.state.clock.elapsed_ticks;
        player.data_services.top_clock.sampled = 1;
        player.data_services.top_clock.requested = 1;
        let (_, detail) = perf_detail::HostPerfDetails::capture(false, || player.run_frames(1, 1000).unwrap());
        let rows = detail.rows(91, player.state.clock.frame, 2);
        assert!(rows.contains("clock_sampled=1"), "{rows}");
        assert!(rows.contains("tick_delta=1"), "{rows}");
        assert_eq!(player.state.clock.elapsed_ticks, tick);
        std::thread::sleep(std::time::Duration::from_millis(510));
        let (_, detail) = perf_detail::HostPerfDetails::capture(false, || player.run_frames(1, 1000).unwrap());
        let rows = detail.rows(91, player.state.clock.frame, 3);
        assert!(rows.contains("tick_delta=0"), "held game time needs a continuing wall-clock heartbeat: {rows}");
        drop(player);
        std::fs::remove_dir_all(root).unwrap();
    }
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn unchanged_stateless_planes_keep_the_completed_revision() -> Result<()> {
        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("profile"))?;
        player.capture_script_evidence = false;
        player.canvas = Canvas::new(8, 4)?;
        player.graphics_canvas = Canvas::new(8, 4)?;
        let mut plane = SceneNode::new(91, 2, 0, "foreground".into());
        plane.initialized = true;
        plane.visible = true;
        plane.size = [2.0, 4.0];
        plane.color = 0xffff_0000;
        player.scene_nodes.insert(plane.id, plane);

        assert!(player.render_scene()?);
        let revision = player.stable_frame_revision();
        assert!(revision.is_some());
        assert_eq!(player.canvas.pixel(0, 0)?, Color::rgb(255, 0, 0));
        let pixels = player.canvas.content_revision();
        assert!(player.render_scene()?);
        assert_eq!(player.stable_frame_revision(), revision);
        assert_eq!(player.canvas.content_revision(), pixels);

        player.scene_nodes.get_mut(&91).unwrap().position[0] = 4.0;
        assert!(player.render_scene()?);
        assert_ne!(player.stable_frame_revision(), revision);
        assert_eq!(player.canvas.pixel(0, 0)?, Color::rgb(0, 0, 0));
        assert_eq!(player.canvas.pixel(4, 0)?, Color::rgb(255, 0, 0));

        player.data_services.frame_capture.enabled = 1;
        assert!(player.render_scene()?);
        assert_eq!(player.stable_frame_revision(), None);
        Ok(())
    }

    #[cfg(all(windows, feature = "gpu-raster"))]
    #[test]
    fn scene_readback_failure_retains_completed_canvas_and_allows_next_frame() -> Result<()> {
        #[derive(Debug)]
        struct FailingReadback;

        impl cs2_renderer::CanvasReadback for FailingReadback {
            fn read_rgba(&self, output: &mut [u8]) -> bool {
                output.fill(99);
                false
            }

            fn as_any(&self) -> &dyn std::any::Any { self }
        }

        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("profile"))?;
        player.canvas = Canvas::new(2, 1)?;
        let completed = Color::rgb(10, 20, 30);
        player.canvas.clear(completed);
        player.scene_compositor.record_static(None, false);
        let revision = player.stable_frame_revision();

        let published = player.compose_scene_with_readback_recovery(|player| {
            player.canvas.set_deferred_device_pixels(std::sync::Arc::new(FailingReadback));
            player.scene_compositor.revision = None;
            Ok(())
        })?;
        assert!(!published);
        assert_eq!(player.canvas.pixel(0, 0)?, completed);
        assert_eq!(player.stable_frame_revision(), revision);

        let next = Color::rgb(40, 50, 60);
        assert!(player.compose_scene_with_readback_recovery(|player| {
            player.canvas.clear(next);
            Ok(())
        })?);
        assert_eq!(player.canvas.pixel(0, 0)?, next);
        Ok(())
    }

    #[test]
    fn scene_snapshot_preserves_feedback_depth_and_completed_capture() -> Result<()> {
        let temp = TempDir::new();
        let profile = temp.0.join("profile");
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, profile.clone())?;
        let size = [8, 4];
        player.canvas = Canvas::new(size[0], size[1])?;
        player.graphics_canvas = Canvas::new(size[0], size[1])?;
        let previous = Color::rgba(255, 0, 255, 255);
        let live = Color::rgba(0, 255, 0, 255);
        let foreground = Color::rgba(255, 255, 0, 255);
        player.graphics_canvas.clear(previous);

        let mut lower = SceneNode::new(90, 2, 0, "logical canvas".into());
        player.data_services.planes.initialize_list_plane(&mut lower, [4, 4]);
        player.data_services.planes.set_list_plane_visible(&mut lower, true);
        player.scene_nodes.insert(lower.id, lower);
        for (id, x, width, color) in [(91, 4., 4., 0xff00_00ff), (92, 6., 2., 0xffff_0000)] {
            let mut node = SceneNode::new(id, 2, 0, "foreground".into());
            node.position[0] = x;
            node.size = [width, 4.];
            node.color = color;
            node.visible = true;
            node.initialized = true;
            player.scene_nodes.insert(id, node);
        }
        player.render_scene()?;
        assert_eq!(player.canvas.pixel(1, 1)?, previous);
        assert_eq!(player.canvas.pixel(7, 1)?, Color::rgba(255, 0, 0, 255));

        player.graphics_canvas.clear(live);
        player.scene_nodes.get_mut(&92).unwrap().color = 0xffff_ff00;
        fs::create_dir_all(profile.join("capture"))?;
        let (effect, origin) = player.with_host(|host| {
            let id = host.create_task_object(38, 0, b"feedback", b"")?;
            let source = host.scene.back_buffer.context("previous completed frame")?;
            let source = RgbaFrame::from_rgba8(size[0], size[1], source.pixels().to_vec())?;
            host.data_services.tasks.render.replace_auxiliary_target(0, source)?;
            let mut vm = Vm::from_program(KcsProgram::from_code(&[0x3b], Vec::new(), 0)?)?;
            let record = [id, 0, 5000f32.to_bits(), 2].map(u32::to_le_bytes).concat();
            host.render_tasks_native(527, &record, &mut vm)?;
            host.render_tasks_native(528, &[id, 1].map(u32::to_le_bytes).concat(), &mut vm)?;
            let name = vm.allocate_region(b"capture\0")?;
            host.frame_capture_native(&[1, name, 0].map(u32::to_le_bytes).concat(), &vm)?;
            Ok((id, host.data_services.tasks.task_clock(id).unwrap().origin))
        })?;

        player.render_scene()?;
        assert_eq!(player.canvas.pixel(1, 1)?, previous);
        assert_eq!(player.canvas.pixel(7, 1)?, foreground);
        player.capture_completed_frame();
        assert_eq!(
            fs::read(profile.join("capture/capture_0000000000.bmp"))?,
            cs2_renderer::encode_capture_bmp(&player.canvas)?,
        );

        player.data_services.tasks.set_task_clock(effect, origin.wrapping_add(2))?;
        player.with_host(|host| {
            host.render_tasks_native(529, &effect.to_le_bytes(), &mut Vm::new())?;
            Ok(())
        })?;
        player.render_scene()?;
        assert_eq!(player.canvas.pixel(1, 1)?, live);
        assert_eq!(player.canvas.pixel(7, 1)?, foreground);
        player.capture_completed_frame();
        assert_eq!(player.data_services.frame_capture.next_index, 2);
        let completed = fs::read(profile.join("capture/capture_0000000001.bmp"))?;

        player.data_services.tasks.render = Default::default();
        player.render_scene()?;
        assert_eq!(completed, cs2_renderer::encode_capture_bmp(&player.canvas)?);
        Ok(())
    }

    fn gated_audio_player(channel_type: AudioChannel) -> (TempDir, HeadlessPlayer, std::sync::mpsc::Sender<cs2_runtime::RuntimeResult<()>>) {
        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("profile")).unwrap();
        let (completion, gate) = std::sync::mpsc::channel();
        let request = AudioRequest { channel: channel_type, resource: "mock.ogg".into(), volume: 1.0, pan: 0.0, looped: false };
        let cs2_runtime::AudioStart::Pending(ticket) = player.audio_host.begin_test_pending_start(request, gate).unwrap() else { panic!("driver must be pending"); };
        player.sound_channels.insert(6, SoundChannelState { resource: Some("mock.ogg".into()),
            pending_start: Some(sound_async::PendingSoundStart { started: std::time::Instant::now(), owner: player.current_task_id,
                index: 157, value: 1, configured: Some(channel_type), transition: None,
                operation: sound_async::Operation::Start(ticket) }), ..Default::default() });
        let mut code = Vec::new();
        for (opcode, operands) in [(0x25, vec![6]), (0x25, vec![1]), (0x2b, vec![157, 8])] {
            code.push(opcode);
            for value in operands {
                let operand = cs2_script::Operand::immediate(value);
                code.push(operand.flags.bits()); code.extend_from_slice(&operand.payload.to_le_bytes());
            }
        }
        code.push(0x3b);
        let vm = Vm::from_program(KcsProgram::from_code(&code, vec![0; 256], 64).unwrap()).unwrap();
        player.data_services.tasks.set_factory_external(vm.external_binding());
        player.data_services.tasks.register_external_task(player.current_task_id, 0, &player.data_services.language.languages).unwrap();
        player.vm = Some(vm);
        (temp, player, completion)
    }

    #[test]
    fn async_audio_wait_keeps_frames_and_script_order_until_completion() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::SoundEffect);
        let before = player.state.clock.frame;
        for _ in 0..5 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap(), "pending audio must not retain the entire frame");
            assert!(player.sound_channels[&6].handle.is_none());
            assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 12, "the next script opcode must not run early");
        }
        assert_eq!(player.state.clock.frame, before + 5);
        completion.send(Ok(())).unwrap();
        for _ in 0..100 {
            player.advance_host_frame_with_retries(1_000).unwrap();
            if player.sound_channels[&6].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&6].pending_start.is_none());
        assert!(player.sound_channels[&6].handle.is_some());
        assert!(player.vm.as_ref().unwrap().instruction_pointer > 12);
    }

    #[test]
    fn async_audio_half_second_driver_wait_keeps_submitting_frames() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::SoundEffect);
        let started = std::time::Instant::now();
        let driver = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            completion.send(Ok(())).unwrap();
        });
        let mut frames_while_pending = 0;
        let mut slowest_frame = std::time::Duration::ZERO;
        while player.sound_channels[&6].pending_start.is_some() {
            let tick = std::time::Instant::now();
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            slowest_frame = slowest_frame.max(tick.elapsed());
            if player.sound_channels[&6].pending_start.is_some() {
                frames_while_pending += 1;
                assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 12);
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(3));
            std::thread::yield_now();
        }
        driver.join().unwrap();
        assert!(frames_while_pending >= 3, "device confirmation must not serialize the rendering frame");
        eprintln!("async_audio_mock driver_delay_ms=500 completed_frames_while_pending={frames_while_pending} wall_us={} max_frame_us={}",
            started.elapsed().as_micros(), slowest_frame.as_micros());
    }

    #[test]
    fn async_audio_independent_tasks_complete_without_global_barrier() {
        let (_temp, mut player, root_completion) = gated_audio_player(AudioChannel::SoundEffect);
        let child = player.with_host(|host| Ok(host.create_unloaded_ordinary_task(0, b"")?)).unwrap();
        let mut code = player.vm.as_ref().unwrap().program().unwrap().code().to_vec();
        code[2..6].copy_from_slice(&7u32.to_le_bytes());
        player.register_task_vm(child, Vm::from_program(KcsProgram::from_code(&code, vec![0; 256], 64).unwrap()).unwrap()).unwrap();
        let (completion, gate) = std::sync::mpsc::channel();
        let request = AudioRequest { channel: AudioChannel::Voice, resource: "second.ogg".into(), volume: 1.0, pan: 0.0, looped: false };
        let cs2_runtime::AudioStart::Pending(ticket) = player.audio_host.begin_test_pending_start(request, gate).unwrap() else { panic!("pending driver"); };
        player.sound_channels.insert(7, SoundChannelState { resource: Some("second.ogg".into()),
            pending_start: Some(sound_async::PendingSoundStart { started: std::time::Instant::now(), owner: child,
                index: 157, value: 1, configured: Some(AudioChannel::Voice), transition: None,
                operation: sound_async::Operation::Start(ticket) }), ..Default::default() });
        for _ in 0..3 { assert!(player.advance_host_frame_with_retries(1_000).unwrap()); }
        assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 12);
        assert_eq!(player.task_vms[&child].instruction_pointer, 12);
        completion.send(Ok(())).unwrap();
        for _ in 0..100 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            if player.sound_channels[&7].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&7].handle.is_some());
        assert!(player.task_vms[&child].instruction_pointer > 12);
        assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 12, "unrelated root keeps its own pending native");
        let _ = root_completion.send(Ok(()));
    }

    #[test]
    fn async_audio_synchronous_sound_message_retains_its_dispatch_cursor() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::SoundEffect);
        let root = player.current_task_id;
        let sound = player.with_host(|host| Ok(host.create_task_object(13, root, b"sound", b"")?)).unwrap();
        let mut code = Vec::new();
        for value in [sound, 183, 6, 1] {
            let operand = cs2_script::Operand::immediate(value);
            code.push(0x25); code.push(operand.flags.bits()); code.extend_from_slice(&operand.payload.to_le_bytes());
        }
        code.push(0x2b);
        for value in [69, 16] {
            let operand = cs2_script::Operand::immediate(value);
            code.push(operand.flags.bits()); code.extend_from_slice(&operand.payload.to_le_bytes());
        }
        code.push(0x3b);
        player.vm = Some(Vm::from_program(KcsProgram::from_code(&code, vec![0; 256], 64).unwrap()).unwrap());
        for _ in 0..3 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 24);
        }
        completion.send(Ok(())).unwrap();
        for _ in 0..100 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            if player.sound_channels[&6].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&6].handle.is_some());
        assert!(player.vm.as_ref().unwrap().instruction_pointer > 24);
    }

    #[test]
    fn async_audio_linked_operation_waits_for_every_owned_channel() {
        let (_temp, mut player, first) = gated_audio_player(AudioChannel::SoundEffect);
        let (second, gate) = std::sync::mpsc::channel();
        let request = AudioRequest { channel: AudioChannel::SoundEffect, resource: "linked.ogg".into(), volume: 1.0, pan: 0.0, looped: false };
        let cs2_runtime::AudioStart::Pending(ticket) = player.audio_host.begin_test_pending_start(request, gate).unwrap() else { panic!("pending driver"); };
        player.sound_channels.insert(38, SoundChannelState { resource: Some("linked.ogg".into()),
            pending_start: Some(sound_async::PendingSoundStart { started: std::time::Instant::now(), owner: player.current_task_id,
                index: 157, value: 1, configured: Some(AudioChannel::SoundEffect), transition: None,
                operation: sound_async::Operation::Start(ticket) }), ..Default::default() });
        first.send(Ok(())).unwrap();
        for _ in 0..100 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            if player.sound_channels[&6].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&6].handle.is_some());
        assert!(player.sound_channels[&38].pending_start.is_some());
        assert_eq!(player.vm.as_ref().unwrap().instruction_pointer, 12, "the first completion must not acknowledge both channels");
        second.send(Ok(())).unwrap();
        for _ in 0..100 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            if player.sound_channels[&38].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&38].handle.is_some());
        assert!(player.vm.as_ref().unwrap().instruction_pointer > 12);
    }

    #[test]
    fn async_audio_resume_handles_an_endpoint_finishing_before_ack_consumption() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::SoundEffect);
        let ticket = match player.sound_channels[&6].pending_start.as_ref().unwrap().operation {
            sound_async::Operation::Start(ticket) => ticket, _ => unreachable!(),
        };
        completion.send(Ok(())).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let playback = loop {
            if let Some(playback) = player.audio_host.poll_play(ticket).unwrap() { break playback; }
            assert!(std::time::Instant::now() < deadline); std::thread::yield_now();
        };
        let cs2_runtime::AudioControl::Pending(resume) = player.audio_host.begin_pause(playback.handle, false).unwrap()
            else { panic!("pending resume"); };
        // The fake endpoint stays alive until Stop; this simulates it retiring
        // after accepting Resume but before the game consumes its reply.
        let cs2_runtime::AudioControl::Pending(retired) = player.audio_host.begin_stop(playback.handle).unwrap()
            else { panic!("pending retirement"); };
        {
            let state = player.sound_channels.get_mut(&6).unwrap();
            state.handle = Some(playback.handle);
            state.paused = true;
            state.pending_start.as_mut().unwrap().operation = sound_async::Operation::Resume(resume, 0);
        }
        for _ in 0..100 {
            assert!(player.advance_host_frame_with_retries(1_000).unwrap());
            if player.sound_channels[&6].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&6].pending_start.is_none());
        assert!(player.sound_channels[&6].handle.is_none());
        assert!(!player.sound_channels[&6].paused);
        assert!(player.vm.as_ref().unwrap().instruction_pointer > 12);
        player.audio_host.cancel_control(retired).unwrap();
    }

    #[test]
    fn async_audio_timeout_keeps_sound_effect_nonfatal() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::SoundEffect);
        assert!(player.advance_host_frame_with_retries(1_000).unwrap());
        completion.send(Err(RuntimeError::AudioStartTimeout("mock 500ms device startup".into()))).unwrap();
        for _ in 0..100 {
            player.advance_host_frame_with_retries(1_000).unwrap();
            if player.sound_channels[&6].pending_start.is_none() { break; }
            std::thread::yield_now();
        }
        assert!(player.sound_channels[&6].pending_start.is_none());
        assert!(player.sound_channels[&6].handle.is_none());
        assert!(player.vm.as_ref().unwrap().instruction_pointer > 12);
    }

    #[test]
    fn async_audio_timeout_preserves_voice_failure() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::Voice);
        assert!(player.advance_host_frame_with_retries(1_000).unwrap());
        completion.send(Err(RuntimeError::AudioStartTimeout("mock voice failure".into()))).unwrap();
        let mut failure = None;
        for _ in 0..100 {
            if let Err(error) = player.advance_host_frame_with_retries(1_000) { failure = Some(error); break; }
            std::thread::yield_now();
        }
        assert!(failure.unwrap().to_string().contains("KCS"));
    }

    #[test]
    fn async_audio_cancellation_does_not_reissue_start() {
        let (_temp, mut player, completion) = gated_audio_player(AudioChannel::SoundEffect);
        assert!(player.advance_host_frame_with_retries(1_000).unwrap());
        let owner = player.current_task_id;
        player.with_host(|host| Ok(host.cancel_audio_channel_start(6)?)).unwrap();
        assert!(player.data_services.sound_async.cancelled.contains(&owner));
        assert!(player.advance_host_frame_with_retries(1_000).unwrap());
        assert!(player.sound_channels[&6].pending_start.is_none());
        assert!(player.sound_channels[&6].handle.is_none());
        assert!(player.vm.as_ref().unwrap().instruction_pointer > 12);
        let _ = completion.send(Ok(()));
    }

    #[test]
    fn kanmi_native925_requires_verified_legacy_signature_and_arity() {
        let scratch = TempDir::new();
        let mut player =
            HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile")).unwrap();
        player.with_host(|host| {
            let mut vm = Vm::new();
            assert!(matches!(host.call(925, &[], &mut vm),
                Err(cs2_script::ScriptError::UnimplementedNativeCall { index: 925 })));
            assert_eq!(host.data_services.kanmi_native925_verified, Some(false));

            host.data_services.kanmi_native925_verified = Some(true);
            assert!(matches!(host.call(925, &[], &mut vm), Ok(NativeReturn::Value(0))));
            assert!(matches!(host.call(925, &[0; 4], &mut vm),
                Err(cs2_script::ScriptError::UnimplementedNativeCall { index: 925 })));
            assert!(matches!(host.call(909, &[], &mut vm),
                Err(cs2_script::ScriptError::UnimplementedNativeCall { index: 909 })));

            Ok(())
        }).unwrap();
    }

    pub(super) struct TempDir(pub(super) PathBuf);
    impl TempDir {
        pub(super) fn new() -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("cs2-desktop-{suffix}"));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn packed_cst(inputs: &[Vec<(u8, &[u8])>]) -> Vec<u8> {
        let records = inputs.iter().flatten().collect::<Vec<_>>();
        let record_table = inputs.len() * 8;
        let string_table = record_table + records.len() * 4;
        let mut strings = Vec::new();
        let mut offsets = Vec::with_capacity(records.len());
        for (kind, text) in records {
            offsets.push(strings.len() as u32);
            strings.extend_from_slice(&[1, *kind]);
            strings.extend_from_slice(text);
            strings.push(0);
        }

        let mut body = vec![0; 16 + string_table + strings.len()];
        let payload_length = (body.len() - 16) as u32;
        body[0..4].copy_from_slice(&payload_length.to_le_bytes());
        body[4..8].copy_from_slice(&(inputs.len() as u32).to_le_bytes());
        body[8..12].copy_from_slice(&(record_table as u32).to_le_bytes());
        body[12..16].copy_from_slice(&(string_table as u32).to_le_bytes());
        let mut input_start = 0u32;
        for (index, input) in inputs.iter().enumerate() {
            let offset = 16 + index * 8;
            body[offset..offset + 4].copy_from_slice(&(input.len() as u32).to_le_bytes());
            body[offset + 4..offset + 8].copy_from_slice(&input_start.to_le_bytes());
            input_start += input.len() as u32;
        }
        for (index, offset) in offsets.into_iter().enumerate() {
            let at = 16 + record_table + index * 4;
            body[at..at + 4].copy_from_slice(&offset.to_le_bytes());
        }
        body[16 + string_table..].copy_from_slice(&strings);

        let mut file = Vec::with_capacity(16 + body.len());
        file.extend_from_slice(b"CatScene");
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend_from_slice(&body);
        file
    }

    fn packed_cstl(name: &str, content: &str) -> Vec<u8> {
        fn ff(value: usize, output: &mut Vec<u8>) {
            let mut value = value;
            while value >= 255 {
                output.push(255);
                value -= 255;
            }
            output.push(value as u8);
        }
        fn string(value: &str, output: &mut Vec<u8>) {
            ff(value.len(), output);
            output.extend_from_slice(value.as_bytes());
        }

        let mut data = b"CSTL".to_vec();
        data.extend_from_slice(&0u32.to_le_bytes());
        ff(1, &mut data);
        string("zh", &mut data);
        ff(1, &mut data);
        string(name, &mut data);
        string(content, &mut data);
        data
    }

    #[test]
    fn async_backlog_import_preserves_order_limit_and_error_prefix() -> Result<()> {
        let root = TempDir::new();
        fs::create_dir(root.0.join("scene"))?;
        fs::write(root.0.join("startup.xml"), concat!(
            "<?xml version='1.0' encoding='UTF-8'?>",
            "<document><INT><int00><name>scene</name><int>scene.int</int>",
            "<dir>scene</dir><ext>cst</ext></int00></INT></document>"
        ))?;
        let mut history = Vec::new();
        for (index, line) in [b"first", b"again", b"third", b"fourx", b"fifth", b"sixth", b"error"]
            .into_iter().enumerate()
        {
            let name = format!("row{index}.cst");
            let mut encoded = packed_cst(&[vec![(0x20, line), (2, b"")]]);
            if index == 6 {
                encoded[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
            }
            fs::write(root.0.join("scene").join(&name), encoded)?;
            let mut field = [0; 32];
            field[..name.len()].copy_from_slice(name.as_bytes());
            history.push(CstRegistration {
                name: field, value: 2, attachments: Vec::new(), data: Default::default(),
            });
        }
        let mut player = HeadlessPlayer::open_with_save_root(&root.0, root.0.join("profile"))?;
        let compare = |player: &mut HeadlessPlayer, asynchronous: bool| -> Result<_> {
            let mut vm = Vm::new();
            vm.bind_external(vec![0; 4096])?;
            player.with_host(|host| {
                let NativeReturn::Value(context) = host.call(323, &[], &mut vm)? else {
                    anyhow::bail!("missing CST context");
                };
                host.storage.cst_contexts.get_mut(&context).unwrap().history = history.clone();
                let NativeReturn::Value(backlog) = host.call(696, &[], &mut vm)? else {
                    anyhow::bail!("missing backlog");
                };
                host.storage.backlogs.get_mut(&backlog).unwrap().set_limit(5);
                let args = [backlog, context, 0x8000_0000, 0x8000_0000]
                    .iter().flat_map(|value| value.to_le_bytes()).collect::<Vec<_>>();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut retries = 0;
                let failure = loop {
                    match host.call(699, &args, &mut vm) {
                        Ok(NativeReturn::Retry) => {
                            retries += 1;
                            anyhow::ensure!(std::time::Instant::now() < deadline, "history import stalled");
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Ok(result) => anyhow::bail!("expected bad scene failure, got {result:?}"),
                        Err(error) => break error.to_string(),
                    }
                };
                assert!(failure.contains("backlog CST resource is malformed"), "{failure}");
                assert!(if asynchronous { retries >= 2 } else { retries == 0 });
                assert!(host.data_services.backlog_imports.is_empty());
                let backlog = &host.storage.backlogs[&backlog];
                assert_eq!(backlog.sources().first().map(Vec::as_slice), Some(b"row2.cst".as_slice()));
                assert_eq!(backlog.sources().last().map(Vec::as_slice), Some(b"row5.cst".as_slice()));
                Ok(backlog.serialize()?)
            })
        };
        let synchronous = compare(&mut player, false)?;
        player.enable_host_async_images();
        assert_eq!(synchronous, compare(&mut player, true)?);
        Ok(())
    }

    fn write_scene_archive(path: &Path, entry: &[u8], data: &[u8]) -> Result<()> {
        let mut archive = vec![0; 80];
        archive[..8].copy_from_slice(b"KIF\0\x01\0\0\0");
        archive[8..8 + entry.len()].copy_from_slice(entry);
        archive[72..76].copy_from_slice(&80u32.to_le_bytes());
        archive[76..80].copy_from_slice(&u32::try_from(data.len())?.to_le_bytes());
        archive.extend_from_slice(data);
        fs::write(path, archive)?;
        Ok(())
    }

    fn setup_cst_preload_fixture(path: &Path, original: &[u8], translated: &[u8]) -> Result<()> {
        fs::create_dir(path.join("scene"))?;
        fs::write(path.join("startup.xml"), concat!(
            "<?xml version='1.0' encoding='UTF-8'?>",
            "<document><INT><int00><name>scene</name><int>scene.int</int>",
            "<dir>scene</dir><ext>cst</ext></int00></INT></document>"
        ))?;
        write_scene_archive(&path.join("scene.int"), b"opening.cst", original)?;
        fs::write(path.join("scene/opening.cst"), translated)?;
        Ok(())
    }

    #[test]
    fn cst_automatic_scene_binds_only_current_explicit_preloads_until_434() -> Result<()> {
        let root = TempDir::new();
        let path = &root.0;
        let original = packed_cst(&[vec![(0x20, b"\x82\xa0"), (0x20, b"archive only")]]);
        let translated = packed_cst(&[vec![(0x20, b"\xd6\xd0\xb9\xfa")]]);
        setup_cst_preload_fixture(path, &original, &translated)?;
        let mut player = HeadlessPlayer::open_with_save_root(path, path.join("profile"))?;
        let mut vm = Vm::new();
        vm.bind_external(vec![0; 4096])?;
        let scene_name = 0x8000_0100;
        let category = 0x8000_0200;
        vm.write(scene_name, b"opening.cst\0")?;
        vm.write(category, b"scene\0")?;
        let preload = [scene_name, category, 1].map(u32::to_le_bytes).concat();
        let name = "scene.int/opening.cst";
        let handle = player.with_host(|host| {
            let NativeReturn::Value(handle) = host.call(323, &[], &mut vm)? else {
                anyhow::bail!("missing CST context");
            };
            // Leave a speculative copy alive across 434 to exercise source matching.
            let window = [resource_preload::AheadRequest::Named(name.into())];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while host.data_services.ordinary.cached_resource_with_source(name).is_none() {
                host.data_services.ordinary.update_prefetch(host.resources, &window, &[]);
                anyhow::ensure!(std::time::Instant::now() < deadline, "scene read-ahead stalled");
                std::thread::yield_now();
            }
            assert!(host.data_services.ordinary.explicit_preload(name).is_none());
            host.call(435, &preload, &mut vm)?;
            host.call(436, &[], &mut vm)?;
            let cached = host.data_services.ordinary.explicit_preload(name).context("missing explicit preload")?;
            assert_eq!(cached.bytes.as_slice(), translated);
            Ok(handle)
        })?;

        let router = player.scan.resources.resource_router().unwrap().clone();
        let mut archive_only = router.clone();
        let prefix: Vec<_> = "scene.int".encode_utf16().collect();
        for slot in archive_only.slots.iter_mut().filter(|slot| slot.prefix == prefix) {
            slot.loose_enabled = false;
        }
        player.scan.resources.set_resource_router(archive_only)?;
        let load = [handle, scene_name].map(u32::to_le_bytes).concat();
        player.with_host(|host| {
            let routed = host.resources.resolve(name)?.context("missing archive fallback")?.clone();
            assert_ne!(host.data_services.ordinary.explicit_preload(name).unwrap().source, routed);
            assert_eq!(host.call(325, &load, &mut vm)?, NativeReturn::Value(1));
            assert_eq!(host.storage.cst_contexts[&handle].encoding, ScriptTextEncoding::Gbk);
            host.call(434, &[], &mut vm)?;
            assert!(host.data_services.ordinary.explicit_preload(name).is_none());
            assert_eq!(host.data_services.ordinary.cached_resource(name), Some(translated.as_slice()));
            assert_eq!(host.call(325, &load, &mut vm)?, NativeReturn::Value(1));
            let context = &host.storage.cst_contexts[&handle];
            assert_eq!(context.encoding, ScriptTextEncoding::Cp932);
            assert_eq!(context.document.as_ref().unwrap().records[0].text.as_slice(), b"\x82\xa0");

            // Only the stale loose file fits. A budget miss must leave demand routing intact.
            assert!(translated.len() < original.len());
            host.data_services.ordinary.set_preload_budgets(translated.len(), 0, 0, 1024, 0);
            host.call(435, &preload, &mut vm)?;
            host.call(436, &[], &mut vm)?;
            assert!(host.data_services.ordinary.explicit_preload(name).is_none());
            assert_eq!(host.data_services.ordinary.cached_resource(name), Some(translated.as_slice()));
            let (_, scene) = host.cst_resource_with_source(b"scene", b"opening")?.context("missing demand scene")?;
            assert_eq!(scene.source, routed);
            assert_eq!(scene.bytes.as_slice(), original);

            host.call(434, &[], &mut vm)?;
            host.data_services.ordinary.set_preload_budgets(original.len(), 0, 0, 1024, 0);
            host.call(435, &preload, &mut vm)?;
            host.call(436, &[], &mut vm)?;
            let rebound = host.data_services.ordinary.explicit_preload(name).context("missing rebound preload")?;
            assert_eq!(rebound.source, routed);
            assert_eq!(rebound.bytes.as_slice(), original);
            assert_eq!(host.call(325, &load, &mut vm)?, NativeReturn::Value(1));
            assert_eq!(host.storage.cst_contexts[&handle].encoding, ScriptTextEncoding::Cp932);
            host.call(434, &[], &mut vm)?;
            Ok(())
        })?;

        player.scan.resources.set_resource_router(router)?;
        player.with_host(|host| {
            host.call(435, &preload, &mut vm)?;
            host.call(436, &[], &mut vm)?;
            assert!(host.data_services.ordinary.explicit_preload(name).is_some());
            let replaced = packed_cst(&[vec![(0x20, b"replacement with a different length")]]);
            fs::write(path.join("scene/opening.cst"), &replaced)?;
            assert!(host.data_services.ordinary.explicit_preload(name).is_none());
            let (_, scene) = host.cst_resource(b"scene", b"opening")?.context("missing replacement")?;
            assert_eq!(scene, replaced);
            Ok(())
        })
    }

    #[test]
    fn cst_language_modes_choose_valid_scenes_with_preload() -> Result<()> {
        use cs2_runtime::resource_router::GameLanguage;

        let root = TempDir::new();
        let path = &root.0;
        let original = packed_cst(&[vec![(0x20, b"\x82\xa0")]]);
        let update = packed_cst(&[vec![(0x20, b"\x82\xa2")]]);
        let translated = packed_cst(&[vec![(0x20, b"\xd6\xd0\xb9\xfa")]]);
        let original_text = packed_cst(&[vec![(0x20, b"\x82\xa0\x82\xa2")]]);
        let bad_text = packed_cst(&[vec![(0x20, b"\x81")]]);
        let bad_command = packed_cst(&[vec![(0x20, b"valid text"), (0x30, b"\x81")]]);
        let bad_container = b"CatScene\0\0";
        setup_cst_preload_fixture(path, &original, &translated)?;
        write_scene_archive(&path.join("update01.int"), b"official.cst", &update)?;
        fs::write(path.join("scene/official.cst"), &translated)?;
        fs::write(path.join("scene/extra.cst"), &original_text)?;

        for language in [GameLanguage::Automatic, GameLanguage::Japanese, GameLanguage::Localized] {
            let mut player = HeadlessPlayer::open_with_game_language(path, path.join("profile"), language)?;
            player.with_host(|host| {
                let mut vm = Vm::new();
                vm.bind_external(vec![0; 4096])?;
                let scene_name = 0x8000_0100u32;
                let category = 0x8000_0200u32;
                vm.write(scene_name, b"opening.cst\0")?;
                vm.write(category, b"scene\0")?;
                let preload_args = [scene_name, category, 1].map(u32::to_le_bytes).concat();
                host.call(435, &preload_args, &mut vm)?;
                host.call(436, &[], &mut vm)?;
                let cached = host.data_services.ordinary.cached_resource_with_source("scene.int/opening.cst")
                    .context("expected preloaded scene")?;
                assert_eq!(cached.bytes.as_slice(), translated);

                let expected = if language == GameLanguage::Japanese { &original } else { &translated };
                for name in [b"opening".as_slice(), b"scene.int/opening.cst"] {
                    let (_, scene) = host.cst_resource_with_source(b"scene", name)?.context("scene is missing")?;
                    assert_eq!(scene.bytes.as_slice(), expected.as_slice());
                    assert_eq!(host.cst_scene_encoding_override(&scene), (language != GameLanguage::Japanese)
                        .then_some(ScriptTextEncoding::Gbk));
                }
                for (name, expected) in [
                    (b"official.cst".as_slice(), &update),
                    (b"extra.cst", &original_text),
                    (b"scene\\extra.cst", &original_text),
                ] {
                    let (_, scene) = host.cst_resource_with_source(b"scene", name)?.context("scene is missing")?;
                    assert_eq!(scene.bytes.as_slice(), expected.as_slice());
                    assert_eq!(host.cst_scene_encoding_override(&scene), None);
                }
                Ok(())
            })?;
        }

        for (invalid_loose, invalid_archive) in [
            (bad_container.as_slice(), bad_container.as_slice()),
            (bad_text.as_slice(), bad_command.as_slice()),
        ] {
            fs::write(path.join("scene/opening.cst"), invalid_loose)?;
            fs::write(path.join("scene/opening.cstl"), b"broken table")?;
            write_scene_archive(&path.join("translation.int"), b"official.cst", invalid_archive)?;
            fs::write(path.join("cs2-localization.json"),
                br#"{"patches":[{"archive":"translation.int","scene_encoding":"gbk"}]}"#)?;
            let mut player = HeadlessPlayer::open_with_save_root(path, path.join("profile"))?;
            player.with_host(|host| {
                let mut vm = Vm::new();
                vm.bind_external(vec![0; 4096])?;
                let scene_name = 0x8000_0100u32;
                let category = 0x8000_0200u32;
                vm.write(scene_name, b"opening.cst\0")?;
                vm.write(category, b"scene\0")?;
                let preload_args = [scene_name, category, 1].map(u32::to_le_bytes).concat();
                host.call(435, &preload_args, &mut vm)?;
                host.call(436, &[], &mut vm)?;
                let cached = host.data_services.ordinary.cached_resource_with_source("scene.int/opening.cst")
                    .context("expected preloaded scene")?;
                assert_eq!(cached.bytes.as_slice(), invalid_loose);
                for (name, expected) in [(b"opening.cst".as_slice(), &original), (b"official.cst", &update)] {
                    let (_, scene) = host.cst_resource(b"scene", name)?.context("fallback is missing")?;
                    assert_eq!(&scene, expected);
                }
                let NativeReturn::Value(handle) = host.call(323, &[], &mut vm)? else {
                    anyhow::bail!("native 323 did not return a CST handle");
                };
                let args = [handle, scene_name].map(u32::to_le_bytes).concat();
                assert_eq!(host.call(325, &args, &mut vm)?, NativeReturn::Value(1));
                assert!(host.storage.cst_contexts[&handle].localization.is_none());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn cst_table_current_and_legacy_formats_round_trip() {
        let mut name = [0; 32];
        name[..4].copy_from_slice(b"slot");
        let entry = CstRegistration {
            name,
            value: 0xfedc_ba98,
            attachments: vec![[0x5a; 72]],
            data: b"extra-state".to_vec().into(),
        };
        let current = serialize_cst_table(std::slice::from_ref(&entry), true).unwrap();
        assert_eq!(parse_cst_table(&current).unwrap(), [entry.clone()]);

        let without_data = serialize_cst_table(std::slice::from_ref(&entry), false).unwrap();
        let mut expected = entry.clone();
        expected.data = Default::default();
        assert_eq!(parse_cst_table(&without_data).unwrap(), [expected]);

        let mut legacy = Vec::new();
        legacy.extend_from_slice(&entry.name);
        legacy.extend_from_slice(&entry.value.to_le_bytes());
        legacy.extend_from_slice(&(entry.attachments.len() as u32).to_le_bytes());
        legacy.extend_from_slice(&entry.attachments[0]);
        let parsed_legacy = parse_cst_table(&legacy).unwrap();
        assert_eq!(parsed_legacy[0].name, entry.name);
        assert_eq!(parsed_legacy[0].value, entry.value);
        assert_eq!(parsed_legacy[0].attachments, entry.attachments);
        assert!(parsed_legacy[0].data.is_empty());
    }

    #[test]
    fn css_save_files_round_trip_outside_game_root() {
        let temp = TempDir::new();
        let save_root = temp.0.join("profile").join("save");
        let mut file = CssFile::new(0x1234);
        file.append(0x55, b"saved payload").unwrap();
        write_save_css(&save_root, "save0001.dat", &file.to_css().unwrap()).unwrap();
        let loaded = CssFile::parse(&read_save_css(&save_root, "save0001.dat").unwrap()).unwrap();
        assert_eq!(loaded.record(0x55), Some(b"saved payload".as_slice()));
        assert!(save_path(&save_root, "../outside.dat").is_err());
    }

    #[test]
    fn css_native_read_recovers_after_a_truncated_slot() -> Result<()> {
        let temp = TempDir::new();
        let save_root = temp.0.join("save");
        fs::create_dir(&save_root)?;
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, &save_root)?;
        let program = cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 0)?;
        let mut vm = Vm::from_program(program)?;
        let filename = vm.allocate_region(b"save0001.dat\0")?.to_le_bytes();
        let path = save_root.join("save0001.dat");
        fs::write(&path, b"CSS\0")?;
        let read = |player: &mut HeadlessPlayer, vm: &mut Vm| {
            player.with_host(|host| Ok(host.call(247, &filename, vm)?))
        };

        assert_eq!(read(&mut player, &mut vm)?, NativeReturn::Value(0));
        assert!(player.events().iter().any(|event| event.kind == "save-file-error"
            && event.detail.starts_with("native247 \"save0001.dat\":")));
        assert_eq!(fs::read(&path)?, b"CSS\0");

        let mut file = CssFile::new(7);
        file.append(9, b"saved payload")?;
        write_save_css(&save_root, "save0001.dat", &file.to_css()?)?;
        let NativeReturn::Value(handle) = read(&mut player, &mut vm)? else {
            anyhow::bail!("native 247 did not return a CSS handle");
        };
        assert_eq!(player.css_handles[&handle].record(9), Some(b"saved payload".as_slice()));
        Ok(())
    }

    #[test]
    fn synchronous_task_message_can_copy_from_and_to_its_live_caller() {
        fn native_instruction(code: &mut Vec<u8>, opcode: u8, operands: &[u32]) {
            code.push(opcode);
            for &value in operands {
                let operand = cs2_script::Operand::immediate(value);
                code.push(operand.flags.bits());
                code.extend_from_slice(&operand.payload.to_le_bytes());
            }
        }

        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("profile"))
            .unwrap();
        let receiver = player.with_host(|host| Ok(host.create_unloaded_ordinary_task(0, b"")?))
            .unwrap();
        let mut receiver_code = Vec::new();
        for index in [72, 73] {
            let target_address = if index == 72 { 40 } else { 44 };
            for value in [0, target_address, 4, 48] {
                native_instruction(&mut receiver_code, 0x25, &[value]);
            }
            native_instruction(&mut receiver_code, 0x2b, &[index, 16]);
        }
        receiver_code.push(0x3b);
        let mut receiver_vm = Vm::from_program(
            KcsProgram::from_code(&receiver_code, vec![0; 64], 64).unwrap(),
        ).unwrap();
        receiver_vm.wait_for_message(0).unwrap();
        player.register_task_vm(receiver, receiver_vm).unwrap();

        let mut caller_code = Vec::new();
        for value in [receiver, 12, 0, 40] {
            native_instruction(&mut caller_code, 0x25, &[value]);
        }
        native_instruction(&mut caller_code, 0x2b, &[69, 16]);
        caller_code.push(0x3b);
        let mut caller_vm = Vm::from_program(
            KcsProgram::from_code(&caller_code, vec![0; 64], 64).unwrap(),
        ).unwrap();
        caller_vm.write(40, b"live").unwrap();
        player.with_host(|host| {
            assert_eq!(caller_vm.run(host, 64)?, cs2_script::Step::Halted);
            assert!(host.data_services.tasks.synchronous_callers.is_empty());
            Ok(())
        }).unwrap();
        assert_eq!(caller_vm.read(44, 4).unwrap(), b"live");
        assert_eq!(player.unregister_task_vm(receiver).unwrap().read(48, 4).unwrap(), b"live");
    }

    #[test]
    fn cst_context_natives_save_and_restore_history_data() {
        let temp = TempDir::new();
        let resources = ResourceIndex::scan(&temp.0).unwrap();
        let mut events = Vec::new();
        let mut xml_handles = BTreeMap::new();
        let mut next_xml_handle = 1;
        let mut shared_values = Vec::new();
        let mut current_parameter = 0;
        let mut string_values = BTreeMap::new();
        let mut next_task_id = 1;
        let mut task_parents = native_tasks::TaskParentLinks::default();
        let mut scene_nodes = BTreeMap::new();
        let mut image_handles = BTreeMap::new();
        let script_replacements = BTreeMap::new();
        let mut particles = BTreeMap::new();
        let mut css_handles = BTreeMap::new();
        let mut integer_maps = BTreeMap::new();
        let mut cst_contexts = BTreeMap::new();
        let mut motion_controllers = BTreeMap::new();
        let mut motion_snapshots = BTreeMap::new();
        let mut message_wait_address = None;
        let mut audio_host =
            DesktopAudioHost::new(|_| Err(RuntimeError::Host("unexpected audio resolution".into())));
        let mut sound_channels = BTreeMap::new();
        let mut script_random = ScriptRandom::default();
        let mut vm = Vm::new();
        let mut host = LoggingHost {
            observation: crate::host_services::ObservationBorrow {
                events: &mut events,
                capture_script_evidence: true,
                frame: 0,
            },
            execution: crate::host_services::ExecutionBorrow {
                configured_shared_slots: 0,
                text_encoding: ScriptTextEncoding::Cp932,
                shared_values: &mut shared_values,
                current_parameter: &mut current_parameter,
                current_task_id: 0,
                pointer_position: [0, 0],
                task_time: 0,
                task_origin: 0,
                auto_select: 0,
                scene_animation_enabled: 1,
                fullscreen: 0,
                fullscreen_mw_pos: 0,
                next_task_id: &mut next_task_id,
                task_parents: &mut task_parents,
                input_task: &mut DesktopInputTask::default(),
                task_vms: &mut BTreeMap::new(),
                message_wait_address: &mut message_wait_address,
                script_random: &mut script_random,
                menu_item_requests: &mut Vec::new(),
                debug_mode: 0,
                sound_config_enabled: 0,
            },
            storage: crate::host_services::StorageBorrow {
                xml_handles: &mut xml_handles,
                next_xml_handle: &mut next_xml_handle,
                script_replacements: &script_replacements,
                string_values: &mut string_values,
                backlogs: &mut BTreeMap::new(),
                record_stacks: &mut BTreeMap::new(),
                system_config_blocks: &mut [vec![0; 5628], vec![0; 72], vec![0; 32], vec![0; 12]],
                css_handles: &mut css_handles,
                integer_maps: &mut integer_maps,
                cst_contexts: &mut cst_contexts,
                motion_controllers: &mut motion_controllers,
                motion_snapshots: &mut motion_snapshots,
                save_root: &temp.0.join("save"),
            },
            scene: crate::host_services::SceneBorrow {
                scene_nodes: &mut scene_nodes,
                image_handles: &mut image_handles,
                image_resources: &mut BTreeMap::new(),
                canvas: None,
                back_buffer: None,
                particles: &mut particles,
            },
            media: crate::host_services::MediaBorrow {
                audio_host: &mut audio_host,
                movie_host: None,
                movie_playbacks: &mut BTreeMap::new(),
                movie_resources: &mut BTreeMap::new(),
                sound_channels: &mut sound_channels,
                sound_groups: &[],
                sound_config: &mut DesktopSoundConfig::default(),
            },
            resources: &resources,
            data_services: &mut data_services::DataServices::default(),
        };

        let context = match host.call(323, &[], &mut vm).unwrap() {
            NativeReturn::Value(handle) => handle,
            result => panic!("unexpected CST context creation result: {result:?}"),
        };
        let container = match host.call(238, &7u32.to_le_bytes(), &mut vm).unwrap() {
            NativeReturn::Value(handle) => handle,
            result => panic!("unexpected CSS creation result: {result:?}"),
        };
        let mut name = [0; 32];
        name[..4].copy_from_slice(b"test");
        host.storage.cst_contexts
            .get_mut(&context)
            .unwrap()
            .registrations
            .push(CstRegistration {
                name,
                value: 42,
                attachments: vec![[0x33; 72]],
                data: b"payload".to_vec().into(),
            });

        let mut save_args = Vec::new();
        for word in [container, 99, context, 0, 1] {
            save_args.extend_from_slice(&word.to_le_bytes());
        }
        assert_eq!(
            host.call(385, &save_args, &mut vm).unwrap(),
            NativeReturn::Value(1)
        );
        host.storage.cst_contexts
            .get_mut(&context)
            .unwrap()
            .registrations
            .clear();
        let mut load_args = Vec::new();
        for word in [container, 99, context, 0] {
            load_args.extend_from_slice(&word.to_le_bytes());
        }
        // Registration data restoration dereferences the absent second
        // original input block. Diagnose it without changing the table.
        assert!(host.call(386, &load_args, &mut vm).is_err());
        assert!(host.storage.cst_contexts[&context].registrations.is_empty());
        load_args[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            host.call(386, &load_args, &mut vm).unwrap(),
            NativeReturn::Value(1)
        );
        let restored = &host.storage.cst_contexts.get(&context).unwrap().history[0];
        assert_eq!(restored.value, 42);
        assert_eq!(restored.attachments, vec![[0x33; 72]]);
        assert_eq!(restored.data.wire_bytes().as_ref(), b"payload");

        let legacy_args: Vec<u8> = [container, 100, context, 1]
            .into_iter().flat_map(u32::to_le_bytes).collect();
        assert_eq!(host.call(385, &legacy_args, &mut vm).unwrap(), NativeReturn::Value(1));
        let legacy = host.storage.css_handles[&container].record(100).unwrap();
        assert_eq!(legacy.len(), 40 + 72);
        assert_eq!(&legacy[32..40], &[42, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(&legacy[40..], &[0x33; 72]);
        assert_eq!(host.call(386, &legacy_args, &mut vm).unwrap(), NativeReturn::Value(1));
        assert!(host.storage.cst_contexts[&context].history[0].data.is_empty());

        let empty_args: Vec<u8> = [container, 101, context, 0]
            .into_iter().flat_map(u32::to_le_bytes).collect();
        assert_eq!(host.call(385, &empty_args, &mut vm).unwrap(), NativeReturn::Value(1));
        assert_eq!(host.storage.css_handles[&container].record(101), Some(&[][..]));
        let mut clear_history_args = empty_args;
        clear_history_args[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(host.call(386, &clear_history_args, &mut vm).unwrap(), NativeReturn::Value(1));
        assert!(host.storage.cst_contexts[&context].history.is_empty());
    }

    #[test]
    fn pointer_messages_follow_the_scaled_logical_canvas_and_reject_invalid_viewports() {
        assert_eq!(
            pointer_message(2, Some([400.0, 300.0]), 800, 600),
            Some([2, 400, 300, 0])
        );
        assert_eq!(
            pointer_message(3, Some([800.0, 450.0]), 1600, 900),
            Some([3, 400, 300, 0])
        );
        assert_eq!(
            pointer_message(2, Some([1599.0, 899.0]), 1600, 900),
            None
        );
        assert_eq!(pointer_message(2, Some([1399.0, 899.0]), 1600, 900),
            Some([2, 799, 599, 0]));
        assert_eq!(pointer_message(2, None, 800, 600), None);
        assert_eq!(pointer_message(2, Some([0.0, 0.0]), 0, 600), None);
        assert_eq!(pointer_message(2, Some([800.0, 10.0]), 800, 600), None);
        assert_eq!(pointer_message(2, Some([f64::NAN, 10.0]), 800, 600), None);
    }

    #[test]
    fn kcs_string_compare_uses_signed_bytes_and_case_sensitive_ordering() {
        assert_eq!(compare_kcs_strings(b"apple", b"apple"), 0);
        assert_eq!(compare_kcs_strings(b"apple", b"Apple"), 32);
        assert_eq!(compare_kcs_strings(b"ab", b"abc"), -99);
        assert_eq!(compare_kcs_strings(&[0x80], &[0x7f]), -255);
    }

    #[test]
    fn native_1063_maps_cp932_extensions_and_preserves_output_when_too_large() {
        let program = KcsProgram::from_code(&[0x3b], vec![0; 4096], 0).unwrap();
        let mut vm = Vm::from_program(program).unwrap();
        vm.write(64, &[0x80, 0xa0, 0xfd, 0xfe, 0xff, 0]).unwrap();
        vm.write(96, &[0x82, 0]).unwrap();
        let mut short_source = vec![b'A'; 255];
        short_source.push(0);
        vm.write(128, &short_source).unwrap();
        let mut long_source = vec![b'A'; 256];
        long_source.push(0);
        vm.write(2400, &long_source).unwrap();
        assert_eq!(vm.read_string(128).unwrap().len(), 255);
        assert_eq!(vm.read_string(2400).unwrap().len(), 256);
        vm.write(1024, &[0x5a; 256]).unwrap();
        vm.write(1600, &[0x5a; 256]).unwrap();

        let make_arguments =
            |target: u32, source: u32| [target.to_le_bytes(), source.to_le_bytes()].concat();
        assert_eq!(
            cp932_utf8_native(&mut vm, &make_arguments(512, 64)).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(
            vm.read_string(512).unwrap(),
            "\u{80}\u{f8f0}\u{f8f1}\u{f8f2}\u{f8f3}".as_bytes()
        );
        assert_eq!(
            cp932_utf8_native(&mut vm, &make_arguments(768, 96)).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(vm.read_string(768).unwrap(), "\u{30fb}".as_bytes());

        assert_eq!(
            cp932_utf8_native(&mut vm, &make_arguments(1024, 128)).unwrap(),
            NativeReturn::Continue
        );
        let mut expected = vec![b'A'; 255];
        expected.push(0);
        assert_eq!(vm.read(1024, 256).unwrap(), expected);

        assert_eq!(vm.read(1600, 4).unwrap(), vec![0x5a; 4]);
        assert_eq!(cp932_to_utf8(&vm.read_string(2400).unwrap()).len(), 256);
        assert_eq!(
            cp932_utf8_native(&mut vm, &make_arguments(1600, 2400)).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(vm.read(1600, 256).unwrap(), vec![0x5a; 256]);
        assert!(
            cp932_utf8_native(&mut vm, &make_arguments(0, 64)[..7]).is_err(),
            "native 1063 requires exactly two DWORD arguments"
        );
    }

    #[test]
    fn cst_next_transfers_to_a_resource_scene() {
        let temp = TempDir::new();
        fs::write(
            temp.0.join("main.cst"),
            packed_cst(&[vec![(0x30, b"next second.cst")]]),
        )
        .unwrap();
        fs::write(
            temp.0.join("second.cst"),
            packed_cst(&[vec![(0x21, b"Speaker"), (0x20, b"Message")]]),
        )
        .unwrap();

        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        player.load_entry("main.cst").unwrap();
        player.run_frames(2, 10_000).unwrap();
        assert!(player.events().iter().any(|event| {
            event.kind == "cst-scene-transfer" && event.detail.contains("second.cst")
        }));
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "cst-speaker" && event.detail.contains("Speaker"))
        );
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "cst-message" && event.detail.contains("Message"))
        );
        assert!(
            player
                .frame_snapshot().unwrap()
                .rgba()
                .chunks_exact(4)
                .any(|pixel| pixel[..3] != [0, 0, 0])
        );
    }

    #[test]
    fn cst_call_and_return_restore_the_calling_scene() {
        let temp = TempDir::new();
        fs::write(
            temp.0.join("main.cst"),
            packed_cst(&[vec![(0x30, b"call child.cst"), (0x20, b"After return")]]),
        )
        .unwrap();
        fs::write(
            temp.0.join("child.cst"),
            packed_cst(&[vec![(0x30, b"return")]]),
        )
        .unwrap();

        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        player.load_entry("main.cst").unwrap();
        player.run_frames(1, 10_000).unwrap();
        assert!(
            player.events().iter().any(|event| {
                event.kind == "cst-scene-transfer" && event.detail.contains("call")
            })
        );
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "cst-return")
        );
        assert!(
            player.events().iter().any(|event| {
                event.kind == "cst-message" && event.detail.contains("After return")
            })
        );
    }

    #[test]
    fn cst_assignments_conditions_and_string_references_execute() {
        let temp = TempDir::new();
        let resources = ResourceIndex::scan(&temp.0).unwrap();
        let document = CstDocument {
            records: vec![
                cs2_script::CstRecord {
                    kind: 0x30,
                    text: b"#4 = 1".to_vec(),
                },
                cs2_script::CstRecord {
                    kind: 0x30,
                    text: b"if (#4==1) str 2 hello world".to_vec(),
                },
                cs2_script::CstRecord {
                    kind: 0x20,
                    text: b"Hi $str2".to_vec(),
                },
                cs2_script::CstRecord {
                    kind: 0x02,
                    text: Vec::new(),
                },
            ],
            inputs: vec![0..4],
        };
        let mut cst = CstRuntime::new(
            document,
            "memory.cst".into(),
            ScriptTextEncoding::Utf8,
            None,
        );
        let mut shared = Vec::new();
        let mut images = BTreeMap::new();
        let mut events = Vec::new();
        cst.advance(1, &resources, &mut shared, &mut images, &mut events)
            .unwrap();

        assert_eq!(shared[4], 1);
        assert!(
            events
                .iter()
                .any(|event| event.kind == "cst-string" && event.detail.contains("hello world"))
        );
        assert!(events.iter().any(|event| {
            event.kind == "cst-message" && event.detail.contains("Hi hello world")
        }));
        assert!(cst.waiting);
    }

    #[test]
    fn cstl_replaces_name_and_message_with_language_text() {
        let temp = TempDir::new();
        fs::write(
            temp.0.join("main.cst"),
            packed_cst(&[vec![(0x21, b"Base"), (0x20, b"Base text"), (0x02, b"")]]),
        )
        .unwrap();
        fs::write(
            temp.0.join("main.cstl"),
            packed_cstl("Localized name", "Localized text"),
        )
        .unwrap();

        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        player.set_script_encoding(ScriptTextEncoding::Utf8);
        player.load_entry("main.cst").unwrap();
        player.run_frames(1, 10_000).unwrap();
        assert!(player
            .events()
            .iter()
            .any(|event| event.kind == "cst-speaker" && event.detail.contains("Localized name")));
        assert!(player
            .events()
            .iter()
            .any(|event| event.kind == "cst-message" && event.detail.contains("Localized text")));
    }

    #[test]
    fn cst_fselect_collects_choices_and_transfers_on_indexed_input() {
        let temp = TempDir::new();
        fs::write(
            temp.0.join("main.cst"),
            packed_cst(&[vec![
                (0x30, b"fselect menu"),
                (0x30, b"1 left.cst Left"),
                (0x30, b"2 right.cst Right"),
                (0x02, b""),
            ]]),
        )
        .unwrap();
        fs::write(
            temp.0.join("right.cst"),
            packed_cst(&[vec![(0x20, b"Right route")]]),
        )
        .unwrap();

        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        player.load_entry("main.cst").unwrap();
        player.run_frames(1, 10_000).unwrap();
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "cst-choices" && event.detail.contains("Right"))
        );
        player.queue_message([2, 1, 0, 0]);
        player.run_frames(1, 10_000).unwrap();
        assert!(player.events().iter().any(|event| {
            event.kind == "cst-choice-transfer" && event.detail.contains("right.cst")
        }));
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "cst-message" && event.detail.contains("Right route"))
        );
    }

    #[test]
    fn cst_fselect_filters_conditional_rows_before_cstl_indexing() {
        let temp = TempDir::new();
        fs::write(
            temp.0.join("main.cst"),
            packed_cst(&[vec![
                (0x30, b"fselect menu"),
                (0x30, b"if (0) 1 left.cst Hidden"),
                (0x30, b"2 right.cst Visible"),
                (0x02, b""),
            ]]),
        )
        .unwrap();

        let mut cstl = b"CSTL".to_vec();
        cstl.extend_from_slice(&0u32.to_le_bytes());
        fn ff(value: usize, output: &mut Vec<u8>) {
            let mut value = value;
            while value >= 255 {
                output.push(255);
                value -= 255;
            }
            output.push(value as u8);
        }
        fn string(value: &str, output: &mut Vec<u8>) {
            ff(value.len(), output);
            output.extend_from_slice(value.as_bytes());
        }
        ff(1, &mut cstl);
        string("zh", &mut cstl);
        ff(1, &mut cstl);
        string("", &mut cstl);
        string("本地化选项", &mut cstl);
        fs::write(temp.0.join("main.cstl"), cstl).unwrap();

        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        player.set_script_encoding(ScriptTextEncoding::Utf8);
        player.load_entry("main.cst").unwrap();
        player.run_frames(1, 10_000).unwrap();
        assert!(player.events().iter().any(|event| {
            event.kind == "cst-choices" && event.detail.contains("本地化选项")
        }));
    }

    #[test]
    fn native_157_repeat_counts_select_single_finite_or_continuous_playback() {
        assert!(native_play_looped(0));
        assert!(!native_play_looped(1));
        assert!(!native_play_looped(2));

        let mut state = SoundChannelState {
            resource: Some("se001.ogg".to_string()),
            handle: Some(41),
            paused: true,
            ..SoundChannelState::default()
        };
        assert!(should_resume_playback(&state));
        state.paused = false;
        assert!(!should_resume_playback(&state));
    }

    #[test]
    fn system_natives_preserve_configuration_menu_and_status_values() {
        let temp = TempDir::new();
        let resources = ResourceIndex::scan(&temp.0).unwrap();
        let mut events = Vec::new();
        let mut xml_handles = BTreeMap::new();
        let mut next_xml_handle = 1;
        let mut shared_values = Vec::new();
        let mut current_parameter = 0;
        let mut string_values = BTreeMap::new();
        let mut next_task_id = 1;
        let mut task_parents = native_tasks::TaskParentLinks::default();
        let mut scene_nodes = BTreeMap::new();
        let mut image_handles = BTreeMap::new();
        let script_replacements = BTreeMap::new();
        let mut particles = BTreeMap::new();
        let mut css_handles = BTreeMap::new();
        let mut integer_maps = BTreeMap::new();
        let mut cst_contexts = BTreeMap::new();
        let mut motion_controllers = BTreeMap::new();
        let mut motion_snapshots = BTreeMap::new();
        let mut message_wait_address = None;
        let mut audio_host =
            DesktopAudioHost::new(|_| Err(RuntimeError::Host("unexpected audio resolution".into())));
        let mut sound_channels = BTreeMap::new();
        let mut script_random = ScriptRandom::default();
        let mut vm =
            Vm::from_program(KcsProgram::from_code(&[0x3b], vec![0; 7000], 0).unwrap()).unwrap();
        let mut system_config_blocks = [
            vec![0x11; 5628],
            vec![0x22; 72],
            vec![0x33; 32],
            vec![0x44; 12],
        ];
        let mut menu_item_requests = Vec::new();
        let mut host = LoggingHost {
            observation: crate::host_services::ObservationBorrow {
                events: &mut events,
                capture_script_evidence: true,
                frame: 0,
            },
            execution: crate::host_services::ExecutionBorrow {
                configured_shared_slots: 0,
                text_encoding: ScriptTextEncoding::Cp932,
                shared_values: &mut shared_values,
                current_parameter: &mut current_parameter,
                current_task_id: 0x8123_4567,
                pointer_position: [0, 0],
                task_time: 0,
                task_origin: 0,
                auto_select: 0,
                scene_animation_enabled: 1,
                fullscreen: 0,
                fullscreen_mw_pos: 0,
                next_task_id: &mut next_task_id,
                task_parents: &mut task_parents,
                input_task: &mut DesktopInputTask::default(),
                task_vms: &mut BTreeMap::new(),
                message_wait_address: &mut message_wait_address,
                script_random: &mut script_random,
                menu_item_requests: &mut menu_item_requests,
                debug_mode: 0x1234_5678,
                sound_config_enabled: 0x8765_4321,
            },
            storage: crate::host_services::StorageBorrow {
                xml_handles: &mut xml_handles,
                next_xml_handle: &mut next_xml_handle,
                script_replacements: &script_replacements,
                string_values: &mut string_values,
                backlogs: &mut BTreeMap::new(),
                record_stacks: &mut BTreeMap::new(),
                system_config_blocks: &mut system_config_blocks,
                css_handles: &mut css_handles,
                integer_maps: &mut integer_maps,
                cst_contexts: &mut cst_contexts,
                motion_controllers: &mut motion_controllers,
                motion_snapshots: &mut motion_snapshots,
                save_root: &temp.0.join("save"),
            },
            scene: crate::host_services::SceneBorrow {
                scene_nodes: &mut scene_nodes,
                image_handles: &mut image_handles,
                image_resources: &mut BTreeMap::new(),
                canvas: None,
                back_buffer: None,
                particles: &mut particles,
            },
            media: crate::host_services::MediaBorrow {
                audio_host: &mut audio_host,
                movie_host: None,
                movie_playbacks: &mut BTreeMap::new(),
                movie_resources: &mut BTreeMap::new(),
                sound_channels: &mut sound_channels,
                sound_groups: &[],
                sound_config: &mut DesktopSoundConfig::default(),
            },
            resources: &resources,
            data_services: &mut data_services::DataServices::default(),
        };

        assert_eq!(
            host.call(6, &0xdead_beefu32.to_le_bytes(), &mut vm)
                .unwrap(),
            NativeReturn::Value(0xdead_beef)
        );
        vm.write(200, b"copy").unwrap();
        let mut copy_arguments = Vec::new();
        for word in [300_u32, 200, 4] {
            copy_arguments.extend_from_slice(&word.to_le_bytes());
        }
        assert_eq!(
            host.call(35, &copy_arguments, &mut vm).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(vm.read(300, 4).unwrap(), b"copy");
        vm.write(100, b"missing.ogg\0").unwrap();
        let mut grouped_load = Vec::new();
        for word in [0_u32, 0, 100, 0, 1, 0] {
            grouped_load.extend_from_slice(&word.to_le_bytes());
        }
        assert!(matches!(
            host.call(936, &grouped_load, &mut vm),
            Err(cs2_script::ScriptError::InvalidStructuredText {
                message: "native 936 sound groups are not configured",
                ..
            })
        ));
        assert!(matches!(
            host.call(937, &[], &mut vm),
            Ok(NativeReturn::Continue)
        ));
        assert_eq!(
            host.call(68, &[], &mut vm).unwrap(),
            NativeReturn::Value(0x8123_4567)
        );
        for debug_mode in [0, 0x1234_5678, u32::MAX] {
            host.execution.debug_mode = debug_mode;
            assert_eq!(
                host.call(465, &[], &mut vm).unwrap(),
                NativeReturn::Value(debug_mode)
            );
        }
        assert_eq!(
            host.call(938, &[], &mut vm).unwrap(),
            NativeReturn::Value(0x8765_4321)
        );
        vm.write(64, b"alpha\0").unwrap();
        let map_handle = match host.call(515, &[], &mut vm).unwrap() {
            NativeReturn::Value(value) => value,
            other => panic!("unexpected integer-map handle result: {other:?}"),
        };
        let mut map_set = Vec::new();
        for value in [map_handle, 64, 42] {
            map_set.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            host.call(517, &map_set, &mut vm).unwrap(),
            NativeReturn::Continue
        );
        let mut map_get = Vec::new();
        for value in [map_handle, 64] {
            map_get.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            host.call(518, &map_get, &mut vm).unwrap(),
            NativeReturn::Value(42)
        );
        assert_eq!(
            host.call(516, &map_handle.to_le_bytes(), &mut vm).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(
            host.call(393, &7u32.to_le_bytes(), &mut vm).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(host.execution.menu_item_requests.as_slice(), &[(0x8123_4567, 7)]);
        let mut addresses = Vec::new();
        for address in [0_u32, 6000, 6100, 6200] {
            addresses.extend_from_slice(&address.to_le_bytes());
        }
        assert_eq!(
            host.call(359, &addresses, &mut vm).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(vm.read(0, 5628).unwrap(), vec![0x11; 5628]);
        assert_eq!(vm.read(6000, 72).unwrap(), vec![0x22; 72]);
        assert_eq!(vm.read(6100, 32).unwrap(), vec![0x33; 32]);
        assert_eq!(vm.read(6200, 12).unwrap(), vec![0x44; 12]);

        vm.write(0, &vec![0xa1; 5628]).unwrap();
        vm.write(6000, &vec![0xb2; 72]).unwrap();
        vm.write(6100, &vec![0xc3; 32]).unwrap();
        let mut writeback_addresses = Vec::new();
        for address in [0_u32, 6000, 6100] {
            writeback_addresses.extend_from_slice(&address.to_le_bytes());
        }
        assert_eq!(
            host.call(360, &writeback_addresses, &mut vm).unwrap(),
            NativeReturn::Continue
        );
        assert_eq!(host.storage.system_config_blocks[0], vec![0xa1; 5628]);
        assert_eq!(host.storage.system_config_blocks[1], vec![0xb2; 72]);
        assert_eq!(host.storage.system_config_blocks[2], vec![0xc3; 32]);
        assert_eq!(host.storage.system_config_blocks[3], vec![0x44; 12]);
        assert_eq!(
            host.observation.events
                .iter()
                .filter(|event| event.kind == "native-call")
                .count(),
            16
        );
    }

    #[test]
    fn plane_history_natives_dispatch_to_non_plane_tasks() -> Result<()> {
        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("save"))?;
        player.with_host(|host| {
            let camera = host.create_task_object(65, 0, b"camera", b"")?;
            let mut vm = Vm::from_program(KcsProgram::from_code(&[0x3b], vec![0; 256], 64)?)?;
            let mut configure = [0; 48];
            configure[..4].copy_from_slice(&camera.to_le_bytes());
            assert_eq!(host.call(398, &configure, &mut vm)?, NativeReturn::Continue);

            let snapshot = [camera, 16, 32, 48, 64, u32::MAX, 1]
                .map(u32::to_le_bytes)
                .concat();
            assert_eq!(host.call(399, &snapshot, &mut vm)?, NativeReturn::Continue);
            Ok(())
        })
    }

    #[test]
    fn particle_natives_cover_create_control_query_release_and_unknown_plugin() -> Result<()> {
        let temp = TempDir::new();
        let mut program = b"KCS\0".to_vec();
        for word in [2_u32, 1, 52, 1, 53, 0, 0, 0, 64, 53, 0, 1] {
            program.extend_from_slice(&word.to_le_bytes());
        }
        // Zlib stream containing one KCS return instruction (0x3b).
        program.extend_from_slice(&[0x78, 0x9c, 0xb3, 0x06, 0, 0, 0x3c, 0, 0x3c]);
        fs::write(temp.0.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?><document><INT><int00><name>ptcl</name><int>ptcl.int</int><ext>kcs</ext><dir>ptcl</dir></int00></INT></document>"#)?;
        fs::create_dir(temp.0.join("ptcl"))?;
        fs::write(temp.0.join("ptcl/particle.kcs"), program)?;
        fs::create_dir(temp.0.join("plugins"))?;
        fs::write(temp.0.join("plugins/unknown.ppi"), b"invalid particle plugin")?;
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("save"))?;

        player.with_host(|host| {
            let target = host.create_task_object(16, 0, b"particle", b"")?;
            let caller = KcsProgram::from_code(&[0x3b], vec![0; 1024], 512)?;
            let mut vm = Vm::from_program(caller)?;
            vm.write(64, b"particle.kcs\0")?;
            vm.write(512, &[0x5a; 128])?;
            let load = [target, 64, 96, 3, 0x4120_0000, 512].map(u32::to_le_bytes).concat();
            assert!(host.call(271, &load, &mut vm).unwrap_err().to_string()
                .contains("particle message numbering requires an identified PE profile"));
            host.data_services.particle_message_pe_sha256 = Some(crate::css_model::SHA);

            assert_eq!(host.call(271, &load, &mut vm)?, NativeReturn::Value(1));
            let particle = &host.scene.particles[&target];
            assert_eq!(particle.program_name, "ptcl.int/particle.kcs");
            assert!(particle.image_name.is_empty());
            assert_eq!(particle.depth_bits, 0x4120_0000);
            assert_eq!(particle.parameters, [0x5a; 128]);

            let receiver = target.to_le_bytes();
            assert_eq!(host.call(274, &receiver, &mut vm)?, NativeReturn::Value(0));
            assert_eq!(host.call(272, &receiver, &mut vm)?, NativeReturn::Continue);
            assert_eq!(host.call(274, &receiver, &mut vm)?, NativeReturn::Value(1));
            assert_eq!(host.call(273, &receiver, &mut vm)?, NativeReturn::Continue);
            assert_eq!(host.call(274, &receiver, &mut vm)?, NativeReturn::Value(0));

            vm.write(512, &[0xa5; 128])?;
            let parameters = [target, 512].map(u32::to_le_bytes).concat();
            host.call(275, &parameters, &mut vm)?;
            assert_eq!(host.scene.particles[&target].parameters, [0xa5; 128]);
            let opacity = [target, 127].map(u32::to_le_bytes).concat();
            host.call(426, &opacity, &mut vm)?;
            assert_eq!(host.scene.particles[&target].opacity, 127);
            let source = [target, 99].map(u32::to_le_bytes).concat();
            host.call(427, &source, &mut vm)?;
            assert_eq!(host.scene.particles[&target].transform_source, 99);

            host.data_services.particle_message_pe_sha256 =
                Some("1f3288d5fd5408bee4d395faab708aca78c9eeaa6c172dc06dcce09c844ba9d5");
            let camera = host.create_task_object(65, 0, b"camera", b"")?;
            let coordinates = [target, camera].map(u32::to_le_bytes).concat();
            assert_eq!(host.call(1068, &coordinates, &mut vm)?, NativeReturn::Continue);
            assert_eq!(host.scene.particles[&target].coordinate_group, camera);
            assert_eq!(host.call(1069, &receiver, &mut vm)?, NativeReturn::Continue);
            assert_eq!(host.scene.particles[&target].coordinate_group, 0);
            host.apply_particle_command(target, 323, None)?;
            let released = &host.scene.particles[&target];
            assert!(released.runner.is_none() && !released.enabled);
            assert_eq!(released.opacity, 127);

            vm.write(64, b"plugins/unknown.ppi\0")?;
            let error = host.call(693, &load, &mut vm).unwrap_err();
            assert!(error.to_string().contains("invalid particle plugin PE or SDK export family"));
            assert!(host.scene.particles.get(&target).is_none_or(|particle| particle.plugin.is_none()));
            Ok(())
        })
    }

    #[test]
    fn headless_player_scans_and_advances_without_an_executable() {
        let temp = TempDir::new();
        fs::write(temp.0.join("readme.txt"), b"fixture").unwrap();
        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        player.run_frames(3, 10_000).unwrap();
        assert_eq!(player.state().clock.frame, 3);
        assert_eq!(player.report().unwrap().current_task_id, 0);
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "logic-frame")
        );
        assert!(player.vm.is_none());
    }

    #[test]
    fn fes_input_routes_unbound_focus_during_script_wait() {
        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("save")).unwrap();
        let owner = player.current_task_id;
        let document = FesDocument {
            sections: vec![cs2_script::FesSection {
                header: b"START".to_vec(),
                lines: vec![cs2_script::FesLine { offset: 0, bytes: b"wait 20".to_vec() }],
            }],
        };
        player
            .with_host(|host| Ok(host.begin_direct_fes_entry(owner, document, Default::default())?))
            .unwrap();
        player.run_frames(1, 10_000).unwrap();
        assert!(matches!(player.frame_phase, PlayerFramePhase::Start));
        let region = player.input_task.regions.iter().find(|region| {
            player.scene_nodes[&region.id()].name == "low button"
        }).unwrap().id();
        assert!(player.input_button_state(region).is_none());
        let driver = player.data_services.tasks.fes.runtime(owner).unwrap().driver.as_ref().unwrap();
        assert!(matches!(driver.interpreter.pending(), Some(cs2_script::FesEvent::Wait(20))));
        assert!(!driver.initialization_pending());

        player.state.apply_input(cs2_runtime::InputEvent::MouseMove { x: 10, y: 10 });
        player.observe_host_device_activity(1);
        player.run_frames(1, 10_000).unwrap();
        assert_eq!(player.frame_phase, PlayerFramePhase::Start);
        assert_eq!(player.input_task.selected_region, Some(region));
        assert!(player.host_input_selection_routed());
        let driver = player.data_services.tasks.fes.runtime(owner).unwrap().driver.as_ref().unwrap();
        assert!(matches!(driver.interpreter.pending(), Some(cs2_script::FesEvent::Wait(20))));
    }

    #[test]
    fn disabled_fes_button_does_not_receive_fallback_unfocus() {
        for enabled in [false, true] {
            let temp = TempDir::new();
            let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("save")).unwrap();
            let owner = player.current_task_id;
            let document = FesDocument {
                sections: [
                    (b"DEFINE".as_slice(), b"BUTTON button".as_slice()),
                    (b"START", b"wait 20"),
                    (b"button.UNFOCUS", b"exit 42"),
                ].into_iter().enumerate().map(|(offset, (header, line))| cs2_script::FesSection {
                    header: header.to_vec(),
                    lines: vec![cs2_script::FesLine { offset, bytes: line.to_vec() }],
                }).collect(),
            };
            player.with_host(|host| {
                Ok(host.begin_direct_fes_entry(owner, document, Default::default())?)
            }).unwrap();
            player.run_frames(1, 10_000).unwrap();
            let button = player.with_host(|host| {
                Ok(fes_task_platform::navigation_binding(host, owner, b"button", 0).unwrap().0.value as u32)
            }).unwrap();
            let region = player.input_task.regions.iter_mut().find(|region| region.id() == button).unwrap();
            region.words[3..7].copy_from_slice(&[10, 10, 20, 20]);
            region.words[8] = u32::from(enabled);
            player.input_task.selected_region = Some(button);

            player.dispatch_pending_task_input().unwrap();
            assert_ne!(player.input_task.selected_region, Some(button));
            player.run_frames(2, 10_000).unwrap();
            assert_eq!(player.data_services.tasks.fes.direct_exit_code(owner), enabled.then_some(42));
        }
    }

    #[test]
    fn held_mouse_down_only_queues_one_click_and_fast_separate_taps_survive() {
        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("save")).unwrap();
        let primary = InputKey::MouseButton(0);
        player.apply_host_input(InputEvent::MouseMove { x: 12, y: 34 }).unwrap();
        for event in [
            InputEvent::KeyDown(primary),
            InputEvent::KeyDown(primary),
            InputEvent::KeyUp(primary),
            InputEvent::KeyDown(primary),
            InputEvent::KeyUp(primary),
        ] {
            player.apply_host_input(event).unwrap();
        }
        assert_eq!(player.pending_messages.into_iter().collect::<Vec<_>>(), [[2, 12, 34, 0]; 2]);
        assert_eq!(
            player.pending_fes_events.iter().map(|event| event.code).collect::<Vec<_>>(),
            [2, 4, 2, 4],
        );
        assert!(!player.state.input.mouse_button_pressed(0));
    }

    #[test]
    fn fes_input_routes_bank_handles_through_button_and_auxiliary_regions() {
        let temp = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&temp.0, temp.0.join("save")).unwrap();
        let owner = player.current_task_id;
        let mut offset = 0;
        let mut section = |header: &[u8], lines: &[&[u8]]| cs2_script::FesSection {
            header: header.to_vec(),
            lines: lines.iter().map(|bytes| {
                offset += 1;
                cs2_script::FesLine { offset, bytes: bytes.to_vec() }
            }).collect(),
        };
        let document = FesDocument {
            sections: vec![
                section(b"DEFINE", &[b"BUTTON button[2]"]),
                section(b"START", &[
                    b"if (_CLICK_L_==button[1])",
                    b"button[1] delete",
                    b"if (button[1]==_CLICK_L_ && button[0]!=0)",
                    b"exit 42",
                    b"else",
                    b"exit 99",
                    b"endif",
                    b"endif",
                ]),
            ],
        };
        player.with_host(|host| {
            Ok(host.begin_direct_fes_entry(owner, document, Default::default())?)
        }).unwrap();
        player.run_frames(1, 10_000).unwrap();
        assert_eq!(player.data_services.tasks.fes.direct_exit_code(owner), None);

        let auxiliary = player.data_services.tasks.fes.platform.auxiliary_button(owner).unwrap();
        let region = player.with_host(|host| {
            let (target, _, _) = fes_task_platform::navigation_binding(host, owner, b"button", 1)
                .expect("Start bank has a live region");
            let region = target.value as u32;
            let mut send = |sender: u32, code, key| {
                let command = cs2_runtime::TaskCommand {
                    target: owner as i32, sender: sender as i32, code, data: [sender, key, 0],
                };
                assert_eq!(host.receive_fes_button_owner(command, 10_000).unwrap(), Some(true));
            };
            send(region, 64, 1);
            for key in [0, 2] {
                send(region, 9, key);
                send(auxiliary, 9, key);
            }
            let driver = host.data_services.tasks.fes.runtime(owner).unwrap().driver.as_ref().unwrap();
            assert_eq!(driver.interpreter.named["_CLICK_L_"][&0], region as i32);
            assert_eq!(driver.interpreter.named["button"][&1], region as i32);
            Ok(region)
        }).unwrap();

        player.run_frames(1, 10_000).unwrap();
        assert_eq!(player.data_services.tasks.fes.direct_exit_code(owner), Some(42));
        assert!(player.input_task.regions.iter().all(|entry| entry.id() != region));
        player.with_host(|host| {
            assert!(fes_task_platform::navigation_binding(host, owner, b"button", 1).is_none());
            assert!(fes_task_platform::navigation_binding(host, owner, b"button", 0).is_some());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn acceptance_startup_waits_for_real_input_and_executes_native_21() {
        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .expect("desktop crate should be inside the simulator workspace")
            .join("games");
        let v401 = workspace_root.join("cs2_full_v401");
        let newton = workspace_root.join("牛顿与苹果树");
        let neko = workspace_root
            .join("[170526][NEKO WORKs] ネコぱら vol.3 steam版 (files)/nekopara_vol3");
        if !v401.is_dir() || !newton.is_dir() || !neko.is_dir() {
            return;
        }

        let startup_profile = TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&v401, &startup_profile.0).unwrap();
        let entry = player.default_entry().unwrap().to_owned();
        player.load_entry(entry).unwrap();
        player.run_frames(12, 10_000).unwrap();
        assert!(player.message_wait_address.is_some());
        assert!(
            player
                .events()
                .iter()
                .any(|event| event.kind == "input-wait")
        );
        assert!(
            !player
                .events()
                .iter()
                .any(|event| event.kind == "message-resume")
        );

        player.queue_message([2, 0, 0, 0]);
        player.queue_message([2, 0, 0, 0]);
        player.run_frames(2, 10_000).unwrap();
        assert_eq!(
            player
                .events()
                .iter()
                .filter(|event| event.kind == "message-resume")
                .count(),
            2
        );
        assert!(player.message_wait_address.is_some());

        let title_profile = TempDir::new();
        let mut title = HeadlessPlayer::open_with_save_root(&v401, &title_profile.0).unwrap();
        title.enable_host_window_requests();
        title.initialize_general_window_host(1).unwrap();
        title.set_host_input_update_rate(60);
        title.load_startup().unwrap();
        title.apply_host_input(InputEvent::FocusChanged(true)).unwrap();
        let advance_title = |title: &mut HeadlessPlayer, frames| {
            for _ in 0..frames {
                assert!((0..4096).any(|_| title.advance_host_frame(20_000).unwrap()),
                    "title frame stalled: {}", title.host_tick_state());
            }
        };
        advance_title(&mut title, 12);
        let title_hash_before_image = title.report().unwrap().frame_hash;
        advance_title(&mut title, 183);
        assert_ne!(title_hash_before_image, title.report().unwrap().frame_hash);

        let title_owner = {
            let (owner, _, runtime, _) = title.data_services.tasks.fes.story_runtimes()
                .find(|(_, name, _, _)| *name == b"title").expect("title FES should be active");
            assert!(runtime.media["img_bg"].image.is_some());
            assert!(runtime.media["btn1[0]"].image.is_some());
            owner
        };
        assert!(title.events().iter().any(|event| {
            event.kind == "fes-media" && event.detail.contains("object=\"img_bg\"")
        }));
        let button_point = [399, 328];
        advance_title(&mut title, 3);
        title.apply_host_input(InputEvent::MouseMove { x: button_point[0], y: button_point[1] }).unwrap();
        advance_title(&mut title, 7);
        let region = title.masked_input_region_at(button_point).unwrap()
            .expect("start button should be active under the pointer");
        assert_eq!(region[1], 220);
        assert_ne!(region[8], 0);
        title.apply_host_input(InputEvent::KeyDown(InputKey::MouseButton(0))).unwrap();
        let mut start_consumed = false;
        for _ in 0..3 {
            advance_title(&mut title, 1);
            start_consumed |= title.host_input_route_receipts().iter().any(|receipt| {
                receipt.region == region[0] && receipt.receiver == title_owner
                    && receipt.pressed == 1 && receipt.response == 0
            });
        }
        assert!(start_consumed, "title task should consume the start click");
        title.apply_host_input(InputEvent::KeyUp(InputKey::MouseButton(0))).unwrap();
        advance_title(&mut title, 11);
        let runtime = title.data_services.tasks.fes.runtime(title_owner).unwrap();
        assert_eq!(runtime.driver.as_ref().unwrap().interpreter.current_block(), b"GO_STORY");
        assert_eq!(title.string_values.get(&200).map(Vec::as_slice), Some(b"start".as_slice()));

        let newton_profile = TempDir::new();
        let mut newton = HeadlessPlayer::open_with_save_root(&newton, &newton_profile.0).unwrap();
        assert!(newton.sound_groups.len() >= 4);
        assert_eq!(newton.sound_config_enabled, 1);
        let entry = newton.default_entry().unwrap().to_owned();
        newton.load_entry(entry).unwrap();
        newton.run_frames(12, 10_000).unwrap();
        assert!(newton.message_wait_address.is_some());
        assert!(!newton.events().iter().any(|event| {
            event.kind == "vm-error"
                || event.kind == "native-call" && event.detail.contains("is not implemented")
        }));

        let mut group_vm =
            Vm::from_program(KcsProgram::from_code(&[0x3b], vec![0; 256], 0).unwrap()).unwrap();
        group_vm.write(64, b"B_lav_004_004.ogg\0").unwrap();
        let mut load_group = |arguments: [u32; 6]| {
            let bytes = arguments.map(u32::to_le_bytes).concat();
            let started = std::time::Instant::now();
            loop {
                newton.audio_host.poll().unwrap();
                let result = newton.with_host(|host| Ok(host.call(936, &bytes, &mut group_vm)?))
                    .unwrap();
                if result != NativeReturn::Retry {
                    break result;
                }
                assert!(started.elapsed() < std::time::Duration::from_secs(10),
                    "sound group {} did not finish loading", arguments[0]);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        assert_eq!(load_group([0, 0, 64, 0, 1, 60]), NativeReturn::Value(0));
        assert_eq!(load_group([2, 0, 64, 1, 2, 60]), NativeReturn::Value(15));
        assert_eq!(
            newton
                .sound_channels
                .get(&0)
                .and_then(|state| state.resource.as_deref()),
            Some("pcm_b.int/B_lav_004_004.ogg")
        );
        assert_eq!(
            newton
                .sound_channels
                .get(&15)
                .and_then(|state| state.resource.as_deref()),
            Some("pcm_b.int/B_lav_004_004.ogg")
        );

        let scene_profile = TempDir::new();
        let mut newton_scene = HeadlessPlayer::open_with_save_root(&newton.root.path, &scene_profile.0).unwrap();
        newton_scene.set_script_encoding(ScriptTextEncoding::Gbk);
        newton_scene.load_entry("scene/ali_001A.cst").unwrap();
        newton_scene.run_frames(1, 10_000).unwrap();
        let first_message = newton_scene
            .events()
            .iter()
            .find(|event| event.kind == "cst-message")
            .expect("first CST block should execute a message");
        assert!(first_message.detail.contains("艾米小姐"));
        assert!(!first_message.detail.contains('\u{fffd}'));
        let frame_before_image = newton_scene.report().unwrap().frame_rgba;
        newton_scene.queue_message([2, 0, 0, 0]);
        newton_scene.run_frames(1, 10_000).unwrap();
        assert!(
            newton_scene
                .events()
                .iter()
                .any(|event| event.kind == "cst-input")
        );
        assert!(newton_scene.cst_images.contains_key(&(CstImageKind::Cg, 0)));
        let frame_after_image = newton_scene.report().unwrap().frame_rgba;
        assert_ne!(
            frame_before_image, frame_after_image,
            "CST image command must affect the final RGBA frame"
        );
        assert!(
            newton_scene
                .events()
                .iter()
                .any(|event| { event.kind == "cst-image" && event.detail.contains("be01_a.hg3") })
        );

        let neko_profile = TempDir::new();
        let mut neko = HeadlessPlayer::open_with_save_root(&neko, &neko_profile.0).unwrap();
        let entry = neko.default_entry().unwrap().to_owned();
        neko.load_entry(entry).unwrap();
        neko.run_frames(2, 10_000).unwrap();
        assert!(
            neko.events().iter().any(|event| {
                event.kind == "native-call" && event.detail.starts_with("index=21 ")
            })
        );
        assert!(!neko.events().iter().any(|event| event.kind == "vm-error"));
    }

    #[test]
    fn unsupported_entry_has_an_actionable_error() {
        let temp = TempDir::new();
        fs::write(temp.0.join("data.bin"), b"not a script").unwrap();
        let mut player = HeadlessPlayer::open(&temp.0).unwrap();
        let error = player.load_entry("data.bin").unwrap_err().to_string();
        assert!(error.contains("not a supported KCS/CST/FES"));
    }

#[path = "player_tests_native_constants.rs"]
mod native_constants;
