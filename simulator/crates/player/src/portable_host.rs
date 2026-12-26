//! Window-system-independent entry points used by mobile and embedded hosts.
//! Events pass through the same player/FES queues as the Windows window loop.
use anyhow::Result;
use cs2_runtime::{AudioHost, InputEvent, InputKey};
use std::cell::RefCell;
use std::time::{Duration, Instant};
use super::{HeadlessPlayer, PlayerFramePhase};

#[derive(Debug, Default)]
pub struct HostPresentationTracker {
    active: Option<(u64, u64)>,
    presented: Option<(u64, u64)>,
}

impl HostPresentationTracker {
    pub fn should_publish(
        &self,
        revision: (u64, u64),
        has_pending: bool,
        needs_acknowledgement: bool,
    ) -> bool {
        needs_acknowledgement || has_pending || self.active.is_some()
            || self.presented != Some(revision)
    }

    pub fn needs_presentation(
        &self,
        revision: (u64, u64),
        needs_acknowledgement: bool,
    ) -> bool {
        needs_acknowledgement || self.presented != Some(revision)
    }

    pub fn begin(&mut self, revision: (u64, u64)) {
        self.active = Some(revision);
    }

    pub fn complete(&mut self, revision: (u64, u64), presented: bool) {
        debug_assert_eq!(self.active, Some(revision));
        self.active = None;
        if presented {
            self.presented = Some(revision);
        }
    }
}

#[cfg(test)]
mod presentation_tracker_tests {
    use super::*;

    #[test]
    fn idle_presentation_gate_suppresses_duplicate_work_and_preserves_retries() {
        let revision = (3, 91);
        let mut tracker = HostPresentationTracker::default();
        assert!(tracker.should_publish(revision, false, false));
        assert!(tracker.should_publish(revision, true, false), "pending replacement order is retained");
        tracker.begin(revision);
        assert!(tracker.should_publish(revision, false, false), "an active duplicate remains available for failure retry");
        assert!(tracker.should_publish(revision, false, true), "movie receipts still require presentation");
        tracker.complete(revision, true);
        let mut suppressed = 0;
        for _ in 0..1000 {
            suppressed += usize::from(!tracker.should_publish(revision, false, false));
        }
        assert_eq!(suppressed, 1000);
        assert!(!tracker.needs_presentation(revision, false));
        assert!(tracker.needs_presentation(revision, true));
        assert!(tracker.should_publish(revision, true, false), "a pending frame keeps replacement order");
        assert!(tracker.should_publish((4, 91), false, false), "surface recovery invalidates reused content");
        tracker.begin((4, 91));
        tracker.complete((4, 91), false);
        assert!(tracker.needs_presentation((4, 91), false));
        assert!(tracker.should_publish((4, 91), false, false), "a timed-out draw must be retried");
        println!("idle_present duplicate_publications_suppressed={suppressed}");
    }
}

/// Read-only output from a completed composition, with its per-frame movie
/// receipts. A device-backed canvas retains its allocation without readback.
pub struct HostPresentationFrame {
    pub(super) canvas: cs2_renderer::Canvas,
    pub(super) movies: Vec<super::movie_plane::MoviePresentation>,
    #[cfg(all(target_os = "android", feature = "gpu-raster"))]
    device: Option<super::gpu_raster::PresentationDevice>,
    #[cfg(all(windows, feature = "gpu-raster"))]
    pub(super) windows_device: Option<super::gpu_raster::WindowsPresentationDevice>,
}

impl HostPresentationFrame {
    /// Create a host-owned CPU frame without retaining engine task receipts.
    pub fn from_cpu_canvas(canvas: cs2_renderer::Canvas) -> Result<Self> {
        anyhow::ensure!(canvas.device_pixels().is_none(), "host CPU frame requires CPU pixels");
        Ok(Self { canvas, movies: Vec::new(),
            #[cfg(all(windows, feature = "gpu-raster"))]
            windows_device: None,
            #[cfg(all(target_os = "android", feature = "gpu-raster"))]
            device: None,
        })
    }
    /// Movie clocks advance only after the platform presents this exact frame.
    pub fn acknowledge_presented(&self) -> Result<()> {
        for receipt in &self.movies {
            receipt.surface.mark_presented(receipt.playback, receipt.time)?;
        }
        Ok(())
    }

    pub fn needs_presentation_acknowledgement(&self) -> bool { !self.movies.is_empty() }

