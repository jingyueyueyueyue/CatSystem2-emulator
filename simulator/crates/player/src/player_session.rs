//! Focused player implementation; platform adapters depend on the public facade.
use super::*;

impl HeadlessPlayer {
    /// Drop an unavailable raw-device sample without exposing message internals.
    pub fn clear_host_device_history(&mut self) {
        self.data_services.messages.pending_device_history = None;
    }
    /// Open an interactive window session without coupling the core to winit.
    pub fn open_window_session(path: impl AsRef<Path>) -> Result<Self> {
        #[cfg(all(windows, feature = "gpu-raster"))]
        gpu_raster::enable_window_device_output();
        let open = || Self::open_internal(path.as_ref(), None,
            cs2_runtime::resource_router::GameLanguage::Automatic, ScriptRandom::for_session(), Some(0));
        #[cfg(all(windows, feature = "gpu-raster"))]
        let open = || gpu_raster::open_with_device(open);
        let mut player = open()?;
        player.disable_script_evidence_capture();
        Ok(player)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_internal(path.as_ref(), None, cs2_runtime::resource_router::GameLanguage::Automatic,
            ScriptRandom::default(), None)
    }

    /// Open an isolated diagnostic player with a repeatable random stream.
    pub fn open_with_save_root(
        path: impl AsRef<Path>, save_root: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::open_internal(path.as_ref(), Some(save_root.as_ref().to_path_buf()),
            cs2_runtime::resource_router::GameLanguage::Automatic, ScriptRandom::default(), None)
    }

    /// Open an interactive session with a caller-owned save directory.
    pub fn open_with_game_language(
        path: impl AsRef<Path>, save_root: impl AsRef<Path>, language: cs2_runtime::resource_router::GameLanguage,
    ) -> Result<Self> {
        Self::open_internal(path.as_ref(), Some(save_root.as_ref().to_path_buf()), language,
            ScriptRandom::for_session(), None)
    }

    pub fn open_with_android_memory(
        path: impl AsRef<Path>, save_root: impl AsRef<Path>, language: cs2_runtime::resource_router::GameLanguage,
        available_memory_bytes: u64,
    ) -> Result<Self> {
        let open = || Self::open_internal(path.as_ref(), Some(save_root.as_ref().to_path_buf()), language,
            ScriptRandom::for_session(), Some(available_memory_bytes));
        #[cfg(all(target_os = "android", feature = "gpu-raster"))]
        let open = || gpu_raster::open_with_device(open);
        open()
    }