    #[cfg(all(windows, feature = "gpu-raster"))]
    pub fn windows_device(&self) -> Option<HostWindowsDevice> {
        self.windows_device.clone().map(HostWindowsDevice)
    }

    pub fn size(&self) -> [u32; 2] {
        [self.canvas.width(), self.canvas.height()]
    }

    /// Device loss is reported to the host so it can retain the previous
    /// presentation and rebuild this composition.
    pub fn rgba(&self) -> cs2_renderer::Result<&[u8]> {
        self.canvas.try_pixels()
    }

    pub fn try_rgba(&self) -> cs2_renderer::Result<&[u8]> { self.canvas.try_pixels() }

    /// Content identity shared with the completed canvas, without a GPU readback.
    pub fn content_revision(&self) -> u64 { self.canvas.content_revision() }

    pub fn acknowledge_submission(&self) -> Result<()> {
        for receipt in &self.movies {
            receipt.surface.mark_submitted(receipt.playback, receipt.sequence, receipt.time)?;
        }
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub fn has_current_android_device(&self) -> bool {
        #[cfg(feature = "gpu-raster")]
        return super::gpu_raster::PresentationDevice::is_current(self.device.as_ref());
        #[cfg(not(feature = "gpu-raster"))]
        true
    }

    #[cfg(target_os = "android")]
    pub fn android_surface_candidate(&self, window: std::ptr::NonNull<std::ffi::c_void>) -> bool {
        #[cfg(feature = "gpu-raster")]
        return super::gpu_raster::surface_candidate(self.device.as_ref(), window);
        #[cfg(not(feature = "gpu-raster"))]
        { let _ = window; false }
    }

    #[cfg(target_os = "android")]
    /// The caller must keep a live ANativeWindow reference for the call.
    pub unsafe fn present_android_surface(
        &self, window: std::ptr::NonNull<std::ffi::c_void>, session: u64, inputs: &[(u64, u64)],
    ) -> i32 {
        #[cfg(feature = "gpu-raster")]
        return super::gpu_raster::present_canvas(self.device.as_ref(), window, &self.canvas, session, inputs);
        #[cfg(not(feature = "gpu-raster"))]
        { let _ = (window, session, inputs); 1 }
    }
}

/// Opaque scene-device identity shared with the Windows platform adapter.
#[cfg(all(windows, feature = "gpu-raster"))]
#[derive(Clone)]
pub struct HostWindowsDevice(super::gpu_raster::WindowsPresentationDevice);

#[cfg(all(windows, feature = "gpu-raster"))]
impl HostWindowsDevice {
    pub fn matches(&self, other: &Self) -> bool { self.0.matches(&other.0) }
}

/// Swapchain bound to the scene device; no window-system dependency in core.
#[cfg(all(windows, feature = "gpu-raster"))]
pub struct HostWindowsSurface(super::gpu_raster::WindowsSurface);

#[cfg(all(windows, feature = "gpu-raster"))]
impl HostWindowsSurface {
    pub fn new(target: wgpu::SurfaceTarget<'static>, size: [u32; 2], device: &HostWindowsDevice) -> Result<Self> {
        super::gpu_raster::WindowsSurface::new(target, size, &device.0).map(Self)
    }
    pub fn matches(&self, device: &HostWindowsDevice) -> bool { self.0.matches(&device.0) }
    pub fn draw(&mut self, frame: &HostPresentationFrame, size: [u32; 2]) -> Result<bool> {
        self.0.draw(&frame.canvas, size)
    }
}

const fn host_abi_text(mut hash: u64, text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        // The generator and stringify! may format types differently.
        if !bytes[index].is_ascii_whitespace() {
            hash = (hash ^ bytes[index] as u64).wrapping_mul(0x100000001b3);
        }
        index += 1;
    }
    (hash ^ b';' as u64).wrapping_mul(0x100000001b3)
}

const fn host_abi_word(mut hash: u64, value: usize) -> u64 {
    let bytes = (value as u64).to_le_bytes();
    let mut index = 0;
    while index < bytes.len() {
        hash = (hash ^ bytes[index] as u64).wrapping_mul(0x100000001b3);
        index += 1;
    }
    hash
}

// Every shared struct belongs in this declaration. The C generator rejects
// unsupported field types and emits its own target-compiled layout fingerprint.
macro_rules! host_abi_structs {
    ($(pub struct $name:ident { $(pub $field:ident: $ty:ty),* $(,)? })*) => {
        $(#[derive(Default)] #[repr(C)] pub struct $name { $(pub $field: $ty),* })*

        const fn host_layout_signature(mut hash: u64) -> u64 {
            $(
                hash = host_abi_text(hash, stringify!($name));
                hash = host_abi_word(hash, std::mem::size_of::<$name>());
                hash = host_abi_word(hash, std::mem::align_of::<$name>());
                $(
                    hash = host_abi_text(hash, stringify!($field));
                    hash = host_abi_text(hash, stringify!($ty));
                    hash = host_abi_word(hash, std::mem::offset_of!($name, $field));
                    hash = host_abi_word(hash, std::mem::size_of::<$ty>());
                    hash = host_abi_word(hash, std::mem::align_of::<$ty>());
                )*
            )*
            hash
        }
    }
}

host_abi_structs! {
    pub struct HostFrameTiming {
        pub phase_ns: [u64; HOST_FRAME_TIMING_PHASES],
    }
}

const fn host_abi_signature(names: &[&str]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut index = 0;
    while index < names.len() {
        hash = host_abi_text(hash, names[index]);
        index += 1;
    }
    host_layout_signature(hash)
}

macro_rules! host_phases {
    ($($phase:ident),* $(,)?) => {
        #[derive(Clone, Copy)]
        #[repr(u32)]
        pub(super) enum HostPhase { $($phase),* }
        pub const HOST_FRAME_TIMING_PHASES: usize = [$(stringify!($phase)),*].len();
        pub const HOST_ABI_SIGNATURE: u64 = host_abi_signature(&[$(stringify!($phase)),*]);
    };
}

// Source of truth for the generated Android C header; order is part of the ABI.
host_phases! {
    Script,
    Read,
    Decode,
    Patch,
    Compose,
    ScriptInput,
    ScriptRoot,
    ScriptChildren,
    ScriptFes,
    ScriptList,
    ScriptListRaster,
    ScriptMotionRaster,
    ScriptButton,
    ScriptRead,
    ScriptParse,
    OpenScan,
    OpenInitialize,
    OpenStartup,
    ComposeLayers,
    ComposeText,
    ComposeEmote,
    ComposeTransition,
    ComposePlane,
    ComposeKx,
    ComposeResourceRedraw,
}

#[cfg(test)]
mod host_abi_tests {
    use super::*;

    #[test]
    fn shared_structure_signature_uses_actual_layout_and_normalized_types() {
        assert_eq!(host_abi_text(7, "[u64; HOST_FRAME_TIMING_PHASES]"),
            host_abi_text(7, "[u64;HOST_FRAME_TIMING_PHASES]"));
        assert_ne!(host_abi_text(7, "[u64;HOST_FRAME_TIMING_PHASES]"),
            host_abi_text(7, "[i64;HOST_FRAME_TIMING_PHASES]"));
        assert_ne!(host_abi_word(7, 8), host_abi_word(7, 4));
        // The centralized check compiles the generated header with the C
        // compiler and compares this value with CS2_HOST_ABI_SIGNATURE.
        println!("CS2_HOST_ABI_SIGNATURE={HOST_ABI_SIGNATURE:016x} size={} align={} offset={}",
            std::mem::size_of::<HostFrameTiming>(), std::mem::align_of::<HostFrameTiming>(),
            std::mem::offset_of!(HostFrameTiming, phase_ns));
    }
}

#[derive(Default)]
struct TimingState {
    sample: HostFrameTiming,
    active: Option<(HostPhase, Instant)>,
}

thread_local! {
    static FRAME_TIMING: RefCell<Option<TimingState>> = const { RefCell::new(None) };
}

struct TimingCapture(Option<TimingState>);

impl Drop for TimingCapture {
    fn drop(&mut self) {
        FRAME_TIMING.with(|state| *state.borrow_mut() = self.0.take());
    }
}

impl HostFrameTiming {
    pub fn capture<T>(operation: impl FnOnce() -> T) -> (T, Self) {
        let previous = FRAME_TIMING.with(|state| state.replace(Some(TimingState::default())));
        let _capture = TimingCapture(previous);
        let result = operation();
        let sample = FRAME_TIMING.with(|state| state.take().unwrap_or_default().sample);
        (result, sample)
    }
}

impl TimingState {
    fn switch(&mut self, next: Option<HostPhase>) -> Option<HostPhase> {
        let now = Instant::now();
        let previous = self.active.map(|(phase, start)| {
            let slot = &mut self.sample.phase_ns[phase as usize];
            *slot += now.duration_since(start).as_nanos() as u64;
            phase
        });
        self.active = next.map(|phase| (phase, now));
        previous
    }
}

pub(super) struct HostPhaseTimer(Option<Option<HostPhase>>);

impl Drop for HostPhaseTimer {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            FRAME_TIMING.with(|state| {
                if let Some(timing) = state.borrow_mut().as_mut() {
                    timing.switch(previous);
                }
            });
        }
    }
}