    pub(super) fn open_internal(
        path: &Path, save_root: Option<PathBuf>, language: cs2_runtime::resource_router::GameLanguage,
        script_random: ScriptRandom, available_memory_bytes: Option<u64>,
    ) -> Result<Self> {
        let (root, scan) = measure_host_operation(HostPhase::OpenScan, || -> Result<_> {
            let root = GameRoot::open(path).context("open game directory")?;
            let scan = root.scan_for_playback(language).context("scan game directory")?;
            Ok((root, scan))
        })?;
        let _timing = measure_host_phase(HostPhase::OpenInitialize);
        let (sound_groups, discovered_sound_config_enabled) =
            discover_sound_groups(&scan.resources);
        let sound_config = discover_sound_config(&scan.resources);
        let sound_config_enabled = if !sound_config.source_loaded {
            discovered_sound_config_enabled
        } else {
            1
        };
        let save_root = save_root.unwrap_or_else(|| {
            let current = save_root_for(&scan.engine.signature);
            if current.is_dir() {
                return current;
            }
            scan.engine
                .legacy_save_signature
                .as_deref()
                .map(save_root_for)
                .filter(|previous| previous.is_dir())
                .unwrap_or(current)
        });
        let mut sound_config = sound_config;
        sound_config.load_overrides(&save_root);
        let audio_host = audio_host_for_resources(&scan.resources);
        let movie_host = MpegMovieHost::from_resources(&scan.resources);
        let font = load_font(&scan.resources).into();
        let [canvas_width, canvas_height] = discover_screen_size(&scan.resources)?;
        let canvas = Canvas::new(canvas_width, canvas_height)
            .map_err(|error| anyhow::anyhow!(error))
            .context("create game logical canvas")?;
        let graphics_canvas = Canvas::new(canvas_width, canvas_height)
            .map_err(|error| anyhow::anyhow!(error))
            .context("create persistent graphics canvas")?;
        let mut player = Self {
            root,
            scan,
            compatibility: OnceLock::new(),
            current_task_id: 0,
            save_root,
            default_entry: None,
            frame_phase: PlayerFramePhase::Start,
            visual_progress: visual_progress::VisualProgress::default(),
            host_work_budget: None,
            host_frame_budget_yielded: false,
            host_tick_pacer: None,
            fast_forward_presented_at: None,
            fast_forward_preview_skipped: false,
            particle_frame_cursor: None,
            external_size: 0,
            configured_shared_slots: 512,
            shared_values: Vec::new(),
            current_parameter: 0,
            menu_item_requests: Vec::new(),
            debug_mode: 0,
            sound_config_enabled,
            auto_select: 0,
            string_values: BTreeMap::new(),
            next_task_id: 1,
            task_parents: Default::default(),
            scene_nodes: BTreeMap::new(),
            image_handles: BTreeMap::new(),
            image_resources: BTreeMap::new(),
            backlogs: BTreeMap::new(),
            script_replacements: BTreeMap::new(),
            particles: BTreeMap::new(),
            record_stacks: BTreeMap::new(),
            input_task: DesktopInputTask::default(),
            task_vms: BTreeMap::new(),
            system_config_blocks: [vec![0; 5628], vec![0; 72], vec![0; 32], vec![0; 12]],
            css_handles: BTreeMap::new(),
            integer_maps: BTreeMap::new(),
            data_services: data_services::DataServices::default(),
            cst_contexts: BTreeMap::new(),
            motion_controllers: BTreeMap::new(),
            motion_snapshots: BTreeMap::new(),
            message_wait_address: None,
            pending_messages: VecDeque::new(),
            pending_fes_events: VecDeque::new(),
            audio_input_deferred: false,
            audio_configuration_deferred: false,
            canvas,
            graphics_canvas,
            scene_compositor: scene_compositor::SceneCompositor::default(),
            scene_render_jobs: None,
            #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
            gpu_context: gpu_raster::fork_session_context(),
            image_frame: None,
            cst_images: BTreeMap::new(),
            cst: None,
            xml_handles: BTreeMap::new(),
            next_xml_handle: 1,
            state: RuntimeState::default(),
            capture_script_evidence: true,
            loaded: None,
            vm: None,
            audio_host,
            movie_host,
            movie_playbacks: BTreeMap::new(),
            movie_resources: BTreeMap::new(),
            sound_channels: BTreeMap::new(),
            sound_groups,
            sound_config,
            script_random,
            script_encoding: ScriptTextEncoding::default(),
            font,
            events: Vec::new(),
            log: Vec::new(),
            particle_snapshot: PublishedParticles::default(),
        };
        player.log.push(format!(
            "opened {}: {} files, {} archives",
            player.root.path.display(),
            player.scan.resources.files().len(),
            player.scan.resources.archives().len()
        ));
        player.log.push(format!(
            "message font: {}",
            if !player.font.is_empty() {
                "faces located"
            } else {
                "unavailable"
            }
        ));
        player.log.push(format!("logical canvas: {canvas_width}x{canvas_height}"));
        for diagnostic in &player.scan.diagnostics {
            player.log.push(format_diagnostic(diagnostic));
        }
        player.default_entry = discover_start_entry(&player.scan.resources);
        player.load_declared_compatibility()?;
        player.data_services.loose_scene_encoding =
            cst_context_native::LooseSceneEncoding::detect(&player.scan.resources);
        player.external_size = discover_heap_size(&player.scan.resources);
        player.auto_select = discover_auto_select(&player.scan.resources);
        player.data_services.native_profile = player.scan.engine.primary_executable.as_ref()
            .and_then(|binary| cs2_runtime::native_profile::profile_for_pe_sha256(&binary.sha256, None));
        if let Some(available) = available_memory_bytes {
            player.enable_host_fast_forward(available);
            player.configure_resource_cache_budgets(available);
            player.data_services.image_list_memory = fes_task_platform::ImageListMemory::new(available);
        }
        #[cfg(windows)]
        if available_memory_bytes.is_none() {
            player.data_services.image_list_memory = fes_task_platform::ImageListMemory::for_windows_host();
        }
        let executable_table = cs2_runtime::native_table::OrdinaryNativeTable::from_game_executable(&player.scan);
        player.data_services.ordinary_native_table_from_executable = executable_table.is_some();
        player.data_services.ordinary_native_table = executable_table.or_else(|| {
            cs2_runtime::native_table::OrdinaryNativeTable::flat_companion_natives(
                &player.scan, player.default_entry.as_deref()?,
            )
        });
        if player.data_services.ordinary_native_table.is_none() {
            player.data_services.startup_companion_natives = player.default_entry.as_deref().and_then(|entry| {
                cs2_runtime::native_table::OrdinaryNativeTable::startup_companion_natives(&player.scan, entry)
            });
        }
        player.configured_shared_slots = discover_shared_slots(&player.scan.resources)
            .or_else(|| {
                player.data_services.ordinary_native_table.as_ref()
                    .and_then(|table| table.shared_slots_default())
            })
            .or_else(|| {
                player.data_services.startup_companion_natives.as_ref()
                    .and_then(|contract| contract.shared_slots_default)
            })
            .unwrap_or(512);
        player.data_services.ordinary.sequence_file_category = player
            .data_services.ordinary_native_table.as_ref()
            .and_then(|table| table.sequence_resource_category());
        if let Some(binary) = player.scan.engine.primary_executable.as_ref() {
            player.data_services.css_task_pe_sha256 = css_task_native::identified_pe_sha256(&binary.sha256);
        }
        let legacy_kc_view = player.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.kc_view_binding())
            || player.data_services.startup_companion_natives.as_ref()
                .is_some_and(|table| table.kc_view_binding);
        player.data_services.particle_external.set_legacy_kc_view(legacy_kc_view);
        if player.data_services.ordinary_native_table.as_ref()
            .is_some_and(|table| table.emote_task_family())
            || player.data_services.startup_companion_natives.as_ref()
                .is_some_and(|table| table.emote_task_family)
        {
            player.data_services.emote.initialize(&player.scan.resources)
                .context("initialize registered E-mote CPU backend")?;
        }
        player.data_services.tasks.message_lists.identify(
            player.data_services.ordinary_native_table.as_ref()
                .and_then(|table| table.message_list_base()),
            player.data_services.startup_companion_natives.as_ref()
                .and_then(|contract| contract.message_list_base),
        );
        player.data_services.tasks.fes.install_cpu_hooks();
        player.data_services.tasks.install_buffer_receiver(15, list_native::receive);
        player.data_services.tasks.install_buffer_receiver(54, emote_native::receive);
        player.data_services.tasks.install_buffer_receiver(61, effekseer_native::receive);
        player.data_services.tasks.fes.platform.extra_effect = Some(fes_services::apply_effect);
        player.data_services.tasks.fes.platform.finish_extension = Some(fes_services::finish);
        player.data_services.tasks.fes.platform.release_extension = Some(fes_services::release);
        player.initialize_particle_message_profile().context("initialize identified particle protocol")?;
        player.initialize_languages().context("initialize language resources")?;
        player.initialize_local_achievements().context("initialize local achievements")?;
        // Platform events enter in explicit game-logical coordinates. Their
        // viewport transform is performed by the window/touch host first.
        player.data_services.host_input_coordinates = Some(cs2_runtime::input_coordinates::InputCoordinateMap {
            logical_size: [canvas_width as i32, canvas_height as i32],
            ..Default::default()
        });
        player.install_default_language_adapters();
        player.set_fes_button_adapters(
            Some(fes_task_platform::button_target_lookup),
            Some(fes_tasks::fes_button_media_hook),
            Some(fes_tasks::fes_button_named_hook),
        );
        player.set_fes_button_record_lookup(Some(fes_task_platform::button_record_lookup));
        player.set_button_binding_lookup(Some(fes_task_platform::button_binding_lookup));
        player.set_root_task_number_lookup(Some(task_wrapper_native::root_task_number_lookup));
        player.set_kx_plane_view_hook(Some(plane_native::kx_plane_view));
        player.set_kx_plane_install_hook(Some(plane_native::install_kx_plane));
        player.data_services.message_device.initialize_fonts(
            &player.scan.resources,
            Arc::clone(&player.font),
        );
        player.log.push(player.data_services.message_device.font_prewarm_report());
        player.initialize_message_timing().context("initialize message settings")?;
        player.apply_media_settings().context("initialize movie settings")?;
        if let Some(entry) = &player.default_entry {
            player.log.push(format!("startup entry: {entry}"));
        }
        player
            .log
            .push(format!("startup heap: {} bytes", player.external_size));
        player.with_host(|host| host.ensure_fes_settings())?;
        player.initialize_configuration_host()?;
        let entry = player.default_entry.clone();
        player.with_host(|host| Ok(host.initialize_root_sound_service(entry.as_deref())?))?;
        player.initialize_enabled_speech().context("initialize enabled speech provider")?;
        // Prepare one immutable index snapshot during startup. A cold material
        // request must not deep-clone the archive index on the game frame.
        let material_resources = Arc::new(player.scan.resources.clone());
        player.data_services.sound_async.resources = Some(Arc::clone(&material_resources));
        player.data_services.emote.set_material_resources(material_resources);
        Ok(player)
    }

    pub fn root(&self) -> &Path {
        &self.root.path
    }
    pub fn save_root(&self) -> &Path {
        &self.save_root
    }
    pub fn scan(&self) -> &GameScan {
        &self.scan
    }
    pub fn resources(&self) -> &ResourceIndex {
        &self.scan.resources
    }
    pub fn state(&self) -> &RuntimeState {
        &self.state
    }
    pub fn logical_size(&self) -> [u32; 2] {
        [self.canvas.width(), self.canvas.height()]
    }
    pub fn events(&self) -> &[LogicEvent] {
        &self.events
    }
    pub fn log(&self) -> &[String] {
        &self.log
    }

    pub fn register_task_vm(&mut self, task_id: u32, vm: Vm) -> Result<()> {
        if task_id == 0 || task_id == self.current_task_id {
            bail!("a registered task VM needs a nonzero, non-current task id")
        }
        if !self.task_parents.contains_key(&task_id) && !self.scene_nodes.contains_key(&task_id) {
            bail!("task {task_id} has no live task record")
        }
        if self.task_vms.contains_key(&task_id) {
            bail!("task {task_id} already owns a VM")
        }
        self.task_vms.insert(task_id, vm);
        Ok(())
    }

    pub fn unregister_task_vm(&mut self, task_id: u32) -> Option<Vm> {
        self.task_vms.remove(&task_id)
    }

    pub fn set_input_key_masks(&mut self, key: usize, groups: [u32; 4]) -> Result<()> {
        let Some(target) = self.input_task.key_masks.get_mut(key) else {
            bail!("input key slot must be in 0..79")
        };
        *target = groups;
        Ok(())
    }

    pub fn register_input_region(&mut self, words: [u32; 15]) -> Result<()> {
        if self.input_task.regions.len() >= 1_000_000 {
            bail!("input region count exceeds the runtime limit")
        }
        let mut words = words;
        words[1] = words[1] as i32 as u32;
        words[7] = 0;
        words[8] = 1;
        words[9] = 1;
        words[11..14].fill(0);
        words[14] = 1;
        self.input_task.regions.push(InputRegionState { words });
        self.input_task
            .regions
            .sort_by_key(|region| std::cmp::Reverse(region.words[1] as i32));
        Ok(())
    }

    pub fn input_region_at(&self, point: [i32; 2]) -> Option<[u32; 15]> {
        self.input_task
            .regions
            .iter()
            .find(|region| region.words[8] != 0 && region.contains(point))
            .map(|region| region.words)
    }

    pub fn set_particle_points(&mut self, task_id: u32, points: Vec<ParticlePoint>) -> Result<()> {
        let particle = self
            .particles
            .get_mut(&task_id)
            .ok_or_else(|| anyhow::anyhow!("particle task {task_id} is not registered"))?;
        particle.points = ParticlePoints::Explicit(points.into());
        Ok(())
    }

    pub fn image_resource(&self, handle: u32) -> Option<&RgbaFrame> {
        self.image_resources
            .get(&handle)
            .map(|resource| &resource.image)
    }

    pub fn retain_image_resource(&mut self, handle: u32) -> Result<()> {
        let resource = self
            .image_resources
            .get_mut(&handle)
            .ok_or_else(|| anyhow::anyhow!("image resource handle {handle} is invalid"))?;
        resource.references = resource
            .references
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("image resource reference count overflow"))?;
        Ok(())
    }

    pub fn release_image_resource_reference(&mut self, handle: u32) -> Result<()> {
        if handle == 0 {
            return Ok(());
        }
        let resource = self
            .image_resources
            .get_mut(&handle)
            .ok_or_else(|| anyhow::anyhow!("image resource handle {handle} is invalid"))?;
        resource.references = resource.references.saturating_sub(1);
        if resource.references == 0 {
            self.image_resources.remove(&handle);
            self.data_services.image_manager.release_resource_layers(handle);
        }
        Ok(())
    }

    pub fn image_resource_updated(&mut self, handle: u32, clear: bool) -> Result<bool> {
        let resource = self
            .image_resources
            .get_mut(&handle)
            .ok_or_else(|| anyhow::anyhow!("image resource handle {handle} is invalid"))?;
        let updated = resource.updated;
        if clear {
            resource.updated = false;
        }
        Ok(updated)
    }

    pub fn default_entry(&self) -> Option<&str> {
        self.default_entry.as_deref()
    }

    /// Enter the configured game program. Opening a directory only indexes
    /// resources; it must not manufacture a title screen or a successful run.
    pub fn load_startup(&mut self) -> Result<&LoadedEntry> {
        let _timing = measure_host_phase(HostPhase::OpenStartup);
        let entry = self.default_entry.clone().context(
            "no startup program: expected SCRIPT/start in startup.xml or a main/start KCS resource",
        )?;
        self.load_entry(&entry)
            .with_context(|| format!("load configured startup program `{entry}`"))
    }

    pub fn set_script_encoding(&mut self, encoding: ScriptTextEncoding) {
        self.script_encoding = encoding;
    }

    pub fn frame_snapshot(&self) -> cs2_renderer::Result<FrameSnapshot> {
        self.canvas.try_snapshot()
    }

    pub fn try_frame_snapshot(&self) -> cs2_renderer::Result<FrameSnapshot> {
        self.canvas.try_snapshot()
    }

    pub fn compatibility_report(&self) -> CompatibilityReport {
        self.compatibility
            .get_or_init(|| CompatibilityReport::from_scan(&self.scan))
            .clone()
    }

    /// Evidence-backed ABI diagnostics; observations never authorize a native.
    pub fn engine_profile(&self) -> cs2_runtime::engine_profile::EngineProfile {
        self.data_services.capability_resolver()
            .with_fingerprint_variant(Some(&self.scan.engine.variant)).resolve()
    }

    pub fn native_call_observations(&self) -> &cs2_runtime::engine_profile::NativeCallObservations {
        &self.data_services.native_call_observations
    }

    pub fn queue_message(&mut self, message: [u32; 4]) {
        self.pending_messages.push_back(message);
    }

    pub fn queue_fes_event(&mut self, event: u32) {
        self.pending_fes_events.push_back(PendingFesInput { code: event, physical: None });
    }

    pub(crate) fn queue_host_fes_event(&mut self, code: u32, physical: &InputEvent) {
        self.pending_fes_events.push_back(PendingFesInput {
            code, physical: Some(physical.clone()),
        });
    }

    pub fn load_entry(&mut self, name: impl AsRef<str>) -> Result<&LoadedEntry> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _gpu_session = gpu_raster::enter_context(&self.gpu_context);
        self.invalidate_host_scene_render_jobs();
        let name = name.as_ref();
        let (bytes, resolved_name) = read_resolved_entry(&self.scan.resources, name)
            .with_context(|| format!("read script/resource entry {name}"))?;
        let loaded = if bytes.starts_with(b"KCS\0") {
            let program = measure_host_operation(HostPhase::ScriptParse, || KcsProgram::parse(&bytes))
                .context("parse KCS entry")?;
            self.retire_direct_fes_for_entry()?;
            let mut vm = Vm::new();
            vm.load_program(program.clone(), vec![0; self.external_size])
                .context("create KCS VM")?;
            self.data_services.tasks.set_factory_external(vm.external_binding());
            self.data_services.tasks.register_external_task(
                self.current_task_id, 0, &self.data_services.language.languages,
            ).context("register root script task")?;
            self.vm = Some(vm);
            self.cst = None;
            self.state.scene.current_script = Some(name.to_string());
            self.state.script.current_script = Some(name.to_string());
            self.events.push(LogicEvent {
                frame: self.state.clock.frame,
                kind: "scene-entry".to_string(),
                detail: format!("KCS {} instructions", program.instructions.len()),
            });
            LoadedEntry {
                name: name.to_string(),
                kind: "KCS".to_string(),
                byte_length: bytes.len(),
                detail: format!(
                    "code={} data={} stack={}",
                    program.code().len(),
                    program.data().len(),
                    program.stack_size
                ),
            }
        } else if bytes.starts_with(b"CatScene") {
            let document = measure_host_operation(HostPhase::ScriptParse, || CstDocument::parse(&bytes))
                .context("parse CST entry")?;
            self.retire_direct_fes_for_entry()?;
            self.vm = None;
            self.cst = Some(CstRuntime::new(
                document.clone(),
                name.to_string(),
                self.script_encoding,
                load_cstl(&self.scan.resources, name),
            ));
            self.state.scene.current_script = Some(name.to_string());
            self.events.push(LogicEvent {
                frame: self.state.clock.frame,
                kind: "scene-entry".to_string(),
                detail: format!(
                    "CST {} records, {} inputs",
                    document.records.len(),
                    document.inputs.len()
                ),
            });
            LoadedEntry {
                name: name.to_string(),
                kind: "CST".to_string(),
                byte_length: bytes.len(),
                detail: format!(
                    "records={} inputs={}",
                    document.records.len(),
                    document.inputs.len()
                ),
            }
        } else if bytes.starts_with(b"FES\0") {
            let document = measure_host_operation(HostPhase::ScriptParse, || FesDocument::parse(&bytes))
                .context("parse FES entry")?;
            let sections = document.sections.len();
            let lines = document.sections.iter().map(|section| section.lines.len()).sum::<usize>();
            if self.frame_phase != PlayerFramePhase::Start {
                bail!("finish the current logical frame before installing a direct FES entry");
            }
            self.retire_direct_fes_for_entry()?;
            let root = self.current_task_id;
            let external = cs2_script::SharedExternalStorage::new(vec![0; self.external_size])?;
            self.with_host(|host| Ok(host.begin_direct_fes_entry(root, document, external)?))?;
            self.vm = None;
            self.cst = None;
            self.image_frame = None;
            self.message_wait_address = None;
            self.pending_messages.clear();
            self.pending_fes_events.clear();
            self.state.scene.current_script = Some(name.to_string());
            self.state.script = ScriptState::default();
            self.state.script.current_script = Some(name.to_string());
            self.events.push(LogicEvent {
                frame: self.state.clock.frame,
                kind: "fes-entry".to_string(),
                detail: format!("FES {sections} sections; full type-34 task driver"),
            });
            LoadedEntry {
                name: name.to_string(),
                kind: "FES".to_string(),
                byte_length: bytes.len(),
                detail: format!(
                    "sections={} lines={}",
                    sections,
                    lines
                ),
            }
        } else if bytes.starts_with(b"HG-3") || bytes.starts_with(b"HG-2") {
            let file = HgFile::parse(&bytes).context("parse HG image entry")?;
            let frame = file
                .frames
                .first()
                .ok_or_else(|| anyhow::anyhow!("HG image contains no frames"))?;
            let pixels = frame
                .decode_pixels_rgba8(&bytes)
                .map_err(|error| anyhow::anyhow!(error))?;
            let _frame = RgbaFrame::from_rgba8(frame.width, frame.height, pixels)
                .map_err(|error| anyhow::anyhow!(error))?;
            self.retire_direct_fes_for_entry()?;
            self.image_frame = Some(_frame.clone());
            self.events.push(LogicEvent {
                frame: self.state.clock.frame,
                kind: "image-frame".to_string(),
                detail: format!(
                    "{}x{} {} frame(s)",
                    frame.width,
                    frame.height,
                    file.frames.len()
                ),
            });
            LoadedEntry {
                name: name.to_string(),
                kind: "HG".to_string(),
                byte_length: bytes.len(),
                detail: format!(
                    "frames={} first={}x{} bit_depth={}",
                    file.frames.len(),
                    frame.width,
                    frame.height,
                    frame.bit_depth
                ),
            }
        } else {
            bail!("entry {name} is not a supported KCS/CST/FES document")
        };
        self.log.push(format!(
            "loaded {} {} ({} bytes): {}",
            loaded.kind, loaded.name, loaded.byte_length, loaded.detail
        ));
        if matches!(loaded.kind.as_str(), "KCS" | "CST" | "FES")
            && !self.data_services.ordinary_native_table_from_executable
        {
            self.data_services.active_scene_tool_commands = if self.default_entry.as_deref() == Some(resolved_name.as_str()) {
                None
            } else {
                use cs2_runtime::native_table::OrdinaryNativeTable;
                Some(OrdinaryNativeTable::flat_companion_natives(&self.scan, &resolved_name)
                    .map(|table| table.scene_tool_commands())
                    .or_else(|| OrdinaryNativeTable::startup_companion_natives(&self.scan, &resolved_name)
                        .map(|table| table.scene_tool_commands))
                    .unwrap_or_default())
            };
        }
        self.frame_phase = PlayerFramePhase::Start;
        self.particle_frame_cursor = None;
        self.loaded = Some(loaded);
        Ok(self
            .loaded
            .as_ref()
            .expect("loaded entry was just assigned"))
    }

    /// Equality token for the latest completed, provably static composition.
    /// `None` requires normal presentation. Surface exposure still needs a redraw.
    pub fn stable_frame_revision(&self) -> Option<u64> {
        self.scene_compositor.revision
    }

    pub fn try_report(&self) -> Result<HeadlessReport> {
        self.report()
    }

    /// Device readback failures preserve the completed canvas and propagate
    /// to the caller; a report never substitutes stale or blank pixels.
    pub fn report(&self) -> Result<HeadlessReport> {
        Ok(HeadlessReport {
            root: self.root.path.clone(),
            scan: self.scan.clone(),
            compatibility: self.compatibility_report(),
            engine_profile: self.engine_profile(),
            native_call_observations: self.native_call_observations().clone(),
            compatibility_mode: self.compatibility_mode(),
            compatibility_diagnostics: self.compatibility_diagnostics().to_vec(),
            compatibility_diagnostics_dropped: self.compatibility_diagnostics_dropped(),
            loaded: self.loaded.clone(),
            state: self.state.clone(),
            current_task_id: self.current_task_id,
            scene_nodes: self.scene_nodes.values().cloned().collect(),
            particle_snapshot: self.particle_snapshot.report()?,
            menu_item_requests: self.menu_item_requests.clone(),
            debug_mode: self.debug_mode,
            sound_config_enabled: self.sound_config_enabled,
            frame_hash: self.canvas.try_hash()?,
            frame_size: self.logical_size(),
            frame_in_progress: self.frame_in_progress(),
            frame_rgba: self.frame_rgba()?.to_vec(),
            fes_exit_code: self.data_services.tasks.fes.direct_exit_code(self.current_task_id),
            events: self.events.clone(),
            log: self.log.clone(),
        })
    }
}