fn measure_phase(phase: HostPhase, script_only: bool) -> HostPhaseTimer {
    HostPhaseTimer(FRAME_TIMING.with(|state| {
        let mut state = state.borrow_mut();
        let timing = state.as_mut()?;
        if script_only && !timing.active.is_some_and(|(parent, _)| {
            matches!(parent, HostPhase::Script)
                || (HostPhase::ScriptInput as usize..=HostPhase::ScriptButton as usize).contains(&(parent as usize))
        }) {
            return None;
        }
        Some(timing.switch(Some(phase)))
    }))
}

pub(super) fn measure_host_phase(phase: HostPhase) -> HostPhaseTimer {
    measure_phase(phase, false)
}

pub(super) fn measure_host_operation<T>(phase: HostPhase, operation: impl FnOnce() -> T) -> T {
    let _timing = measure_host_phase(phase);
    operation()
}

pub(super) fn measure_script_detail(phase: HostPhase) -> HostPhaseTimer {
    measure_phase(phase, true)
}

impl HeadlessPlayer {
    /// Content identity for hosts that retain the previous completed frame.
    pub fn host_frame_revision(&self) -> u64 { self.canvas.content_revision() }

    pub fn host_presentation_frame(&mut self) -> HostPresentationFrame {
        HostPresentationFrame {
            canvas: self.canvas.share_snapshot(),
            movies: self.movie_host.scene_movie_presentations(),
            #[cfg(all(target_os = "android", feature = "gpu-raster"))]
            device: super::gpu_raster::PresentationDevice::current(),
            #[cfg(all(windows, feature = "gpu-raster"))]
            windows_device: super::gpu_raster::WindowsPresentationDevice::current(&self.canvas),
        }
    }

    /// Wall-clock work limits are opt-in. Offline replay stays deterministic.
    pub fn set_host_iteration_work_budget(&mut self, budget: Option<Duration>) {
        self.host_work_budget = budget;
    }

    pub fn enable_host_tick_pacing(&mut self) {
        self.host_tick_pacer = Some(super::host_pacing::TickPacer::new(Instant::now()));
    }

    pub fn host_tick_delay(&mut self, reset: bool) -> Duration {
        let now = Instant::now();
        let Some(pacer) = &mut self.host_tick_pacer else { return Duration::ZERO; };
        if reset || self.data_services.host_pause.paused { pacer.reset(now); }
        pacer.delay(now)
    }

    pub fn fast_forward_preview_skipped(&self) -> bool { self.fast_forward_preview_skipped }

    pub fn host_fast_forward_active(&self) -> bool { self.data_services.fast_forward }

    /// Enable the hardware raster backend on this interactive host thread.
    pub fn enable_host_gpu_raster() {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        super::gpu_raster::enable();
    }

    #[cfg(target_os = "android")]
    pub fn maintain_host_gpu_memory(&self) {
        #[cfg(feature = "gpu-raster")]
        let _gpu_session = super::gpu_raster::enter_context(&self.gpu_context);
        #[cfg(feature = "gpu-raster")]
        super::gpu_raster::maintain_android_memory(!self.frame_in_progress());
    }

    /// Allow interactive frames to use completed CPU poses from background workers.
    pub fn enable_host_emote_pose_jobs(&mut self) {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        self.data_services.emote.enable_pose_jobs();
    }

    /// Release DX12 objects before the Windows thread begins TLS teardown.
    #[cfg(windows)]
    pub fn disable_host_gpu_raster() {
        #[cfg(feature = "gpu-raster")]
        super::gpu_raster::disable();
    }

    /// Latest completed hardware raster batch on this host thread.
    pub fn latest_host_gpu_timing() -> Option<(u64, u64)> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        return super::gpu_raster::latest_gpu_timing();
        #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
        None
    }

    pub fn host_device_frame_revision(&self) -> Option<u64> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        return super::gpu_raster::frame_revision(&self.canvas);
        #[cfg(not(all(feature = "gpu-raster", any(windows, target_os = "android"))))]
        None
    }

    #[cfg(target_os = "android")]
    pub fn detach_android_surface() {
        #[cfg(feature = "gpu-raster")]
        super::gpu_raster::detach();
    }

    #[cfg(target_os = "android")]
    pub fn set_android_vulkan_display_stats(enabled: bool) {
        #[cfg(feature = "gpu-raster")]
        super::gpu_raster::set_display_stats_enabled(enabled);
        #[cfg(not(feature = "gpu-raster"))]
        let _ = enabled;
    }

    #[cfg(target_os = "android")]
    pub fn android_vulkan_display_stats() -> Option<[u64; 7]> {
        #[cfg(feature = "gpu-raster")]
        return super::gpu_raster::display_stats();
        #[cfg(not(feature = "gpu-raster"))]
        None
    }

    pub fn disable_script_evidence_capture(&mut self) {
        self.capture_script_evidence = false;
    }

    pub fn set_host_windowed_mode(&mut self, mode: u32) {
        self.data_services.configuration.set_actual_window_mode(mode);
        self.data_services.fes_settings.windowed_mode = Some(mode);
        self.data_services.fes_settings.set_presented_fullscreen(u32::from(mode == 0));
    }

    pub fn frame_in_progress(&self) -> bool {
        self.frame_phase != PlayerFramePhase::Start
    }

    pub fn quit_requested(&self) -> bool {
        self.state.input.quit_requested || self.data_services.host_quit_requested
    }

    /// Borrow the completed CPU frame. Hosts on the engine thread can copy it
    /// without allocating and hashing a diagnostic FrameSnapshot every frame.
    pub fn frame_rgba(&self) -> cs2_renderer::Result<&[u8]> {
        self.canvas.try_pixels()
    }

    pub fn try_frame_rgba(&self) -> cs2_renderer::Result<&[u8]> {
        self.canvas.try_pixels()
    }

    pub(super) fn message_plane_rgb_probe(
        &self,
        object: &cs2_runtime::message_object::MessageObject,
        node: &super::SceneNode,
        submitted: &cs2_renderer::Canvas,
    ) -> Option<((usize, usize), [i32; 2], (usize, usize))> {
        let (registered_size, registered_offset) = object.registered_geometry()?;
        let size = if node.initialized { node.size } else { registered_size.map(|val| val as f32) };
        if !node.visible || node.scale[..2] != [1.0, 1.0] || node.color != u32::MAX
            || node.overlay_color != 0 || size != [submitted.width() as f32, submitted.height() as f32]
            || node.position.iter().any(|coordinate| !coordinate.is_finite())
        {
            return None;
        }
        let current_offset = object.configuration()?.canvas_offset();
        let draw_origin = [0, 1].map(|axis| (node.position[axis] as i32).wrapping_add(registered_offset[axis]));
        let mut tested = 0;
        let mut matched = 0;
        let mut texture_clipped = 0;
        let mut viewport_clipped = 0;
        for (index, pixel) in submitted.pixels().chunks_exact(4).enumerate().filter(|(_, pixel)| pixel[3] == 255) {
            let local = [(index % submitted.width() as usize) as i64, (index / submitted.width() as usize) as i64];
            let shifted = [0, 1].map(|axis| local[axis] + i64::from(current_offset[axis]) - i64::from(registered_offset[axis]));
            if !(0..i64::from(submitted.width())).contains(&shifted[0])
                || !(0..i64::from(submitted.height())).contains(&shifted[1])
            {
                texture_clipped += 1;
                continue;
            }
            let screen = [0, 1].map(|axis| draw_origin[axis].wrapping_add(shifted[axis] as i32));
            if let Ok(output) = self.canvas.pixel(screen[0], screen[1]) {
                tested += 1;
                matched += usize::from([output.r, output.g, output.b] == pixel[..3]);
            } else {
                viewport_clipped += 1;
            }
        }
        Some(((matched, tested), draw_origin, (texture_clipped, viewport_clipped)))
    }

    pub fn host_composition_diagnostic(&self) -> String {
        use std::fmt::Write;

        let planes = &self.data_services.planes;
        let mut out = String::new();
        for node in self.scene_nodes.values().filter(|node| node.kind == 2 && node.initialized) {
            let source = planes.source_position(node.id, 1);
            let sample = source.and_then(|origin| {
                let x = (origin[0] + node.size[0] / 2.0) as i32;
                let y = (origin[1] + node.size[1] / 2.0) as i32;
                self.graphics_canvas.pixel(x, y).ok().or_else(|| {
                    planes.vram_overflow.as_ref()?.pixel(x.try_into().ok()?, y.try_into().ok()?)
                })
            });
            let depth = super::plane_native::plane_depth(node, planes);
            let shape = planes.state(node.id).map(|state| state.shape);
            let _ = writeln!(out,
                "plane {} {} parent={} visible={} shape={shape:?} position={:?} size={:?} depth={depth} color={:#010x} source={source:?} sample={sample:?}",
                node.id, node.name, node.parent, node.visible, node.position, node.size, node.color);
        }
        for (&id, object) in self.data_services.messages.objects() {
            let Some(node) = self.scene_nodes.get(&id) else { continue };
            let Some(surface) = self.data_services.message_device.surface(id as i32) else { continue };
            let task = self.data_services.tasks.message_task_state(id);
            let geometry = object.registered_geometry();
            let submitted_alpha = surface.submitted.pixels().chunks_exact(4)
                .filter(|pixel| pixel[3] != 0).count();
            let projected = self.project_message_plane(node).ok();
            let projected_position = projected.as_ref().map(|plane| plane.position);
            let opaque_final_rgb_probe = projected.as_deref()
                .and_then(|node| self.message_plane_rgb_probe(object, node, surface.submitted));
            let opaque_final_rgb_matches = opaque_final_rgb_probe.map(|probe| probe.0);
            let draw_origin = opaque_final_rgb_probe.map(|probe| probe.1);
            let opaque_texture_viewport_clipped = opaque_final_rgb_probe.map(|probe| probe.2);
            let _ = writeln!(out,
                "message plane {id} {} kind={} parent={} visible={} position={:?} size={:?} scale={:?} color={:#010x} overlay={:#010x} task={task:?} geometry={geometry:?} generation={} submitted_alpha={submitted_alpha} opaque_final_rgb_matches={opaque_final_rgb_matches:?} projected_position={projected_position:?} draw_origin={draw_origin:?} opaque_texture_viewport_clipped={opaque_texture_viewport_clipped:?}",
                node.name, node.kind, node.parent, node.visible, node.position, node.size,
                node.scale, node.color, node.overlay_color, surface.generation);
        }
        for (id, list) in &self.data_services.tasks.fes.platform.lists {
            let output = self.image_handles.get(&list.output);
            let _ = writeln!(out, "list {id} size={:?} offset={:?} enabled={} submit={} force={} nonzero_alpha={:?}",
                list.size, list.offset, list.enabled, list.submit, list.force,
                output.map(|frame| frame.pixels().chunks_exact(4).filter(|pixel| pixel[3] != 0).count()));
            for ((owner, name), layer) in list.layers.iter().filter(|(_, layer)| layer.options.visible) {
                let _ = writeln!(out, "layer {owner} {name:?} position={:?} size=[{}, {}] depth={} opacity={} clip={:?} nonzero_alpha={}",
                    layer.options.position, layer.frame.width(), layer.frame.height(), layer.priority,
                    layer.options.opacity, layer.options.clip,
                    layer.frame.pixels().chunks_exact(4).filter(|pixel| pixel[3] != 0).count());
            }
        }
        out
    }

    /// Small state capture for live diagnostics. Never reads back a GPU frame.
    pub fn host_runtime_diagnostic(&self) -> String {
        use std::fmt::Write;

        let mut out = self.host_tick_state();
        let root_pc = self.vm.as_ref().map(|vm| vm.instruction_pointer);
        let _ = writeln!(out, " root_pc={root_pc:x?} movie_count={}", self.movie_playbacks.len());
        self.write_cst_runtime_diagnostic(&mut out);
        let fes = &self.data_services.tasks.fes;
        for (owner, name, runtime, wait_key) in fes.story_runtimes().take(16) {
            let Some(driver) = &runtime.driver else { continue };
            let block = String::from_utf8_lossy(driver.interpreter.current_block());
            let (section, line) = driver.interpreter.position();
            let _ = writeln!(out, "fes owner={owner} name={:?} block={:?} section={section} line={line} pending={} wait_key={wait_key} redraw={}",
                String::from_utf8_lossy(&name[..name.len().min(100)]), block.chars().take(100).collect::<String>(),
                driver.has_pending_handler(), driver.force_redraw_pending);
        }
        for (id, list) in fes.platform.lists.iter().take(16) {
            let _ = writeln!(out, "list id={id} offset={:?} enabled={} submit={} force={} layers={}",
                list.offset, list.enabled, list.submit, list.force, list.layers.len());
        }
        out
    }

    /// Interactive hosts retain recent diagnostic context instead of keeping
    /// every native call for an entire multi-hour game in memory. CLI evidence
    /// collection leaves its original, complete event stream unchanged.
    pub fn limit_host_diagnostics(&mut self, event_limit: usize, log_limit: usize) {
        if self.events.len() > event_limit.saturating_mul(2) {
            self.events.drain(..self.events.len().saturating_sub(event_limit));
        }
        if self.log.len() > log_limit.saturating_mul(2) {
            self.log.drain(..self.log.len().saturating_sub(log_limit));
        }
    }

    pub fn apply_host_input(&mut self, event: InputEvent) -> Result<()> {
        if (self.frame_in_progress() || self.audio_input_deferred)
            && !matches!(event, InputEvent::FocusChanged(_) | InputEvent::QuitRequested)
        {
            if self.data_services.pending_host_input.len() >= 4096 {
                anyhow::bail!("platform input queue exceeds 4096 events");
            }
            self.data_services.pending_host_input.push_back(event);
            return Ok(());
        }
        if let InputEvent::KeyDown(InputKey::MouseButton(button)) = &event
            && self.state.input.mouse_button_pressed(*button)
        {
            return Ok(());
        }
        let focus = if let InputEvent::FocusChanged(value) = &event { Some(*value) } else { None };
        if focus.is_some() { self.host_tick_delay(true); }
        self.observe_host_device_input(&event)?;
        match &event {
            InputEvent::KeyDown(InputKey::MouseButton(button)) => {
                let code = match button { 0 => Some(2), 1 => Some(3), _ => None };
                if let Some(code) = code {
                    self.queue_message([code, self.state.input.cursor_x as u32, self.state.input.cursor_y as u32, 0]);
                    self.queue_host_fes_event(code, &event);
                }
            }
            InputEvent::KeyUp(InputKey::MouseButton(button)) => {
                if let Some(code) = match button { 0 => Some(4), 1 => Some(5), _ => None } {
                    self.queue_host_fes_event(code, &event);
                }
            }
            InputEvent::KeyDown(InputKey::MouseWheel(delta)) if *delta != 0 => {
                self.queue_host_fes_event(if *delta > 0 { 6 } else { 7 }, &event);
            }
            InputEvent::KeyDown(InputKey::Keyboard(key)) if !self.state.input.key_pressed(*key) => {
                if matches!(key, 13 | 32) {
                    self.queue_message([2, 0, 0, 0]);
                    self.queue_host_fes_event(2, &event);
                } else if let Some(code) = arrow_event(*key) {
                    self.queue_host_fes_event(code, &event);
                }
            }
            InputEvent::KeyUp(InputKey::Keyboard(key)) => {
                if let Some(code) = arrow_event(*key) { self.queue_host_fes_event(code + 4, &event); }
            }
            _ => {}
        }
        self.state.apply_input(event);
        if let Some(focused) = focus {
            let suspended = self.data_services.configuration.window_sound_suspended(focused);
            self.set_window_audio_suspended(suspended)?;
        }
        Ok(())
    }

    pub const FAST_FORWARD_KEY: u32 = 0x11;

    /// Opt into the resource policy for hosts that drive held Ctrl. A zero
    /// memory reading uses the conservative E-mote working-set budget.
    pub fn enable_host_fast_forward(&mut self, available_memory_bytes: u64) -> usize {
        const GIB: u64 = 1024 * 1024 * 1024;
        self.data_services.fast_forward_enabled = true;
        self.data_services.image_manager.enable_resident_byte_budget();
        let model_budget = if available_memory_bytes >= 4 * GIB {
            (available_memory_bytes / 8).min(GIB) as usize
        } else if available_memory_bytes == 0 {
            96 * 1024 * 1024
        } else {
            (available_memory_bytes / 16).min(96 * 1024 * 1024) as usize
        };
        self.data_services.emote.set_model_cache_budget(model_budget);
        self.log.push(format!(
            "fast_forward_policy available_bytes={available_memory_bytes} emote_cache_bytes={model_budget}"
        ));
        model_budget
    }

    pub(super) fn sync_host_fast_forward(&mut self) -> Result<()> {
        let active = self.data_services.fast_forward_enabled
            && self.state.input.key_pressed(Self::FAST_FORWARD_KEY);
        if active != self.data_services.fast_forward {
            if active {
                self.with_host(|host| Ok(host.release_fast_forward_sounds()?))?;
            }
            self.data_services.fast_forward = active;
            self.fast_forward_presented_at = None;
            super::perf_detail::fast_forward_state(active);
            self.data_services.image_manager.set_fast_forward(active);
            self.data_services.ordinary.set_fast_forward(active);
            self.log.push(format!(
                "fast_forward_state frame={} active={active}",
                self.state.clock.frame.saturating_add(1)
            ));
        }
        Ok(())
    }

    pub(super) fn apply_pending_host_input(&mut self) -> Result<()> {
        if self.audio_input_deferred { return Ok(()); }
        while let Some(event) = self.data_services.pending_host_input.pop_front() {
            self.apply_host_input(event)?;
        }
        Ok(())
    }

    /// One UI iteration may only finish part of a script frame. Device polling
    /// continues, while input edge bits are committed only after that frame
    /// really finishes. The next frame consumes events queued during a yield.
    pub fn advance_host_frame(&mut self, instruction_budget: usize) -> Result<bool> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        let _gpu_session = super::gpu_raster::enter_context(&self.gpu_context);
        self.poll_host_scene_render_jobs()?;
        let slice = self.host_work_budget.map(super::host_work_budget::Scope::enter);
        let result = self.advance_host_frame_in_slice(instruction_budget);
        self.host_frame_budget_yielded = matches!(result, Ok(false))
            && self.frame_phase != PlayerFramePhase::Render
            && !self.data_services.host_pause.paused
            && slice.as_ref().is_some_and(super::host_work_budget::Scope::yielded);
        result
    }

    /// Schedule another host iteration immediately after a cooperative CPU
    /// timeslice. A pending external operation gets a delay before polling.
    pub fn host_frame_retry_delay_ms(&self) -> u32 {
        u32::from(!self.host_frame_budget_yielded)
    }

    fn advance_host_frame_in_slice(&mut self, instruction_budget: usize) -> Result<bool> {
        #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
        super::gpu_raster::maintain_device(!self.frame_in_progress());
        #[cfg(target_os = "android")]
        self.maintain_host_gpu_memory();
        let instruction_budget = if self.host_work_budget.is_some() {
            instruction_budget.min(super::host_work_budget::INTERACTIVE_INSTRUCTION_SLICE)
        } else {
            instruction_budget
        };
        {
            let _timing = measure_host_phase(HostPhase::Script);
            if !self.advance_posted_window_commands(instruction_budget)? { return Ok(false); }
        }
        if self.quit_requested() { return Ok(false); }
        self.movie_host.poll()?;
        if self.frame_in_progress() && !self.data_services.host_pause.paused {
            // Fresh and host-paused frames poll inside run_frames. An
            // interrupted phase stays live and still needs completions.
            self.audio_host.poll()?;
        }
        let before = self.state.clock.frame;
        let continued = self.frame_in_progress();
        self.run_frames(1, instruction_budget)?;
        let completed = !self.frame_in_progress() && (continued || self.state.clock.frame != before);
        if completed && !self.audio_input_deferred { self.state.input.commit(); }
        if completed && let Some(pacer) = &mut self.host_tick_pacer { pacer.completed(Instant::now()); }
        Ok(completed)
    }

    pub fn advance_host_frame_with_retries(&mut self, instruction_budget: usize) -> Result<bool> {
        let _slice = self.host_work_budget.map(super::host_work_budget::Scope::enter);
        let start = Instant::now();
        if self.advance_host_frame(instruction_budget)? { return Ok(true); }
        for _ in 0..3 {
            // A retained Render phase is already waiting on its first exact
            // pose. Check it again on the next host iteration.
            if !self.frame_in_progress() || self.quit_requested() || self.data_services.host_pause.paused
                || self.frame_phase == PlayerFramePhase::Render
                || super::host_work_budget::exhausted()
                || start.elapsed() >= Duration::from_millis(2)
            { break; }
            if self.advance_host_frame(instruction_budget)? { return Ok(true); }
        }
        Ok(false)
    }
}

fn arrow_event(key: u32) -> Option<u32> {
    match key { 38 => Some(11), 40 => Some(12), 37 => Some(13), 39 => Some(14), _ => None }
}
