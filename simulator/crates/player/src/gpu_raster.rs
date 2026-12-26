//! Shared raster operations for the logical canvas.
//!
//! Ordered draws can retain a device-owned frame until an actual CPU consumer
//! requests it. The packed path keeps recovery pixels until readback succeeds.

use anyhow::{Context, Result, bail};
use cs2_renderer::{BlendMode, Canvas, CanvasReadback, FrameAsset, FramePixelIdentity, ImageDrawOptions, Rect, RgbaFrame, ScaleFilter, SceneAtlas, WipeStep};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering}, mpsc};
use std::time::{Duration, Instant};
use super::perf_detail::{GpuDecision, ReadbackKind, ReadbackTimer, list_gpu_decision};
use super::list_native::readback::{CompletedReadback, DirtyReadback, RenderRevision};

#[path = "gpu_raster_atlas.rs"]
mod atlas;
#[path = "gpu_raster_readback.rs"]
mod readback;
#[path = "gpu_compute_scene.rs"]
mod compute_scene;
use atlas::{AtlasTexture, RasterUploads, atlas_array, atlas_dimensions, atlas_version};
use readback::{ReadbackBuffers, report_readback_failure};

#[cfg(all(test, windows))]
#[path = "gpu_regression_benchmark.rs"]
mod regression_benchmark;

#[cfg(target_os = "android")]
#[path = "gpu_raster_present.rs"]
mod present;
#[cfg(any(target_os = "android", test))]
#[path = "gpu_raster_memory.rs"]
mod memory;
#[cfg(target_os = "android")]
pub(super) use memory::maintain as maintain_android_memory;
#[cfg(target_os = "android")]
pub(super) use present::{PresentationDevice, candidate as surface_candidate, detach, display_stats, present_canvas, set_display_stats_enabled};

// wgpu 27 keeps validation scopes on the device stack. Cold shader creation
// and Surface setup must pair their push/pop across logic/render/present threads.
// Normal frame encoding and submission never acquire this lock.
fn lock_validation_scope() -> std::sync::MutexGuard<'static, ()> {
    static VALIDATION_SCOPE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    VALIDATION_SCOPE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

static SURFACE_CONFIGURATION: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn submit_gpu_commands(
    queue: &wgpu::Queue, commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
) -> wgpu::SubmissionIndex {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Submit, 1);
    let _configuration = SURFACE_CONFIGURATION.read().unwrap_or_else(|error| error.into_inner());
    queue.submit(commands)
}

fn profiled_bind_group(gpu_device: &wgpu::Device, descriptor: &wgpu::BindGroupDescriptor<'_>) -> wgpu::BindGroup {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Binding, 1);
    gpu_device.create_bind_group(descriptor)
}

fn profiled_command_encoder(gpu_device: &wgpu::Device, descriptor: &wgpu::CommandEncoderDescriptor<'_>) -> wgpu::CommandEncoder {
    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::Encoder, 1);
    gpu_device.create_command_encoder(descriptor)
}

#[path = "gpu_emote.rs"]
mod emote_raster;

#[path = "gpu_scene_triangles.rs"]
mod scene_triangles;
#[path = "gpu_effekseer.rs"]
pub(crate) mod effekseer;
#[path = "gpu_model_mesh.rs"]
pub(crate) mod model_mesh;
#[path = "gpu_native_raster.rs"]
mod native_raster;
#[cfg(windows)]
#[path = "gpu_windows_present.rs"]
mod windows_present;
#[cfg(windows)]
pub(super) use windows_present::{WindowsPresentationDevice, WindowsSurface};
pub(super) use scene_triangles::{SceneTriangle, SceneVertex, draw_scene_triangles};

#[derive(Clone, Copy)]
struct SceneDrawContext {
    task: u32,
    kind: u32,
    renderer: &'static str,
}

impl Default for SceneDrawContext {
    fn default() -> Self { Self { task: 0, kind: 0, renderer: "unspecified" } }
}

#[derive(Default)]
struct RasterThreadState {
    scene: std::sync::Mutex<SceneDrawContext>,
    packed_scene: AtomicBool,
    #[cfg(windows)]
    deferred: AtomicBool,
}

#[derive(Default)]
struct RasterSessionState {
    threads: std::sync::Mutex<HashMap<std::thread::ThreadId, Arc<RasterThreadState>>>,
    #[cfg(windows)]
    window_output: AtomicBool,
    #[cfg(target_os = "android")]
    presentation: present::PresentationContext,
}

impl RasterSessionState {
    fn thread_state(&self) -> Arc<RasterThreadState> {
        self.threads.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(std::thread::current().id()).or_default().clone()
    }
}

struct RasterSelection {
    context: RasterContext,
    thread: Arc<RasterThreadState>,
}

impl RasterSelection {
    fn new(context: RasterContext) -> Self {
        let thread = context.session.thread_state();
        Self { context, thread }
    }
}

fn current_thread_state() -> Arc<RasterThreadState> {
    RASTER_CONTEXT.with_borrow(|selected| selected.thread.clone())
}

/// Compute model/effect receivers retain their exact integer/depth rules. Keep
/// ordinary layers in that same device format for a mixed scene, so drawing a
/// text or image layer cannot force a full-frame pack/seed round trip.
pub(super) struct PackedSceneScope {
    previous: bool,
    owner: Arc<RasterThreadState>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl PackedSceneScope {
    pub(super) fn begin(prefer_packed: bool) -> Self {
        let owner = current_thread_state();
        let previous = owner.packed_scene.swap(prefer_packed, Ordering::Relaxed);
        Self { previous, owner, _thread: std::marker::PhantomData }
    }
}

impl Drop for PackedSceneScope {
    fn drop(&mut self) { self.owner.packed_scene.store(self.previous, Ordering::Relaxed); }
}

fn native_raster_configured() -> bool {
    !std::env::var_os("CS2_GPU_NATIVE_RASTER").is_some_and(|value| value == "0")
}

fn native_raster_requested() -> bool {
    native_raster_configured() && RASTER_CONTEXT.with_borrow(|selected|
        !selected.thread.packed_scene.load(Ordering::Relaxed))
}

pub(super) struct SceneDrawScope {
    previous: SceneDrawContext,
    owner: Arc<RasterThreadState>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for SceneDrawScope {
    fn drop(&mut self) {
        *self.owner.scene.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = self.previous;
    }
}

fn replace_scene_context(update: impl FnOnce(&mut SceneDrawContext)) -> SceneDrawScope {
    let owner = current_thread_state();
    let previous = {
        let mut scene = owner.scene.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = *scene;
        update(&mut scene);
        previous
    };
    SceneDrawScope { previous, owner, _thread: std::marker::PhantomData }
}

pub(super) fn scene_draw_scope(task: u32, kind: u32) -> SceneDrawScope {
    replace_scene_context(|scene| *scene = SceneDrawContext { task, kind, renderer: "scene_node" })
}

pub(super) fn scene_renderer_scope(renderer: &'static str) -> SceneDrawScope {
    replace_scene_context(|scene| scene.renderer = renderer)
}

fn scene_context() -> String {
    let owner = current_thread_state();
    let context = owner.scene.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    format!("task={} kind={} renderer={}", context.task, context.kind, context.renderer)
}

pub(super) fn scene_cpu_fallback(reason: &str) {
    static REPORTED: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    let message = format!("draw=scene_triangles backend=cpu {} reason={reason}", scene_context());
    if let Ok(mut reported) = REPORTED.lock() && reported.len() < 128 && reported.insert(message.clone()) {
        report(&message);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RasterStatus {
    NotCreated,
    Ready,
    Disabled,
    Recovering,
    InitializationFailed,
}

thread_local! {
    // A selector only; all device and session state is owned by its context.
    static RASTER_CONTEXT: RefCell<RasterSelection> = RefCell::new(RasterSelection::new(RasterContext {
        raster: Arc::new(std::sync::Mutex::new(None)),
        recovery: Arc::new(std::sync::Mutex::new(RecoveryState::default())),
        emote: emote_raster::EmoteContext::default(),
        session: Arc::new(RasterSessionState::default()),
        #[cfg(target_os = "android")]
        cache_budget: Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX)),
    }));
}

struct RecoveryState {
    status: RasterStatus,
    retry_at: Option<Instant>,
    #[cfg(target_os = "android")]
    memory_retry_at: Option<Instant>,
}

impl Default for RecoveryState {
    fn default() -> Self {
        Self { status: RasterStatus::NotCreated, retry_at: None,
            #[cfg(target_os = "android")]
            memory_retry_at: None,
        }
    }
}

struct DeviceRetry;
static DEVICE_RETRY_AT: DeviceRetry = DeviceRetry;
impl DeviceRetry {
    fn get(&self) -> Option<Instant> { with_recovery(|state| state.retry_at) }
    fn set(&self, value: Option<Instant>) { with_recovery(|state| state.retry_at = value); }
}

fn with_recovery<T>(operation: impl FnOnce(&mut RecoveryState) -> T) -> T {
    let state = RASTER_CONTEXT.with_borrow(|selected| selected.context.recovery.clone());
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    operation(&mut state)
}

#[derive(Clone)]
pub(super) struct RasterContext {
    raster: Arc<std::sync::Mutex<Option<Raster>>>,
    recovery: Arc<std::sync::Mutex<RecoveryState>>,
    emote: emote_raster::EmoteContext,
    session: Arc<RasterSessionState>,
    #[cfg(target_os = "android")]
    cache_budget: Arc<std::sync::atomic::AtomicUsize>,
}

// Preserve the existing narrow access scopes while allowing the render worker
// and native canvas operations to use one device and one set of resource pools.
struct RasterSlot;
static RASTER: RasterSlot = RasterSlot;

struct RasterHold(Option<Instant>);

impl RasterHold {
    fn begin() -> Self {
        Self(crate::perf_detail::gpu_profiling_active().then(Instant::now))
    }
}

impl Drop for RasterHold {
    fn drop(&mut self) {
        if let Some(started) = self.0 {
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RasterHoldUs,
                started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
        }
    }
}

impl RasterSlot {
    fn try_with_borrow_mut<T>(&self, operation: impl FnOnce(&mut Option<Raster>) -> T) -> Option<T> {
        let context = capture_context();
        let mut guard = match context.raster.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::RasterBusy, 1);
                return None;
            }
        };
        let _hold = RasterHold::begin();
        Some(operation(&mut guard))
    }

    fn with_borrow<T>(&self, operation: impl FnOnce(&Option<Raster>) -> T) -> T {
        let context = capture_context();
        let guard = context.raster.lock().unwrap_or_else(|error| error.into_inner());
        let _hold = RasterHold::begin();
        operation(&guard)
    }

    fn with_borrow_mut<T>(&self, operation: impl FnOnce(&mut Option<Raster>) -> T) -> T {
        let context = capture_context();
        let mut guard = context.raster.lock().unwrap_or_else(|error| error.into_inner());
        let _hold = RasterHold::begin();
        operation(&mut guard)
    }

    fn replace(&self, value: Option<Raster>) -> Option<Raster> {
        self.with_borrow_mut(|slot| std::mem::replace(slot, value))
    }
}

pub(super) fn capture_context() -> RasterContext {
    RASTER_CONTEXT.with_borrow(|selected| selected.context.clone())
}

pub(super) fn install_context(context: RasterContext) {
    emote_raster::install_emote_context(context.emote.clone());
    RASTER_CONTEXT.set(RasterSelection::new(context));
}

#[cfg(target_os = "android")]
pub(super) fn set_host_cache_budget(context: &RasterContext, bytes: usize, severe: bool) {
    context.cache_budget.store(bytes, Ordering::Release);
    let _session = enter_context(context);
    RASTER.with_borrow_mut(|slot| {
        if let Some(raster) = slot {
            raster.apply_android_cache_budget(bytes, severe);
        }
    });
}

/// Device caches are shared, while every player owns its transient pose state.
pub(super) fn fork_session_context() -> RasterContext {
    let mut context = capture_context();
    context.emote = emote_raster::EmoteContext::default();
    let session = Arc::new(RasterSessionState::default());
    #[cfg(windows)]
    session.window_output.store(context.session.window_output.load(Ordering::Relaxed), Ordering::Relaxed);
    context.session = session;
    context
}

pub(super) struct RasterContextScope {
    previous: Option<RasterContext>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub(super) fn enter_context(context: &RasterContext) -> RasterContextScope {
    let previous = capture_context();
    if Arc::ptr_eq(&previous.session, &context.session) {
        return RasterContextScope { previous: None,
            _thread: std::marker::PhantomData };
    }
    install_context(context.clone());
    RasterContextScope { previous: Some(previous),
        _thread: std::marker::PhantomData }
}

impl Drop for RasterContextScope {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() { install_context(previous); }
    }
}

fn set_raster_status(status: RasterStatus) {
    with_recovery(|current| current.status = status);
}

fn missing_emote_raster_reason(status: RasterStatus) -> &'static str {
    match status {
        RasterStatus::NotCreated => "Raster has not been created",
        RasterStatus::Ready => "Raster slot is empty despite ready status",
        RasterStatus::Disabled => "Raster is disabled or was discarded after a device error",
        RasterStatus::Recovering => "Raster is waiting to rebuild a lost device",
        RasterStatus::InitializationFailed => "Raster initialization failed",
    }
}

pub(super) fn emote_missing_raster_reason() -> &'static str {
    with_recovery(|state| missing_emote_raster_reason(state.status))
}

pub(super) fn enable() -> bool {
    if available() { return true; }
    DEVICE_RETRY_AT.set(None);
    #[cfg(target_os = "android")]
    memory::clear_recovery();
    let raster = match Raster::new() {
        Ok(mut raster) => {
            if raster.direct_output_enabled() {
                // Device startup is outside the first particle or movie frame.
                let _ = raster.prepare_scene_triangles("prewarm");
                raster.prewarm_pose_jobs();
            }
            set_raster_status(RasterStatus::Ready);
            Some(raster)
        }
        Err(error) => {
            set_raster_status(RasterStatus::InitializationFailed);
            report(&format!("backend=cpu reason={error:#}"));
            None
        }
    };
    let ready = raster.is_some();
    #[cfg(target_os = "android")]
    drop(RASTER.with_borrow_mut(|slot| {
        let budget = capture_context().cache_budget.load(Ordering::Acquire);
        let mut raster = raster;
        if budget != usize::MAX && let Some(raster) = &mut raster {
            raster.apply_android_cache_budget(budget, false);
        }
        std::mem::replace(slot, raster)
    }));
    #[cfg(not(target_os = "android"))]
    drop(RASTER.replace(raster));
    ready
}

pub(super) fn open_with_device<T>(open: impl FnOnce() -> T) -> T {
    if available() { return open(); }
    let context = capture_context();
    match std::thread::Builder::new().name("cs2-gpu-open".into()).spawn(move || {
        let _scope = enter_context(&context);
        enable();
    }) {
        Ok(worker) => {
            let result = open();
            if worker.join().is_err() { report("backend=cpu reason=device initialization worker stopped"); }
            result
        }
        Err(_) => {
            enable();
            open()
        }
    }
}

#[cfg(windows)]
pub(super) fn disable() {
    DEVICE_RETRY_AT.set(None);
    let raster = RASTER.with_borrow_mut(Option::take);
    set_raster_status(RasterStatus::Disabled);
    drop(raster);
}

pub(super) fn maintain_device(at_frame_boundary: bool) {
    const RETRY: Duration = Duration::from_millis(500);
    let now = Instant::now();
    let Some(lost) = RASTER.try_with_borrow_mut(|slot| {
        if slot.as_ref().is_some_and(|raster| raster.failed.load(Ordering::Relaxed)) {
            return slot.take();
        }
        None
    }) else { return; };
    if lost.is_some() {
        set_raster_status(RasterStatus::Recovering);
        DEVICE_RETRY_AT.set(Some(now + RETRY));
        report("gpu_raster_recovery reason=device_lost state=scheduled");
    }
    drop(lost);
    if at_frame_boundary && DEVICE_RETRY_AT.get().is_some_and(|deadline| now >= deadline) {
        if enable() {
            report("gpu_raster_recovery reason=device_lost state=ready");
        } else {
            set_raster_status(RasterStatus::Recovering);
            DEVICE_RETRY_AT.set(Some(Instant::now() + Duration::from_secs(2)));
        }
    }
}

pub(super) fn available() -> bool {
    RASTER.with_borrow(|slot| slot.as_ref().is_some_and(|raster| !raster.failed.load(Ordering::Relaxed)))
}

#[cfg(windows)]
pub(super) fn enable_window_device_output() {
    capture_context().session.window_output.store(
        !std::env::var_os("CS2_WINDOW_DEVICE_OUTPUT").is_some_and(|value| value == "0"), Ordering::Relaxed);
}

#[cfg(windows)]
pub(super) fn window_device_output_enabled() -> bool { capture_context().session.window_output.load(Ordering::Relaxed) && available() }

#[cfg(windows)]
pub(super) fn windows_device_output_requested() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    capture_context().session.window_output.load(Ordering::Relaxed) || *ENABLED.get_or_init(|| std::env::var_os("CS2_REPLAY_DEVICE_OUTPUT").is_some_and(|value| value == "1"))
}

#[cfg(windows)]
pub(super) fn deferred_scene_readback_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var_os("CS2_SCENE_DEFER_READBACK").is_some_and(|value| value == "0"))
        && available()
}

#[cfg(windows)]
pub(super) fn discard_scene_plane_output() {
    RASTER.with_borrow_mut(|slot| {
        if let Some(raster) = slot.as_mut() {
            raster.discard_plane_output();
        }
    });
}

#[cfg(windows)]
pub(super) struct DeferredSceneReadback {
    previous: bool,
    owner: Arc<RasterThreadState>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(windows)]
impl DeferredSceneReadback {
    pub(super) fn begin() -> Self {
        let owner = current_thread_state();
        let previous = owner.deferred.swap(true, Ordering::Relaxed);
        Self { previous, owner, _thread: std::marker::PhantomData }
    }
    pub(super) fn active() -> bool { current_thread_state().deferred.load(Ordering::Relaxed) }
}

#[cfg(windows)]
impl Drop for DeferredSceneReadback {
    fn drop(&mut self) { self.owner.deferred.store(self.previous, Ordering::Relaxed); }
}

pub(super) use emote_raster::{
    begin_emote_batch, try_begin_emote_batch, blend_emote, draw_emote, expand_emote_surface, mix_emote_surfaces,
    blend_scene_emote_group,
    draw_emote_surface, prepare_emote_poses, prepare_emote_surfaces, prewarm_emote, stage_emote_model,
    tint_emote_surface, PoseScheduler, ScenePose, ScenePoseContext, pose_jobs_available,
    protect_emote_models,
};
pub(super) use native_raster::MAX_SCENE_EMOTE_POSES;
#[cfg(windows)]
pub(super) use emote_raster::loading_emote_atlas_ready;
#[cfg(test)]
pub(super) use emote_raster::PoseTestGate;

pub(super) fn textured_planes_requested() -> bool {
    // Device sampling uses f32. Keep the f64 path available for pixel comparisons.
    #[cfg(target_os = "android")]
    return !android_property(c"debug.cs2.textured_planes", |value| value == b"0").unwrap_or(false);
    #[cfg(windows)]
    return std::env::var_os("CS2_GPU_TEXTURED_PLANES").map_or_else(
        || RASTER.with_borrow(|slot| slot.as_ref().is_some_and(Raster::direct_output_enabled)),
        |value| value == "1",
    );
}

#[cfg(windows)]
pub(super) fn emote_requested() -> bool {
    !std::env::var_os("CS2_EMOTE_GPU").is_some_and(|value| value == "0")
}

#[cfg(target_os = "android")]
pub(super) fn emote_requested() -> bool {
    !android_property(c"debug.cs2.emote_gpu", |value| value == b"0").unwrap_or(false)
}

#[cfg(windows)]
fn emote_device_blend_requested() -> bool {
    !std::env::var_os("CS2_EMOTE_DEVICE_BLEND").is_some_and(|value| value == "0")
}

#[cfg(target_os = "android")]
fn emote_device_blend_requested() -> bool {
    !android_property(c"debug.cs2.emote_device_blend", |value| value == b"0").unwrap_or(false)
}

pub(super) fn emote_batch_requested() -> bool {
    available() && emote_batch_configured()
}

#[cfg(windows)]
fn emote_batch_configured() -> bool {
    emote_device_blend_requested()
        && !std::env::var_os("CS2_EMOTE_BATCH").is_some_and(|value| value == "0")
}

#[cfg(target_os = "android")]
fn emote_batch_configured() -> bool {
    emote_device_blend_requested()
        && !android_property(c"debug.cs2.single_barrier", |value| value == b"0").unwrap_or(false)
}

#[cfg(target_os = "android")]
pub(super) fn android_property<T>(name: &'static std::ffi::CStr, parse: impl FnOnce(&[u8]) -> T) -> Option<T> {
    use std::ffi::c_char;
    unsafe extern "C" {
        fn __system_property_get(name: *const c_char, value: *mut c_char) -> i32;
    }
    struct CachedProperty {
        expires: Instant,
        value: [u8; 92],
        length: usize,
    }
    thread_local! {
        static PROPERTIES: std::cell::RefCell<HashMap<&'static std::ffi::CStr, CachedProperty>> =
            std::cell::RefCell::new(HashMap::new());
    }
    let now = Instant::now();
    let (value, length) = PROPERTIES.with_borrow_mut(|properties| {
        let property = properties.entry(name).or_insert(CachedProperty {
            expires: now, value: [0; 92], length: 0,
        });
        if now >= property.expires {
            let length = unsafe { __system_property_get(name.as_ptr(), property.value.as_mut_ptr().cast()) };
            property.length = usize::try_from(length).unwrap_or(0).min(property.value.len());
            property.expires = now + Duration::from_secs(1);
        }
        (property.value, property.length)
    });
    Some(parse(&value[..length]))
}

pub(super) fn latest_gpu_timing() -> Option<(u64, u64)> {
    RASTER.with_borrow(|slot| slot.as_ref()?.timing.as_ref()?.latest)
}

pub(super) fn frame_revision(canvas: &Canvas) -> Option<u64> {
    Some(device_frame(canvas)?.revision)
}

fn device_frame(canvas: &Canvas) -> Option<&DeviceFrame> {
    canvas.device_pixels()?.as_any().downcast_ref()
}

pub(super) fn seed_scene_prefix(cpu: &mut Canvas, cached: Option<&Canvas>) -> Option<Canvas> {
    let size = [cpu.width(), cpu.height()];
    let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
    if bytes == 0 || bytes > 16 * 1024 * 1024 || !native_raster_requested() { return None; }
    RASTER.with_borrow_mut(|slot| {
        let raster = slot.as_mut()?;
        let limits = raster.device.limits();
        if raster.failed.load(Ordering::Relaxed) || !raster.direct_output_enabled()
            || bytes > u64::from(limits.max_storage_buffer_binding_size)
            || size.into_iter().any(|axis| axis > limits.max_texture_dimension_2d)
        { return None; }
        if let Some((cached, frame)) = cached.and_then(|cached| device_frame(cached).map(|frame| (cached, frame)))
            && Arc::ptr_eq(&frame.failed, &raster.failed) && frame.native.is_some()
        {
            return Some(cached.clone());
        }
        if cpu.device_pixels().is_some() {
            let frame = device_frame(cpu)?;
            return (Arc::ptr_eq(&frame.failed, &raster.failed) && frame.native.is_some()).then(|| cpu.clone());
        }
        let pixels = cpu.try_pixels().ok()?;
        raster.ensure_target_size(bytes);
        let commands = raster.native.commands.clone();
        raster.native_frame = Some(commands.record(|encoder| {
            commands.upload(encoder, &raster.target, pixels);
            Some(raster.native.seed_packed(&raster.device, encoder, size, &raster.target))
        })?);
        raster.full_target = None;
        let mut output = cpu.share_snapshot();
        output.set_deferred_device_pixels(raster.publish_device_frame(size, false));
        Some(output)
    })
}

pub(super) fn can_use_atlas(frame: &RgbaFrame, atlas: Option<&dyn SceneAtlas>) -> bool {
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return false };
        let accepted = raster.accepts_atlas(frame, atlas);
        if !accepted && !raster.reported_atlas_fallback {
            raster.reported_atlas_fallback = true;
            let [width, height] = atlas_dimensions(frame, atlas);
            report(&format!("atlas_fallback width={width} height={height} overflow={} page_limit={}",
                atlas.is_some(), raster.atlas_limit()));
        }
        accepted
    })
}

/// Publish an immediately preceding full raster output under its immutable
/// frame identity. The caller must not modify the canvas before freezing it.
pub(super) fn retain_rasterized_frame(frame: &RgbaFrame) {
    RASTER.with_borrow_mut(|slot| {
        if let Some(raster) = slot.as_mut() { raster.retain_full_target(frame); }
    });
}

#[cfg(windows)]
pub(super) fn report(message: &str) {
    eprintln!("CS2Gpu {message}");
}

#[cfg(target_os = "android")]
pub(super) fn report(message: &str) {
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(priority: std::ffi::c_int, tag: *const std::ffi::c_char,
            text: *const std::ffi::c_char) -> std::ffi::c_int;
    }
    if let Ok(message) = std::ffi::CString::new(message) {
        // The tag and message remain valid for the duration of the call.
        unsafe { __android_log_write(4, c"CS2Gpu".as_ptr(), message.as_ptr()); }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RasterRect {
    pub(super) origin: [u32; 2],
    pub(super) size: [u32; 2],
}

impl RasterRect {
    fn workgroups(self) -> [u32; 2] {
        self.size.map(|size| size.div_ceil(8))
    }

    fn overlaps(self, other: Self) -> bool {
        (0..2).all(|axis| {
            self.origin[axis] < other.origin[axis] + other.size[axis]
                && other.origin[axis] < self.origin[axis] + self.size[axis]
        })
    }

    fn contains(self, other: Self) -> bool {
        (0..2).all(|axis| self.origin[axis] <= other.origin[axis]
            && self.origin[axis] + self.size[axis] >= other.origin[axis] + other.size[axis])
    }

    fn union(self, other: Self) -> Self {
        let origin = std::array::from_fn(|axis| self.origin[axis].min(other.origin[axis]));
        let size = std::array::from_fn(|axis| (self.origin[axis] + self.size[axis])
            .max(other.origin[axis] + other.size[axis]) - origin[axis]);
        Self { origin, size }
    }

    fn pixels(self) -> u64 { u64::from(self.size[0]) * u64::from(self.size[1]) }
}

#[derive(Clone, Copy)]
pub(super) enum Draw<'a> {
    PlaneSpan { source_origin: [u32; 2], opacity: u8, blend: BlendMode },
    PlaneTriangles { vertices: &'a [[[f32; 6]; 3]], source_origin: [u32; 2], argb: u32, blend: BlendMode },
    ListSpan { source_origin: [u32; 2], width: u32, left_halo: bool, opacity: u32 },
    ListAffine { inverse: [i32; 4], offset: [i32; 2], base: [i32; 2],
        opacity: u32, blend: BlendMode },
    Copy { source_origin: [u32; 2] },
    ImageSpan { source_origin: [u32; 2], opacity: u8 },
    /// Axis samples use the CPU renderer's f64 coordinate calculation. Uploading
    /// one index per row/column avoids both full-frame readback and f32 edge drift.
    ImageSampled { x: &'a [u32], y: &'a [u32], tint: u32, opacity: u8, blend: BlendMode },
    DiffuseFrame { alpha: u8 },
    Wipe { mask: &'a RgbaFrame, step: WipeStep },
    EffectSpans { taps: &'a [([i32; 2], u8)] },
    EffectQuad { vertices: &'a [[f32; 6]; 4], texture_size: [u32; 2], argb: u32, diffuse: bool },
    /// Validated retained-image scaling, sampled directly from a native surface.
    FrameResample { mode: u32, steps: [u32; 2], block: u32 },
}

#[derive(Clone, Copy)]
pub(super) struct RasterJob<'a> {
    pub(super) rect: RasterRect,
    pub(super) source: Option<&'a RgbaFrame>,
    /// Some(None) is the viewport with no overflow tiles.
    pub(super) atlas: Option<Option<&'a dyn SceneAtlas>>,
    pub(super) operation: Draw<'a>,
}

#[derive(Clone, Copy)]
struct DirtyListOutput {
    previous: RenderRevision,
    revision: RenderRevision,
}

#[derive(Clone, Copy)]
enum RasterOutput {
    Canvas,
    CpuPixels { cleared: bool, dirty: Option<DirtyListOutput> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListRasterMode {
    Batched,
    Legacy,
    Cpu,
}

fn list_raster_mode() -> ListRasterMode {
    #[cfg(target_os = "android")]
    {
        static MODE: std::sync::OnceLock<ListRasterMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| android_property(c"debug.cs2.list_raster", |value| match value {
            b"legacy" => ListRasterMode::Legacy,
            b"cpu" => ListRasterMode::Cpu,
            _ => ListRasterMode::Batched,
        }).unwrap_or(ListRasterMode::Batched))
    }
    #[cfg(windows)]
    { ListRasterMode::Batched }
}

fn blend_code(mode: BlendMode) -> u32 {
    match mode {
        BlendMode::SourceOver => 0,
        BlendMode::AddSource => 1,
        BlendMode::AddDestination => 2,
        BlendMode::Multiply => 3,
        BlendMode::InvertDestination => 4,
        BlendMode::AddMultiply => 5,
        BlendMode::ListAlphaFromRed => 6,
        BlendMode::ListAlphaFromGreen => 7,
        BlendMode::ListAlphaFromBlue => 8,
        BlendMode::ListAlphaFromAlpha => 9,
    }
}

impl Draw<'_> {
    fn compute_supported(&self) -> bool {
        !matches!(self, Self::EffectQuad { .. } | Self::FrameResample { .. })
    }

    /// The variable tail starts after the output rectangle and the
    /// operation's scalar arguments. These offsets also define the WGSL reads.
    fn compute_payload_start(&self) -> Option<usize> {
        match self {
            Self::PlaneTriangles { .. } | Self::ImageSampled { .. } => Some((4 + 12) * 4),
            Self::EffectSpans { .. } => Some((4 + 8) * 4),
            _ => None,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::PlaneSpan { .. } => "plane_span",
            Self::PlaneTriangles { .. } => "plane_triangles",
            Self::ListSpan { .. } => "list_span",
            Self::ListAffine { .. } => "list_affine",
            Self::Copy { .. } => "copy",
            Self::ImageSpan { .. } => "image_span",
            Self::ImageSampled { .. } => "image_sampled",
            Self::DiffuseFrame { .. } => "transition_diffuse",
            Self::Wipe { .. } => "transition_wipe",
            Self::EffectSpans { .. } => "effect_spans",
            Self::EffectQuad { .. } => "effect_quad",
            Self::FrameResample { .. } => "frame_resample",
        }
    }

    fn code(&self) -> usize {
        match self {
            Self::PlaneSpan { .. } => 0,
            Self::PlaneTriangles { .. } => 1,
            Self::ListSpan { .. } => 2,
            Self::ListAffine { .. } => 3,
            Self::Copy { .. } => 4,
            Self::ImageSpan { .. } => 5,
            Self::DiffuseFrame { .. } => 6,
            Self::Wipe { .. } => 7,
            Self::EffectSpans { .. } => 8,
            Self::EffectQuad { .. } => 9,
            Self::FrameResample { .. } => 10,
            Self::ImageSampled { .. } => 11,
        }
    }

    fn append_args(self, args: &mut RasterArgs<'_>) {
        match self {
            Self::PlaneSpan { source_origin, opacity, blend } => {
                args.extend(source_origin);
                args.extend([u32::from(opacity), blend_code(blend)]);
            }
            Self::PlaneTriangles { vertices, source_origin, argb, blend } => {
                args.extend([argb, blend_code(blend), vertices.len() as u32]);
                args.extend(source_origin);
                args.extend(vertices.iter().flatten().flatten().map(|value| value.to_bits()));
            }
            Self::ListSpan { source_origin, width, left_halo, opacity } => {
                args.extend(source_origin);
                args.extend([width, u32::from(left_halo), opacity]);
            }
            Self::ListAffine { inverse, offset, base, opacity, blend } => {
                args.extend(inverse.into_iter().chain(offset).chain(base).map(|value| value as u32));
                args.extend([opacity, blend_code(blend)]);
            }
            Self::Copy { source_origin } => args.extend(source_origin),
            Self::ImageSpan { source_origin, opacity } => {
                args.extend(source_origin);
                args.push(u32::from(opacity));
            }
            Self::ImageSampled { x, y, tint, opacity, blend } => {
                args.extend([x.len() as u32, y.len() as u32, tint, u32::from(opacity), blend_code(blend)]);
                args.extend(x.iter().chain(y).copied());
            }
            Self::DiffuseFrame { alpha } => args.push(u32::from(alpha)),
            Self::Wipe { step, .. } => args.extend(match step {
                WipeStep::Hard(threshold) => [0, threshold],
                WipeStep::Soft(progress) => [1, progress as u32],
            }),
            Self::EffectSpans { taps } => {
                args.push(taps.len() as u32);
                for &([x, y], alpha) in taps {
                    args.extend([x as u32, y as u32, u32::from(alpha)]);
                }
            }
            Self::EffectQuad { vertices, texture_size, argb, diffuse } => {
                args.extend(texture_size);
                args.extend([argb, u32::from(diffuse)]);
                args.extend(vertices.iter().flatten().map(|value| value.to_bits()));
            }
            Self::FrameResample { mode, steps, block } => args.extend([mode, steps[0], steps[1], block]),
        }
    }
}

// Write directly into the command's fixed WGSL record. Large triangle/effect
// lists are rejected without growing a temporary Vec for every draw.
struct RasterArgs<'a> {
    bytes: &'a mut [u8],
    words: usize,
    overflow: bool,
}

impl<'a> RasterArgs<'a> {
    fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes, words: 0, overflow: false }
    }

    fn push(&mut self, word: u32) {
        let start = self.words * 4;
        if let Some(bytes) = self.bytes.get_mut(start..start + 4) {
            bytes.copy_from_slice(&word.to_le_bytes());
            self.words += 1;
        } else {
            self.overflow = true;
        }
    }

    fn extend(&mut self, words: impl IntoIterator<Item = u32>) {
        for word in words { self.push(word); }
    }
}

pub(super) fn draw(
    target: &mut Canvas, source: Option<&RgbaFrame>, rect: RasterRect, operation: Draw<'_>,
) -> bool {
    draw_job(target, RasterJob { rect, source, atlas: None, operation })
}

/// Render-task feedback can sample an immutable device texture directly.
/// CPU frames use the same path; no intermediate packed bridge is required.
pub(super) fn draw_surface(target: &mut Canvas, source: &crate::native_tasks::render_tasks::surface_pass::RenderSurface,
    rect: RasterRect, operation: Draw<'_>) -> bool {
    // A previous scene may still be encoding. Resolve its lease before taking
    // the raster mutex needed by that worker; metadata-only capture did not wait.
    let source_canvas = match source.try_canvas() {
        Ok(canvas) => canvas,
        Err(error) => { report(&format!("draw=render_surface backend=cpu reason={error:#}")); return false; }
    };
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return false; };
        let result = raster.draw_surface(target, source, source_canvas, rect, operation);
        match result {
            Ok(result) => result,
            Err(error) => { report(&format!("draw=render_surface backend=cpu reason={error:#}")); false }
        }
    })
}

/// Submit the completed scene once without materializing its texture on CPU.
pub(super) fn flush_native_scene_commands() {
    RASTER.with_borrow_mut(|slot| {
        if let Some(raster) = slot.as_mut() { raster.native.commands.flush(); }
    });
}

pub(super) fn owns_live_scene_frame(canvas: &Canvas) -> bool {
    let Some(frame) = device_frame(canvas) else { return false; };
    !frame.failed.load(Ordering::Relaxed) && RASTER.with_borrow(|slot| {
        slot.as_ref().is_some_and(|raster| Arc::ptr_eq(&raster.failed, &frame.failed))
    })
}

#[cfg(target_os = "android")]
pub(super) fn can_submit_scene_at_present(canvas: &Canvas) -> bool {
    device_frame(canvas).is_some_and(|frame| frame.native.is_some()
        && !frame.failed.load(Ordering::Relaxed))
        && !android_property(c"debug.cs2.scene_submit", |value| value == b"0").unwrap_or(false)
}

pub(super) fn draw_job(target: &mut Canvas, job: RasterJob<'_>) -> bool {
    let RasterJob { rect, operation, .. } = job;
    // Transfers and synchronization dominate small draws. Triangles and
    // affine interpolation do more arithmetic per pixel than integer spans.
    let min_area = match operation {
        Draw::PlaneSpan { .. } | Draw::ListSpan { .. } | Draw::Copy { .. }
        | Draw::ImageSpan { .. } | Draw::DiffuseFrame { .. } | Draw::Wipe { .. } => 128 * 1024,
        Draw::PlaneTriangles { .. } | Draw::ListAffine { .. } | Draw::ImageSampled { .. } | Draw::EffectSpans { .. }
        | Draw::EffectQuad { .. } | Draw::FrameResample { .. } => 32 * 1024,
    };
    let area = u64::from(rect.size[0]) * u64::from(rect.size[1]);
    let device_continuation = device_frame(target).is_some();
    #[cfg(target_os = "android")]
    let device_continuation = device_continuation
        && !android_property(c"debug.cs2.single_barrier", |value| value == b"0").unwrap_or(false);
    let list = match operation {
        Draw::ListSpan { .. } => Some((GpuDecision::SpanGpu, GpuDecision::SpanSmall)),
        Draw::ListAffine { .. } => Some((GpuDecision::AffineGpu, GpuDecision::AffineSmall)),
        _ => None,
    };
    if list.is_some() && list_raster_mode() == ListRasterMode::Cpu { return false; }
    if area < min_area && !device_continuation {
        if let Some((_, reason)) = list { list_gpu_decision(reason, area); }
        return false;
    }
    let note = |reason| {
        if list.is_some() { list_gpu_decision(reason, area); }
    };
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else {
            note(GpuDecision::BackendUnavailable);
            return false;
        };
        let label = operation.label();
        let code = operation.code();
        let retain = device_continuation && matches!(operation,
            Draw::PlaneSpan { .. } | Draw::ImageSpan { .. } | Draw::Copy { .. });
        match raster.draw_jobs(target, &[rect], &[job], RasterOutput::Canvas, retain) {
            Ok(true) => {
                if let Some((reason, _)) = list { list_gpu_decision(reason, area); }
                if !raster.reported[code] {
                    report(&format!("draw={label} backend={}", raster.backend));
                    raster.reported[code] = true;
                }
                true
            }
            Ok(false) => {
                note(GpuDecision::DispatchLimits);
                false
            }
            Err(error) => {
                note(GpuDecision::DispatchFailed);
                report(&format!("draw={label} backend=cpu reason={error:#}"));
                false
            }
        }
    })
}

pub(super) fn image_job<'a>(
    size: [u32; 2], frame: &'a RgbaFrame, options: &ImageDrawOptions,
) -> Option<RasterJob<'a>> {
    if !options.visible || options.opacity == 0 || frame.is_empty()
        || options.scale_x != 1. || options.scale_y != 1. || options.rotation_radians != 0.
        || options.pivot != [0.; 2] || options.flip_x || options.flip_y || options.mask.is_some()
        || options.filter != ScaleFilter::Nearest || options.blend_mode != BlendMode::SourceOver
    {
        return None;
    }
    let position = [i64::from(options.position.x), i64::from(options.position.y)];
    let mut start = position.map(|coordinate| coordinate.max(0));
    let mut end = std::array::from_fn::<_, 2, _>(|axis| {
        (position[axis] + i64::from([frame.width(), frame.height()][axis])).min(i64::from(size[axis]))
    });
    if let Some(clip) = options.clip {
        let origin = [i64::from(clip.x), i64::from(clip.y)];
        for axis in 0..2 {
            start[axis] = start[axis].max(origin[axis]);
            end[axis] = end[axis].min(origin[axis] + i64::from([clip.width, clip.height][axis]));
        }
    }
    if (0..2).any(|axis| start[axis] >= end[axis]) { return None; }
    Some(RasterJob {
        rect: RasterRect { origin: start.map(|value| value as u32), size: std::array::from_fn(|axis| (end[axis] - start[axis]) as u32) },
        source: Some(frame),
        atlas: None,
        operation: Draw::ImageSpan { source_origin: std::array::from_fn(|axis| (start[axis] - position[axis]) as u32), opacity: options.opacity },
    })
}

pub(super) fn draw_image(canvas: &mut Canvas, frame: &RgbaFrame, options: &ImageDrawOptions) -> bool {
    draw_image_with_tint(canvas, frame, options, u32::MAX)
}

pub(super) fn draw_image_with_tint(canvas: &mut Canvas, frame: &RgbaFrame,
    options: &ImageDrawOptions, tint: u32) -> bool {
    if tint == u32::MAX
        && let Some(job) = image_job([canvas.width(), canvas.height()], frame, options)
    { return draw_job(canvas, job); }
    if !options.visible || frame.is_empty() { return true; }
    if options.rotation_radians != 0. || options.pivot != [0.; 2] || options.flip_x || options.flip_y
        || options.mask.is_some() || options.filter != ScaleFilter::Nearest
        || !options.scale_x.is_finite() || !options.scale_y.is_finite()
        || options.scale_x <= 0. || options.scale_y <= 0.
    { return false; }
    let position = [options.position.x, options.position.y];
    let dimensions = [frame.width(), frame.height()];
    let scales = [options.scale_x, options.scale_y];
    let extent = std::array::from_fn::<_, 2, _>(|axis|
        (f64::from(dimensions[axis]) * f64::from(scales[axis])).ceil());
    if extent.iter().any(|&axis| axis < 1. || axis > f64::from(u32::MAX)) { return false; }
    let mut start = position.map(|axis| i64::from(axis).max(0));
    let mut end = std::array::from_fn::<_, 2, _>(|axis|
        (i64::from(position[axis]) + extent[axis] as i64)
            .min(i64::from([canvas.width(), canvas.height()][axis])));
    if let Some(clip) = options.clip {
        for axis in 0..2 {
            let at = i64::from([clip.x, clip.y][axis]);
            start[axis] = start[axis].max(at);
            end[axis] = end[axis].min(at + i64::from([clip.width, clip.height][axis]));
        }
    }
    if (0..2).any(|axis| start[axis] >= end[axis]) { return true; }
    let samples: [Vec<u32>; 2] = std::array::from_fn(|axis| (start[axis]..end[axis]).map(|point|
        (((point as f64 - f64::from(position[axis])) / f64::from(scales[axis])) as u32)
            .min(dimensions[axis] - 1)).collect());
    // The fixed 4 KiB command also contains its header. Tiles fit both axes
    // in the record and remain disjoint, allowing one ordered native batch.
    let mut jobs = Vec::new();
    for (row, y) in samples[1].chunks(384).enumerate() {
        for (column, x) in samples[0].chunks(512).enumerate() {
            jobs.push(RasterJob {
                rect: RasterRect { origin: [start[0] as u32 + column as u32 * 512,
                    start[1] as u32 + row as u32 * 384], size: [x.len() as u32, y.len() as u32] },
                source: Some(frame), atlas: None,
                operation: Draw::ImageSampled { x, y, tint, opacity: options.opacity, blend: options.blend_mode },
            });
        }
    }
    if jobs.len() == 1 { return draw_job(canvas, jobs[0]); }
    if jobs.len() > 1024 { return false; }
    let (area, pixels) = group_bounds(&jobs);
    if pixels < 32 * 1024 && device_frame(canvas).is_none() { return false; }
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return false; };
        // List-store batches intentionally materialize CPU pixels for VRAM.
        // Image tiles are one scene draw and keep their result on the device.
        match raster.draw_jobs(canvas, &[area], &jobs, RasterOutput::Canvas, false) {
            Ok(drawn) => drawn,
            Err(error) => {
                report(&format!("draw=image_sampled backend=cpu reason={error:#}"));
                false
            }
        }
    })
}

/// Draw a complete ordered image-list pass using a shared device target.
pub(super) fn draw_list_group(
    canvas: &mut Canvas, draws: &[RasterJob<'_>], cleared: bool, clean_areas: &[Rect],
) -> (bool, Option<RenderRevision>) {
    let mode = list_raster_mode();
    if mode == ListRasterMode::Cpu { return (false, None); }
    let continuation = device_frame(canvas).is_some();
    #[cfg(target_os = "android")]
    let continuation = continuation
        && !android_property(c"debug.cs2.single_barrier", |value| value == b"0").unwrap_or(false);
    if draws.is_empty() || draws.len() > 1024 || (!continuation && draws.len() < 2) {
        return (false, None);
    }
    let (area, pixels) = group_bounds(draws);
    if pixels < 192 * 1024 && !continuation { return (false, None); }
    let packed;
    let regions = if area.pixels() > 2 * pixels {
        packed = pack_dirty_regions(draws);
        if packed.iter().map(|region| region.pixels()).sum::<u64>() > 3 * pixels { return (false, None); }
        packed.as_slice()
    } else {
        std::slice::from_ref(&area)
    };
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return (false, None) };
        let revision = match raster.next_list_revision() {
            Ok(revision) => revision,
            Err(error) => {
                report(&format!("draw=list_span_batch backend=cpu reason={error:#}"));
                return (false, None);
            }
        };
        // The list store immediately commits CPU pixels and copies dirty areas to VRAM.
        let cleared = mode == ListRasterMode::Batched
            && (cleared || regions.iter().all(|&region| list_region_is_clear(region, clean_areas)));
        let output = RasterOutput::CpuPixels { cleared, dirty: None };
        match raster.draw_jobs(canvas, regions, draws, output, false) {
            Ok(true) => {
                record_list_gpu_draws(raster, draws, regions.len());
                (true, Some(revision))
            }
            Ok(false) => (false, None),
            Err(error) => {
                report(&format!("draw=list_span_batch backend=cpu reason={error:#}"));
                (false, None)
            }
        }
    })
}

/// Every packed pixel must be inside the caller's cleared tiles. Check the
/// union in horizontal strips so overlapping tiles cannot hide a seed gap.
fn list_region_is_clear(region: RasterRect, clean_areas: &[Rect]) -> bool {
    let [left, top] = region.origin.map(i64::from);
    let [width, height] = region.size.map(i64::from);
    let right = left + width;
    let bottom = top + height;
    let mut y = top;
    while y < bottom {
        let mut next_y = bottom;
        let mut covered = left;
        while covered < right {
            let mut extension = covered;
            for area in clean_areas {
                let area_top = i64::from(area.y);
                let area_bottom = area_top + i64::from(area.height);
                let area_left = i64::from(area.x);
                let area_right = area_left + i64::from(area.width);
                if area_top <= y && y < area_bottom && area_left <= covered && covered < area_right {
                    extension = extension.max(area_right);
                    next_y = next_y.min(area_bottom);
                }
            }
            if extension == covered { return false; }
            covered = extension;
        }
        y = next_y;
    }
    true
}

#[test]
fn list_seed_requires_complete_dirty_coverage() {
    let region = RasterRect { origin: [2, 1], size: [5, 5] };
    let first = Rect::new(0, 0, 4, 4);
    let right = Rect::new(3, 0, 8, 7);
    let lower = Rect::new(0, 3, 3, 3);
    assert!(list_region_is_clear(region, &[right, lower, first]));
    assert!(!list_region_is_clear(region, &[right, first, first]));
    assert!(!list_region_is_clear(region, &[first, Rect::new(5, 0, 6, 7), lower]));
    assert!(!list_region_is_clear(region, &[]));
}

pub(super) fn can_draw_list_group_local(
    size: [u32; 2], areas: &[Rect], draws: &[RasterJob<'_>], previous: RenderRevision,
) -> bool {
    if list_raster_mode() != ListRasterMode::Batched
        || local_list_regions_for_size(size, areas, draws).is_none()
    {
        return false;
    }
    RASTER.with_borrow(|slot| {
        slot.as_ref().is_some_and(|raster| {
            previous.device == raster.device_generation && !raster.failed.load(Ordering::Relaxed)
        })
    })
}

pub(super) fn draw_list_group_local(
    canvas: &mut Canvas, areas: &[Rect], draws: &[RasterJob<'_>], previous: RenderRevision,
) -> Result<Option<RenderRevision>> {
    if list_raster_mode() != ListRasterMode::Batched { return Ok(None); }
    let Some(regions) = local_list_regions(canvas, areas, draws) else { return Ok(None) };
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return Ok(None) };
        if previous.device != raster.device_generation || raster.failed.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let revision = raster.next_list_revision()?;
        let output = RasterOutput::CpuPixels {
            cleared: true, dirty: Some(DirtyListOutput { previous, revision }),
        };
        match raster.draw_jobs(canvas, &regions, draws, output, false) {
            Ok(true) => {
                record_list_gpu_draws(raster, draws, regions.len());
                Ok(Some(revision))
            }
            Ok(false) => Ok(None),
            Err(error) => Err(error).context("commit local image-list readback"),
        }
    })
}

fn record_list_gpu_draws(raster: &mut Raster, draws: &[RasterJob<'_>], regions: usize) {
    for RasterJob { rect, operation, .. } in draws {
        let decision = match operation {
            Draw::Copy { .. } => GpuDecision::CopyGpu,
            _ => GpuDecision::SpanGpu,
        };
        list_gpu_decision(decision, u64::from(rect.size[0]) * u64::from(rect.size[1]));
    }
    if !raster.reported_batch {
        report(&format!("draw=list_span_batch backend={} draws={} targets={regions}", raster.backend, draws.len()));
        raster.reported_batch = true;
    }
}

fn local_list_regions(canvas: &Canvas, areas: &[Rect], draws: &[RasterJob<'_>]) -> Option<Vec<RasterRect>> {
    if canvas.device_pixels().is_some() {
        return None;
    }
    local_list_regions_for_size([canvas.width(), canvas.height()], areas, draws)
}

fn local_list_regions_for_size(size: [u32; 2], areas: &[Rect], draws: &[RasterJob<'_>]) -> Option<Vec<RasterRect>> {
    if draws.is_empty() || draws.len() > 1024 || areas.is_empty() {
        return None;
    }
    let mut regions: Vec<RasterRect> = Vec::with_capacity(areas.len());
    let mut pixels = 0u64;
    for &area in areas {
        if area.width == 0 || area.height == 0
            || i64::from(area.x) + i64::from(area.width) > i64::from(size[0])
            || i64::from(area.y) + i64::from(area.height) > i64::from(size[1])
        {
            return None;
        }
        let region = RasterRect {
            origin: [u32::try_from(area.x).ok()?, u32::try_from(area.y).ok()?],
            size: [area.width, area.height],
        };
        if regions.iter().any(|previous| previous.overlaps(region)) { return None; }
        pixels = pixels.checked_add(region.pixels())?;
        regions.push(region);
    }
    let full = u64::from(size[0]).checked_mul(u64::from(size[1]))?;
    if pixels >= full { return None; }
    for job in draws {
        if job.atlas.is_some()
            || job.source.is_some_and(|source| source.metadata().bit_depth == 16)
            || !matches!(job.operation, Draw::Copy { .. } | Draw::ListSpan { .. })
            || matches!(job.operation, Draw::ListSpan { width, left_halo, .. }
                if left_halo || job.rect.size[0] != width)
            || !regions.iter().any(|region| region.contains(job.rect))
        {
            return None;
        }
    }
    Some(regions)
}

fn pack_dirty_regions(draws: &[RasterJob<'_>]) -> Vec<RasterRect> {
    let mut rectangles: Vec<RasterRect> = Vec::new();
    for job in draws {
        let mut merged = job.rect;
        let mut at = 0;
        while at < rectangles.len() {
            if rectangles[at].overlaps(merged) {
                merged = merged.union(rectangles.swap_remove(at));
                // Enlarging a region may add an earlier intersection.
                at = 0;
            } else {
                at += 1;
            }
        }
        rectangles.push(merged);
    }
    rectangles
}

fn group_bounds(draws: &[RasterJob<'_>]) -> (RasterRect, u64) {
    let mut start = [u32::MAX; 2];
    let mut end = [0; 2];
    let mut pixels = 0;
    for RasterJob { rect, .. } in draws {
        for axis in 0..2 {
            start[axis] = start[axis].min(rect.origin[axis]);
            end[axis] = end[axis].max(rect.origin[axis] + rect.size[axis]);
        }
        pixels += u64::from(rect.size[0]) * u64::from(rect.size[1]);
    }
    (RasterRect { origin: start, size: std::array::from_fn(|axis| end[axis] - start[axis]) }, pixels)
}

pub(super) fn draw_plane_group(canvas: &mut Canvas, draws: &[RasterJob<'_>]) -> bool {
    if !(1..=256).contains(&draws.len()) {
        return false;
    }
    let (area, pixels) = group_bounds(draws);
    if pixels < 128 * 1024 && device_frame(canvas).is_none() { return false; }
    let packed;
    let regions = if area.pixels() > 2 * pixels {
        packed = pack_dirty_regions(draws);
        packed.as_slice()
    } else {
        std::slice::from_ref(&area)
    };
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return false };
        match raster.draw_jobs(canvas, regions, draws, RasterOutput::Canvas, true) {
            Ok(true) => {
                if !raster.reported_plane_group {
                    report(&format!("draw=plane_group backend={} layers={}", raster.backend, draws.len()));
                    raster.reported_plane_group = true;
                }
                true
            }
            Ok(false) => false,
            Err(error) => {
                report(&format!("draw=plane_group backend=cpu reason={error:#}"));
                false
            }
        }
    })
}

struct Raster {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    #[cfg(target_os = "android")]
    memory: memory::MemoryMaintenance,
    device: wgpu::Device,
    limits: wgpu::Limits,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    native: native_raster::NativeRaster,
    native_frame: Option<native_raster::NativeFrame>,
    layout: wgpu::BindGroupLayout,
    device_blend: wgpu::ComputePipeline,
    device_blend_layout: wgpu::BindGroupLayout,
    device_blend_params: wgpu::Buffer,
    empty_source: wgpu::TextureView,
    empty_atlas: wgpu::TextureView,
    empty_page_table: wgpu::Buffer,
    sources: VecDeque<CachedTexture<PackedSource>>,
    source_batch: u64,
    atlas: Option<AtlasTexture>,
    uploads: RasterUploads,
    source_bytes: usize,
    source_cache_budget: usize,
    packed_readback_retry_at: Option<Instant>,
    readback_buffers: Arc<ReadbackBuffers>,
    packed_bridge_buffers: Arc<PackedBridgeBuffers>,
    full_target: Option<([u32; 2], usize)>,
    target: Arc<wgpu::Buffer>,
    spares: Vec<Arc<wgpu::Buffer>>,
    args_buffer: wgpu::Buffer,
    args_payload: wgpu::Buffer,
    bindings: HashMap<RasterBindingKey, wgpu::BindGroup>,
    readback: wgpu::Buffer,
    timing: Option<GpuTiming>,
    emote: Option<emote_raster::EmoteRaster>,
    scene_triangles: Option<Result<scene_triangles::SceneRaster, String>>,
    effekseer: Option<effekseer::EffekseerRaster>,
    model_mesh: Option<Result<model_mesh::ModelMeshRaster, String>>,
    reported_emote_result: Option<bool>,
    emote_initialization_failed: bool,
    scratch: Vec<u8>,
    previous_planes: Option<CompletedPlanes>,
    previous_continuation: Option<CompletedContinuation>,
    device_generation: u64,
    failed: Arc<AtomicBool>,
    backend: wgpu::Backend,
    reported: [bool; 12],
    reported_batch: bool,
    reported_plane_group: bool,
    reported_atlas_fallback: bool,
    #[cfg(all(test, windows))]
    test_direct_output: bool,
}

impl Drop for Raster {
    fn drop(&mut self) {
        // Frames can outlive the renderer through runtime pose/transition
        // caches. Retiring this generation invalidates those device snapshots.
        #[cfg(target_os = "android")]
        if self.memory.retired {
            // The current transition and frame mailbox can still refer to
            // device pixels when pressure moves new draws to the CPU.
            return;
        }
        self.failed.store(true, Ordering::Relaxed);
    }
}

// Each raster format owns a separate device cache. Bound the combined CPU
// pixel history to 24 MiB, and scale it down with the Android source budget.
const SOURCE_SNAPSHOT_BYTES: usize = 12 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum SourceUpload {
    Resident(usize),
    InPlace(usize, Rect),
    CopyPatch(usize, Rect),
    Full,
}

struct PackedSource {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    last_batch: u64,
}

struct CachedTexture<T> {
    identity: FramePixelIdentity,
    alias: Option<FramePixelIdentity>,
    asset: Option<(FrameAsset, u64)>,
    upload_slot: Option<std::sync::Weak<()>>,
    snapshot: Option<RgbaFrame>,
    size: [u32; 2],
    bytes: usize,
    resource: T,
}

impl<T> CachedTexture<T> {
    fn trim_snapshots(cache: &mut VecDeque<Self>, mut remaining: usize) {
        for old in cache.iter_mut().rev() {
            let Some(snapshot) = &old.snapshot else { continue; };
            let capacity = snapshot.pixel_capacity_bytes();
            if capacity <= remaining {
                remaining -= capacity;
            } else {
                old.snapshot = None;
            }
        }
    }

    fn new(cache: &mut VecDeque<Self>, budget: usize, frame: &RgbaFrame, resource: T) -> Self {
        let bytes = frame.pixels().len();
        let asset = frame.asset_source().map(|key| (key.clone(), frame.asset_revision()));
        let upload_slot = frame.upload_slot().map(Arc::downgrade);
        let limit = SOURCE_SNAPSHOT_BYTES.min(budget / 4);
        let capacity = frame.pixel_capacity_bytes();
        // Hint-driven producers can move their Vec on the next patch. Keeping
        // a strong reference here would force a full CPU copy on every edit.
        let snapshot = if capacity <= limit && frame.pixel_patch().is_none()
            && (upload_slot.is_some() || asset.is_some())
        {
            Self::trim_snapshots(cache, limit - capacity);
            Some(frame.clone())
        } else { None };
        Self { identity: frame.pixel_identity(), alias: None, asset, upload_slot, snapshot,
            size: [frame.width(), frame.height()], bytes, resource }
    }

    fn same_slot(&self, frame: &RgbaFrame) -> bool {
        self.upload_slot.as_ref().zip(frame.upload_slot())
            .is_some_and(|(old, slot)| old.as_ptr() == Arc::as_ptr(slot))
    }

    fn matches(&self, frame: &RgbaFrame) -> bool {
        self.identity.matches(frame) || self.alias.as_ref().is_some_and(|id| id.matches(frame))
    }

    fn resident<'a>(cache: &'a mut VecDeque<Self>, index: usize, frame: &RgbaFrame) -> Option<&'a mut Self> {
        if index + 1 != cache.len() {
            let entry = cache.remove(index)?;
            cache.push_back(entry);
        }
        let entry = cache.back_mut()?;
        // Keep both identities hot when two names repeatedly draw the same
        // immutable image. Either identity is also a valid patch predecessor.
        if !entry.identity.matches(frame) {
            entry.alias = Some(std::mem::replace(&mut entry.identity, frame.pixel_identity()));
        }
        Some(entry)
    }

    fn plan(cache: &VecDeque<Self>, frame: &RgbaFrame, writable: impl Fn(&Self) -> bool) -> SourceUpload {
        let size = [frame.width(), frame.height()];
        if let Some(index) = cache.iter().rposition(|entry| entry.size == size && entry.matches(frame)) {
            return SourceUpload::Resident(index);
        }
        if let Some(asset) = frame.asset_source() && frame.upload_slot().is_none() {
            // A newer same-size asset must not force a full hash before a
            // same-name reload can match its resident pixels directly.
            if let Some(index) = cache.iter().rposition(|entry| entry.size == size
                && entry.upload_slot.is_none()
                && entry.asset.as_ref().is_some_and(|(key, _)| key == asset)
                && entry.snapshot.as_ref().is_some_and(|old| old.pixels() == frame.pixels()))
            {
                return SourceUpload::Resident(index);
            }
            // Across names a revision is only a filter, never proof of equality.
            let hit = cache.iter().rposition(|entry| {
                if entry.size != size || entry.upload_slot.is_some() { return false; }
                let Some((key, revision)) = &entry.asset else { return false; };
                match &entry.snapshot {
                    Some(old) => key != asset && *revision == frame.asset_revision()
                        && old.pixels() == frame.pixels(),
                    // A trimmed or oversized asset retains the renderer's
                    // original path + frame + committed RGBA revision key.
                    None => key == asset && *revision == frame.asset_revision(),
                }
            });
            if let Some(index) = hit { return SourceUpload::Resident(index); }
        }
        let full = Rect::new(0, 0, size[0], size[1]);
        let update = |index: usize, region| {
            if writable(&cache[index]) {
                SourceUpload::InPlace(index, region)
            } else if region != full {
                SourceUpload::CopyPatch(index, region)
            } else {
                SourceUpload::Full
            }
        };
        if let Some((previous, region)) = frame.pixel_patch()
            && let Some(index) = cache.iter().rposition(|entry| entry.size == size
                && (entry.identity.same_allocation(previous)
                    || entry.alias.as_ref().is_some_and(|id| id.same_allocation(previous))))
        {
            return update(index, region);
        }
        if frame.upload_slot().is_none() { return SourceUpload::Full; }
        // Check at most two revisions to cover interleaved A/B/A draws
        // without comparing a movie frame against the whole cache.
        let cost = |(index, region): (usize, Rect)| {
            (u64::from(region.width) * u64::from(region.height), !writable(&cache[index]))
        };
        let mut candidate = None;
        for (index, entry) in cache.iter().enumerate().rev()
            .filter(|(_, entry)| entry.size == size && entry.same_slot(frame)).take(2)
        {
            let Some(region) = entry.snapshot.as_ref().map_or(Some(full), |old| changed_texture_region(old, frame))
                else { return SourceUpload::Resident(index); };
            if candidate.is_none_or(|old| cost((index, region)) < cost(old)) {
                candidate = Some((index, region));
            }
        }
        candidate.map_or(SourceUpload::Full, |(index, region)| update(index, region))
    }
}

// Scan unchanged bands with contiguous byte comparisons. Only the two
// boundary bands need row-level searches, even on tall, narrow textures.
fn changed_texture_region(old: &RgbaFrame, frame: &RgbaFrame) -> Option<Rect> {
    if frame.is_empty() { return None; }
    let width = frame.width() as usize;
    let stride = width * 4;
    let band_rows = (32 * 1024 / stride).max(1);
    let band_bytes = band_rows * stride;
    let mut bands = old.pixels().chunks(band_bytes).zip(frame.pixels().chunks(band_bytes)).enumerate();
    let first = bands.find(|(_, (a, b))| a != b)?;
    let last = match bands.rfind(|(_, (a, b))| a != b) {
        Some(band) => band,
        None => first,
    };
    let (first_index, (a, b)) = first;
    let top = first_index * band_rows + a.chunks_exact(stride).zip(b.chunks_exact(stride))
        .position(|(a, b)| a != b)?;
    let (last_index, (a, b)) = last;
    let bottom = last_index * band_rows + a.chunks_exact(stride).zip(b.chunks_exact(stride))
        .rposition(|(a, b)| a != b)?;
    let rows = old.pixels().chunks_exact(stride).zip(frame.pixels().chunks_exact(stride));
    let mut left = width;
    let mut right = 0;
    for (a, b) in rows.skip(top).take(bottom - top + 1) {
        let pixels = || a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0);
        if a[..left * 4] != b[..left * 4] && let Some(x) = pixels().position(|(a, b)| a != b) {
            left = x;
        }
        if a[right * 4..] != b[right * 4..] && let Some(x) = pixels().rposition(|(a, b)| a != b) {
            right = x + 1;
        }
        if left == 0 && right == width { break; }
    }
    Some(Rect::new(left as i32, top as i32, (right - left) as u32, (bottom - top + 1) as u32))
}

// wgpu handles compare/hash their resource identity. Retaining cloned handles
// avoids recycled-pointer keys and does not increase target Arc owner counts.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RasterBindingKey {
    target: wgpu::Buffer,
    arguments: wgpu::Buffer,
    source: wgpu::TextureView,
    atlas: wgpu::TextureView,
    page_table: wgpu::Buffer,
    mask: wgpu::TextureView,
    offset: u64,
    size: u64,
}

struct GpuTiming {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    latest: Option<(u64, u64)>,
}

struct CompletedContinuation {
    input_revision: u64,
    parameters: Vec<u8>,
    sources: Vec<Option<cs2_renderer::FramePixelIdentity>>,
    output: Canvas,
}

struct CompletedPlanes {
    native: bool,
    area: RasterRect,
    parameters: Vec<u8>,
    inputs: Vec<(Option<RgbaFrame>, Option<(u64, u64)>)>,
    before: Vec<u8>,
    before_revision: u64,
    native_before: Option<Canvas>,
    after: CompletedOutput,
    seed: Option<wgpu::Buffer>,
}

enum CompletedOutput {
    Cpu(Vec<u8>),
    Device(Canvas),
}

#[derive(Debug)]
struct DeviceFrame {
    revision: u64,
    size: [u32; 2],
    packed: LazyPacked<Arc<wgpu::Buffer>>,
    native: Option<native_raster::NativeFrame>,
    native_commands: Arc<native_raster::NativeCommands>,
    #[cfg(windows)]
    instance: wgpu::Instance,
    #[cfg(windows)]
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    failed: Arc<AtomicBool>,
    readback_buffers: Arc<ReadbackBuffers>,
    packed_bridge_buffers: Arc<PackedBridgeBuffers>,
}

#[derive(Debug, Default)]
struct PackedBridgeBuffers(std::sync::Mutex<Vec<Arc<wgpu::Buffer>>>);

impl PackedBridgeBuffers {
    fn acquire(&self, device: &wgpu::Device, size: u64) -> Arc<wgpu::Buffer> {
        const MAX_BYTES: u64 = 32 * 1024 * 1024;
        let mut buffers = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(slot) = buffers.iter().find(|slot| slot.size() == size && Arc::strong_count(slot) == 1) {
            return slot.clone();
        }
        buffers.retain(|slot| slot.size() == size || Arc::strong_count(slot) > 1);
        let slot = Arc::new(buffer(device, size, TARGET));
        if buffers.len() < 3 && size + buffers.iter().map(|slot| slot.size()).sum::<u64>() <= MAX_BYTES {
            buffers.push(slot.clone());
        }
        slot
    }

    #[cfg(target_os = "android")]
    fn trim(&self) {
        self.0.lock().unwrap_or_else(|error| error.into_inner()).clear();
    }
}

/// A cached packed representation becomes visible only after its producer
/// submits. Failed materialization remains retryable and publishes no buffer.
#[derive(Debug)]
struct LazyPacked<T>(std::sync::Mutex<Option<T>>);

impl<T: Clone> LazyPacked<T> {
    fn new(value: Option<T>) -> Self { Self(std::sync::Mutex::new(value)) }

    fn peek(&self) -> Option<T> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn get_or_try_init(&self, create_and_submit: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut value = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(value) = &*value { return Ok(value.clone()); }
        let created = create_and_submit()?;
        *value = Some(created.clone());
        Ok(created)
    }
}

#[cfg(test)]
mod packed_frame_tests {
    use super::*;
    use std::sync::{Barrier, atomic::AtomicUsize};

    #[test]
    fn failed_packing_keeps_the_frame_retryable_and_success_is_cached() -> Result<()> {
        let packed = LazyPacked::<Arc<[u8; 4]>>::new(None);
        assert!(packed.get_or_try_init(|| bail!("device lost before submission")).is_err());
        assert!(packed.peek().is_none(), "unsubmitted storage must never become a valid frame");
        let completed = packed.get_or_try_init(|| Ok(Arc::new([1, 7, 31, 255])))?;
        let reused = packed.get_or_try_init(|| bail!("a consumer must reuse the submitted bridge"))?;
        assert!(Arc::ptr_eq(&completed, &reused));
        assert_eq!(*reused, [1, 7, 31, 255]);
        Ok(())
    }

    #[test]
    fn simultaneous_consumers_observe_one_submitted_bridge_and_keep_its_lease() {
        let packed = Arc::new(LazyPacked::<Arc<[u8; 4]>>::new(None));
        let start = Arc::new(Barrier::new(9));
        let submissions = Arc::new(AtomicUsize::new(0));
        let submitted = Arc::new(AtomicBool::new(false));
        let consumers: Vec<_> = (0..8).map(|_| std::thread::spawn({
            let packed = packed.clone();
            let start = start.clone();
            let submissions = submissions.clone();
            let submitted = submitted.clone();
            move || {
                start.wait();
                let pixels = packed.get_or_try_init(|| {
                    let pixels = Arc::new([3, 5, 11, 255]);
                    submissions.fetch_add(1, Ordering::Relaxed);
                    // Models the queue submit that must precede publication.
                    submitted.store(true, Ordering::Release);
                    Ok(pixels)
                }).unwrap();
                assert!(submitted.load(Ordering::Acquire));
                pixels
            }
        })).collect();
        start.wait();
        let snapshots: Vec<_> = consumers.into_iter().map(|consumer| consumer.join().unwrap()).collect();
        assert_eq!(submissions.load(Ordering::Relaxed), 1);
        for snapshot in &snapshots { assert!(Arc::ptr_eq(snapshot, &snapshots[0])); }
        drop(packed);
        assert_eq!(*snapshots[7], [3, 5, 11, 255], "snapshots retain storage after cache destruction");
    }
}

#[cfg(test)]
mod raster_context_tests {
    use super::*;

    #[test]
    fn interleaved_scene_scopes_restore_their_own_session_state() {
        let first = fork_session_context();
        let second = fork_session_context();
        let _first = enter_context(&first);
        let first_draw = scene_draw_scope(11, 7);
        let first_owner = current_thread_state();
        {
            let _second = enter_context(&second);
            let _second_draw = scene_draw_scope(31, 9);
            drop(first_draw);
            assert!(scene_context().contains("task=31 kind=9"));
            assert_eq!(first_owner.scene.lock().unwrap().task, 0);
        }
        assert!(scene_context().contains("task=0 kind=0 renderer=unspecified"));
    }

    #[test]
    fn a_render_worker_selects_the_same_session_with_independent_scope_state() {
        let session = fork_session_context();
        let _session = enter_context(&session);
        let _draw = scene_draw_scope(47, 3);
        std::thread::spawn({
            let session = session.clone();
            move || {
                let _session = enter_context(&session);
                assert!(scene_context().contains("task=0 kind=0"));
                let _draw = scene_draw_scope(71, 5);
                assert!(scene_context().contains("task=71 kind=5"));
            }
        }).join().unwrap();
        assert!(scene_context().contains("task=47 kind=3"));
    }

    #[test]
    fn packed_scene_scopes_restore_their_own_session_and_thread() {
        let first = fork_session_context();
        let second = fork_session_context();
        let _first = enter_context(&first);
        let first_scope = PackedSceneScope::begin(true);
        let first_owner = current_thread_state();
        std::thread::spawn({
            let first = first.clone();
            move || {
                let _session = enter_context(&first);
                assert!(!current_thread_state().packed_scene.load(Ordering::Relaxed));
                let _scope = PackedSceneScope::begin(true);
                assert!(current_thread_state().packed_scene.load(Ordering::Relaxed));
            }
        }).join().unwrap();
        {
            let _second = enter_context(&second);
            let _second_scope = PackedSceneScope::begin(true);
            drop(first_scope);
            assert!(!first_owner.packed_scene.load(Ordering::Relaxed));
            assert!(current_thread_state().packed_scene.load(Ordering::Relaxed));
        }
        assert!(!current_thread_state().packed_scene.load(Ordering::Relaxed));
    }

    #[cfg(windows)]
    #[test]
    fn deferred_readback_scopes_restore_their_owner_after_session_switches() {
        let first = fork_session_context();
        let second = fork_session_context();
        let _first = enter_context(&first);
        let first_deferred = DeferredSceneReadback::begin();
        assert!(DeferredSceneReadback::active());
        {
            let _second = enter_context(&second);
            assert!(!DeferredSceneReadback::active());
            let _second_deferred = DeferredSceneReadback::begin();
            drop(first_deferred);
            assert!(DeferredSceneReadback::active());
        }
        assert!(!DeferredSceneReadback::active());
    }
}

impl DeviceFrame {
    fn packed_buffer(&self) -> Result<Arc<wgpu::Buffer>> {
        if !self.native_commands.flush() { bail!("canvas device is unavailable"); }
        self.packed.get_or_try_init(|| {
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::LazyPack, 1);
            let native = self.native.as_ref().context("device frame has no pixel representation")?;
            let size = self.size.into_iter().map(u64::from).product::<u64>() * 4;
            let packed = self.packed_bridge_buffers.acquire(&self.device, size);
            let mut encoder = crate::gpu_raster::profiled_command_encoder(&self.device, &Default::default());
            native.encode_packed(&self.device, &mut encoder, &packed);
            // Queue order protects subsequent copies and compute consumers;
            // CPU mapping waits on its own copy submission when required.
            submit_gpu_commands(&self.queue, Some(encoder.finish()));
            if self.failed.load(Ordering::Relaxed) { bail!("canvas device failed during packing"); }
            Ok(packed)
        })
    }
}

impl CanvasReadback for DeviceFrame {
    #[track_caller]
    fn read_rgba(&self, output: &mut [u8]) -> bool {
        self.read_rgba_at(output, std::panic::Location::caller())
    }

    fn read_rgba_at(&self, output: &mut [u8], location: &'static std::panic::Location) -> bool {
        static LOCATIONS: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
        if crate::perf_detail::enabled() {
            let context = scene_context();
            if let Ok(mut locations) = LOCATIONS.lock() && locations.insert(format!("{location} {context}")) {
                report(&format!("device_barrier bytes={} caller={location} {context}", self.size[0] * self.size[1] * 4));
            }
        }
        if self.failed.load(Ordering::Relaxed) { return false; }
        let size = self.size.into_iter().map(u64::from).product::<u64>() * 4;
        if output.len() as u64 != size { return false; }
        self.read_canvas(output)
    }

    fn as_any(&self) -> &dyn std::any::Any { self }
}

fn buffer(device: &wgpu::Device, size: u64, usage: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("CS2 raster storage"),
        size,
        usage,
        mapped_at_creation: false,
    })
}

const UPLOAD: wgpu::BufferUsages = wgpu::BufferUsages::STORAGE.union(wgpu::BufferUsages::COPY_DST);
const TARGET: wgpu::BufferUsages = UPLOAD.union(wgpu::BufferUsages::COPY_SRC);
const DOWNLOAD: wgpu::BufferUsages = wgpu::BufferUsages::MAP_READ.union(wgpu::BufferUsages::COPY_DST);
const SOURCE_CACHE_BYTES: usize = 48 * 1024 * 1024;
const SOURCE_CACHE_ENTRIES: usize = 48;
const GROUP_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RASTER_RECORD_BYTES: u64 = 4096;
// Keep the stride aligned to storage binding offsets and in sync with WGSL.
const ARGS_BYTES: u64 = 256;
const PAYLOAD_OFFSET: usize = ARGS_BYTES as usize - 8;
const ATLAS_FLAG_OFFSET: usize = ARGS_BYTES as usize - 4;
const TIMING_BYTES: u64 = 16;
impl Raster {
    fn new() -> Result<Self> {
        #[cfg(windows)]
        let backends = wgpu::Backends::DX12;
        #[cfg(target_os = "android")]
        let backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        })).context("request GPU raster adapter")?;
        let info = adapter.get_info();
        if matches!(info.device_type, wgpu::DeviceType::Cpu) {
            bail!("software adapter {}", info.name);
        }
        let mut requested = wgpu::Features::TIMESTAMP_QUERY;
        if info.backend == wgpu::Backend::Vulkan {
            requested |= wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING;
        }
        let mut request = wgpu::DeviceDescriptor {
            label: Some("CS2 raster device"),
            required_features: adapter.features() & requested,
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&request)).or_else(|error| {
            if !request.required_features.contains(wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING) {
                return Err(error);
            }
            report(&format!("vulkan_display_timing=disabled reason={error}"));
            request.required_features.remove(wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING);
            pollster::block_on(adapter.request_device(&request))
        }).context("open GPU raster device")?;
        let required_features = device.features();
        static NEXT_DEVICE_GENERATION: AtomicU64 = AtomicU64::new(1);
        let device_generation = NEXT_DEVICE_GENERATION.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |value| value.checked_add(1)).map_err(|_| anyhow::anyhow!("raster device generation exhausted"))?;
        let failed = Arc::new(AtomicBool::new(false));
        let error_flag = Arc::clone(&failed);
        device.on_uncaptured_error(Arc::new(move |error| {
            report(&format!("device_error={error}"));
            if matches!(error, wgpu::Error::OutOfMemory { .. } | wgpu::Error::Internal { .. }) {
                error_flag.store(true, Ordering::Relaxed);
            }
        }));
        let lost_flag = Arc::clone(&failed);
        device.set_device_lost_callback(move |reason, _| {
            if reason != wgpu::DeviceLostReason::Destroyed {
                lost_flag.store(true, Ordering::Relaxed);
            }
        });
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CS2 raster shader"),
            source: wgpu::ShaderSource::Wgsl(concat!(
                include_str!("gpu_raster_blend.wgsl"), include_str!("gpu_raster.wgsl"),
            ).into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("CS2 raster"),
            layout: None,
            module: &shader,
            entry_point: Some("raster"),
            compilation_options: Default::default(),
            cache: None,
        });
        let device_blend = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("CS2 device pose blend"),
            layout: None,
            module: &shader,
            entry_point: Some("device_span"),
            compilation_options: Default::default(),
            cache: None,
        });
        let native = native_raster::NativeRaster::new(&device, &queue, failed.clone());
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            bail!("compile raster shader: {error}");
        }
        let layout = pipeline.get_bind_group_layout(0);
        let device_blend_layout = device_blend.get_bind_group_layout(0);
        let device_blend_params = buffer(&device, 48, wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST);
        let source = rgba_texture(&device, [1; 2]).create_view(&Default::default());
        let empty_atlas = atlas_array(&device, 1).create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default()
        });
        let empty_page_table = buffer(&device, 4, UPLOAD);
        let target = Arc::new(buffer(&device, 4, TARGET));
        let args_buffer = buffer(&device, ARGS_BYTES, UPLOAD);
        let args_payload = buffer(&device, 4, UPLOAD);
        let readback = buffer(&device, 4 + TIMING_BYTES, DOWNLOAD);
        let timing = required_features.contains(wgpu::Features::TIMESTAMP_QUERY).then(|| GpuTiming {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("CS2 raster timer"), ty: wgpu::QueryType::Timestamp, count: 2,
            }),
            resolve: buffer(&device, TIMING_BYTES,
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC),
            latest: None,
        });
        report(&format!("backend={} adapter={}", info.backend, info.name));
        Ok(Self {
            limits: device.limits(), device, queue, pipeline, native, native_frame: None, layout, device_blend, device_blend_layout, device_blend_params,
            empty_source: source, empty_atlas, empty_page_table,
            sources: VecDeque::new(), source_batch: 0, source_bytes: 0, source_cache_budget: SOURCE_CACHE_BYTES,
            packed_readback_retry_at: None,
            readback_buffers: Arc::default(), packed_bridge_buffers: Arc::default(),
            target, args_buffer, args_payload, bindings: HashMap::new(), readback, timing, atlas: None,
            uploads: RasterUploads::default(), full_target: None,
            emote: None, scene_triangles: None, effekseer: None, model_mesh: None, reported_emote_result: None, emote_initialization_failed: false,
            scratch: Vec::new(), previous_planes: None, previous_continuation: None, device_generation, failed, backend: info.backend, reported: [false; 12],
            spares: Vec::new(), reported_atlas_fallback: false,
            #[cfg(all(test, windows))]
            test_direct_output: false,
            instance,
            adapter,
            #[cfg(target_os = "android")]
            memory: memory::MemoryMaintenance::default(),
            reported_batch: false, reported_plane_group: false,
        })
    }

    fn next_list_revision(&self) -> Result<RenderRevision> {
        static NEXT_LIST_REVISION: AtomicU64 = AtomicU64::new(1);
        let gpu = NEXT_LIST_REVISION.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |value| value.checked_add(1)).map_err(|_| anyhow::anyhow!("list GPU revision exhausted"))?;
        Ok(RenderRevision { gpu, device: self.device_generation })
    }

    fn direct_output_enabled(&self) -> bool {
        #[cfg(all(test, windows))]
        if self.test_direct_output { return true; }
        #[cfg(windows)]
        return windows_device_output_requested();
        #[cfg(target_os = "android")]
        return !android_property(c"debug.cs2.single_barrier", |value| value == b"0").unwrap_or(false);
    }

    fn source_texture(&mut self, frame: Option<&RgbaFrame>) -> wgpu::TextureView {
        self.source_texture_with_slot(frame, false)
    }

    fn begin_source_batch(&mut self) -> u64 {
        self.source_batch = self.source_batch.saturating_add(1);
        self.source_batch
    }

    fn source_texture_with_slot(&mut self, frame: Option<&RgbaFrame>, reuse_slot: bool) -> wgpu::TextureView {
        // Single-source triangle scenes submit before the next call. Mesh
        // batches without an explicit submission boundary stay read-only.
        let batch = if reuse_slot { self.begin_source_batch() } else { 0 };
        self.batch_source_texture(frame, batch)
    }

    fn batch_source_texture(&mut self, frame: Option<&RgbaFrame>, batch: u64) -> wgpu::TextureView {
        let Some(frame) = frame else { return self.empty_source.clone() };
        let size = [frame.width(), frame.height()];
        // Queue writes precede the entire submission. Protect each view as
        // soon as a source or wipe mask binds it, including unslotted parents.
        let upload = CachedTexture::plan(&self.sources, frame, |entry| {
            batch != 0 && entry.resource.last_batch != batch && (entry.asset.is_none() || entry.same_slot(frame))
        });
        if let SourceUpload::Resident(index) = upload
            && let Some(entry) = CachedTexture::resident(&mut self.sources, index, frame)
        {
            entry.resource.last_batch = batch;
            return entry.resource.view.clone();
        }
        if let SourceUpload::InPlace(index, region) = upload
            && let Some(mut entry) = self.sources.remove(index)
        {
            self.write_source_texture(&entry.resource.texture, frame, Some(region));
            entry.resource.last_batch = batch;
            let view = entry.resource.view.clone();
            let updated = CachedTexture::new(&mut self.sources, self.source_cache_budget, frame, entry.resource);
            self.sources.push_back(updated);
            return view;
        }
        let texture = rgba_texture(&self.device, size);
        if let SourceUpload::CopyPatch(index, region) = upload
            && let Some(previous) = self.sources.get(index)
        {
            let mut encoder = crate::gpu_raster::profiled_command_encoder(&self.device, &Default::default());
            encoder.copy_texture_to_texture(previous.resource.texture.as_image_copy(), texture.as_image_copy(), texture.size());
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureCopyBytes, previous.bytes as u64);
            submit_gpu_commands(&self.queue, Some(encoder.finish()));
            self.write_source_texture(&texture, frame, Some(region));
        } else {
            self.write_source_texture(&texture, frame, None);
        }
        let view = texture.create_view(&Default::default());
        self.remember_texture(frame, texture, view.clone(), batch);
        view
    }

    fn write_source_texture(&self, texture: &wgpu::Texture, frame: &RgbaFrame, region: Option<cs2_renderer::Rect>) {
        let region = region.unwrap_or(cs2_renderer::Rect { x: 0, y: 0, width: frame.width(), height: frame.height() });
        let x = region.x as u32;
        let y = region.y as u32;
        let stride = frame.width() * 4;
        let start = y as usize * stride as usize + x as usize * 4;
        crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::TextureUploadBytes,
            u64::from(region.width) * u64::from(region.height) * 4);
        self.queue.write_texture(wgpu::TexelCopyTextureInfo {
            origin: wgpu::Origin3d { x, y, z: 0 }, ..texture.as_image_copy()
        }, &frame.pixels()[start..], wgpu::TexelCopyBufferLayout {
            offset: 0, bytes_per_row: Some(stride), rows_per_image: Some(region.height),
        }, wgpu::Extent3d { width: region.width, height: region.height, depth_or_array_layers: 1 });
    }

    fn remember_texture(&mut self, frame: &RgbaFrame, texture: wgpu::Texture, view: wgpu::TextureView, last_batch: u64) {
        let bytes = frame.pixels().len();
        if bytes > self.source_cache_budget { return; }
        while self.source_bytes + bytes > self.source_cache_budget || self.sources.len() >= SOURCE_CACHE_ENTRIES {
            let Some(entry) = self.sources.pop_front() else { break; };
            self.source_bytes -= entry.bytes;
            self.bindings.retain(|key, _| key.source != entry.resource.view && key.mask != entry.resource.view);
        }
        self.source_bytes += bytes;
        let entry = CachedTexture::new(&mut self.sources, self.source_cache_budget, frame,
            PackedSource { texture, view, last_batch });
        self.sources.push_back(entry);
    }

    fn retain_full_target(&mut self, frame: &RgbaFrame) {
        let size = [frame.width(), frame.height()];
        let bytes = frame.pixels().len();
        let row_bytes = size[0] * 4;
        if self.full_target.take() != Some((size, frame.pixels().as_ptr() as usize))
            || bytes > self.source_cache_budget || !self.accepts_texture(frame)
            || !row_bytes.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        {
            return;
        }
        if let Some(index) = self.sources.iter().rposition(|entry| entry.size == size && entry.matches(frame))
            && CachedTexture::resident(&mut self.sources, index, frame).is_some()
        {
            return;
        }
        let texture = rgba_texture(&self.device, size);
        let mut encoder = crate::gpu_raster::profiled_command_encoder(&self.device, &Default::default());
        encoder.copy_buffer_to_texture(wgpu::TexelCopyBufferInfo {
            buffer: &self.target, layout: wgpu::TexelCopyBufferLayout {
                offset: 0, bytes_per_row: Some(row_bytes), rows_per_image: Some(size[1]),
            },
        }, texture.as_image_copy(), texture.size());
        submit_gpu_commands(&self.queue, Some(encoder.finish()));
        let view = texture.create_view(&Default::default());
        self.remember_texture(frame, texture, view, 0);
    }

    fn accepts_texture(&self, frame: &RgbaFrame) -> bool {
        !frame.is_empty() && frame.width().max(frame.height()) <= self.limits.max_texture_dimension_2d
    }

    fn discard_plane_output(&mut self) {
        self.previous_planes = None;
        self.previous_continuation = None;
    }

    fn draw_jobs(
        &mut self, canvas: &mut Canvas, regions: &[RasterRect], draws: &[RasterJob<'_>],
        output: RasterOutput, retain_result: bool,
    ) -> Result<bool> {
        if matches!(output, RasterOutput::Canvas) && self.draw_native_jobs(canvas, draws, None, retain_result)? {
            #[cfg(windows)]
            if !DeferredSceneReadback::active() { canvas.try_pixels()?; }
            return Ok(true);
        }
        // These receivers are implemented only by the native fragment shader.
        // A disabled/unavailable native path must reach the exact CPU caller,
        // rather than the compute switch's default no-op.
        if draws.iter().any(|draw| !draw.operation.compute_supported()) { return Ok(false); }
        let bounds = RasterRect { origin: [0; 2], size: [canvas.width(), canvas.height()] };
        let direct = matches!(output, RasterOutput::Canvas) && self.direct_output_enabled();
        let previous_device = direct.then(|| device_frame(canvas))
            .flatten().filter(|frame| Arc::ptr_eq(&frame.failed, &self.failed)
                && !frame.failed.load(Ordering::Relaxed));
        #[cfg(windows)]
        let deferred = DeferredSceneReadback::active();
        #[cfg(target_os = "android")]
        let deferred = true;
        // A direct continuation never uploads its canvas target through the
        // queue. Its argument and source uploads use the separate compute
        // cache, and the native producer's copies stay ordered in its encoder.
        let follows_native = deferred && previous_device.is_some_and(|frame| {
            frame.native.is_some() && frame.size == bounds.size
                && Arc::ptr_eq(&frame.native_commands, &self.native.commands)
        });
        if !follows_native && !self.native.commands.flush() {
            bail!("raster device is unavailable");
        }
        self.full_target = None;
        self.native_frame = None;
        if self.failed.load(Ordering::Relaxed) {
            bail!("raster device is unavailable");
        }
        let cleared = matches!(output, RasterOutput::CpuPixels { cleared: true, .. });
        let dirty_output = match output {
            RasterOutput::CpuPixels { dirty, .. } => dirty,
            RasterOutput::Canvas => None,
        };
        if !direct && self.packed_readback_retry_at.is_some_and(|at| Instant::now() < at) {
            return Ok(false);
        }
        let full_region = [bounds];
        let regions = if direct { full_region.as_slice() } else { regions };
        let mut target_size = 0u64;
        let mut offsets = Vec::with_capacity(regions.len());
        for region in regions {
            if region.size.contains(&0) || !bounds.contains(*region) { return Ok(false); }
            offsets.push(target_size);
            target_size += region.pixels() * 4;
        }
        let mut dirty_readback = if let Some(dirty) = dirty_output {
            if !cleared || retain_result || dirty.previous.device != self.device_generation
                || dirty.revision.device != self.device_generation
            {
                return Ok(false);
            }
            let dirty_regions = regions.iter().map(|region| Ok(Rect::new(
                i32::try_from(region.origin[0])?, i32::try_from(region.origin[1])?,
                region.size[0], region.size[1],
            ))).collect::<Result<Vec<_>>>()?;
            Some(DirtyReadback::new(canvas, &dirty_regions, dirty.previous, dirty.revision)?)
        } else {
            None
        };
        let limits = &self.limits;
        let storage_limit = u64::from(limits.max_storage_buffer_binding_size);
        if draws.is_empty() || target_size == 0 || target_size > storage_limit {
            return Ok(false);
        }
        let arg_size = draws.len() as u64 * ARGS_BYTES;
        if arg_size > limits.max_buffer_size || arg_size > storage_limit
            || ARGS_BYTES % u64::from(limits.min_storage_buffer_offset_alignment) != 0
        { return Ok(false); }
        // A prefix keeps the CPU allocations alive. A transient dispatch only
        // needs room for the visible RGBA bytes of non-atlas sources.
        let retain_result = retain_result && previous_device.is_none()
            && regions.len() == 1 && target_size <= 16 * 1024 * 1024 && can_retain_plane_inputs(draws);
        if !retain_result && !source_budget_allows(
            draws.iter().filter(|draw| draw.atlas.is_none()).filter_map(|draw| draw.source),
            GROUP_SOURCE_BYTES, |frame| frame.pixels().len())
        { return Ok(false); }
        let mut parameters = vec![0; arg_size as usize];
        let mut record = [0; MAX_RASTER_RECORD_BYTES as usize - 4];
        let mut atlas_input = None;
        let mut atlas_versions = Vec::with_capacity(draws.len());
        for (job, &RasterJob { rect, source, atlas, operation }) in draws.iter().enumerate() {
            let [left, top] = rect.origin;
            let [w, h] = rect.size;
            if atlas.is_none() && source.is_some_and(|frame| !self.accepts_texture(frame))
                || w == 0 || h == 0 || w.max(h).div_ceil(8) > limits.max_compute_workgroups_per_dimension
            {
                return Ok(false);
            }
            let Some((region, &offset)) = regions.iter().zip(&offsets).find(|(region, _)| region.contains(rect)) else {
                return Ok(false);
            };
            let source_size = match (source, atlas) {
                (Some(frame), Some(atlas)) if self.accepts_atlas(frame, atlas) => {
                    let (id, revision) = atlas_version(atlas);
                    if atlas_input.is_some_and(|(prior, prior_atlas): (&RgbaFrame, Option<&dyn SceneAtlas>)|
                        atlas_version(prior_atlas) != (id, revision) || prior.pixels().as_ptr() != frame.pixels().as_ptr())
                    { return Ok(false); }
                    atlas_input = Some((frame, atlas));
                    atlas_versions.push(Some((id, revision)));
                    atlas_dimensions(frame, atlas)
                }
                (_, Some(_)) => return Ok(false),
                (frame, None) => {
                    atlas_versions.push(None);
                    frame.map_or([0; 2], |frame| [frame.width(), frame.height()])
                }
            };
            let start = job * ARGS_BYTES as usize;
            let mut args = RasterArgs::new(&mut record);
            args.extend([region.origin[0], region.origin[1], region.size[0], (offset / 4) as u32,
                operation.code() as u32, left, top, w, h, source_size[0], source_size[1]]);
            operation.append_args(&mut args);
            if args.overflow { return Ok(false); }
            let used = args.words * 4;
            let header = operation.compute_payload_start().unwrap_or(used);
            parameters[start..start + header].copy_from_slice(&record[..header]);
            if header < used {
                let payload_bytes = parameters.len() as u64 - arg_size;
                if payload_bytes + (used - header) as u64 > storage_limit.min(limits.max_buffer_size) {
                    return Ok(false);
                }
                parameters[start + PAYLOAD_OFFSET..start + ATLAS_FLAG_OFFSET]
                    .copy_from_slice(&((payload_bytes / 4) as u32).to_le_bytes());
                parameters.extend_from_slice(&record[header..used]);
            }
            if atlas.is_some() {
                parameters[start + ATLAS_FLAG_OFFSET] = 1;
            }
        }
        let stride = canvas.width() as usize * 4;
        let target_rect = regions[0];
        let [first, row_size] = byte_range(target_rect, stride);
        let previous_native = previous_device.and_then(|frame| frame.native.clone());
        let previous_packed = previous_device.and_then(|frame| frame.packed.peek());
        #[cfg(windows)]
        let in_place = DeferredSceneReadback::active()
            && previous_native.is_none()
            && previous_packed.as_ref().is_some_and(|previous| Arc::ptr_eq(previous, &self.target))
            && Arc::strong_count(&self.target) == 3
            && canvas.exclusive_deferred_pixels().is_some();
        #[cfg(target_os = "android")]
        let in_place = false;
        // A full overwrite has no dependency on prior pixels. In particular,
        // avoid taking a CPU snapshot or allocating a packed seed on a miss.
        let full_copies = if direct { leading_full_copies(bounds.size, draws) } else { 0 };
        let replaces_canvas = full_copies != 0 || (retain_result && target_rect == bounds
            && draws[0].atlas.is_none() && native_raster::starts_with_full_copy(bounds.size, draws));
        let before_revision = if retain_result && !replaces_canvas { canvas.content_revision() } else { 0 };
        // A changed source can invalidate the result without invalidating the
        // packed seed. Reuse the seed even when the draw arguments changed.
        let compatible_seed = |old: &CompletedPlanes| old.area == target_rect
            && old.seed.as_ref().is_some_and(|seed| seed.size() == target_size);
        let seed_by_revision = retain_result && !cleared && !replaces_canvas
            && self.previous_planes.as_ref().is_some_and(|old| compatible_seed(old) && old.before_revision == before_revision);
        if retain_result && !cleared && let Some(previous) = &self.previous_planes
            && !previous.native && previous.area == target_rect && previous.parameters == parameters
            && (replaces_canvas || seed_by_revision)
            && previous.inputs.len() == draws.len()
            && previous.inputs.iter().zip(draws.iter().zip(&atlas_versions)).all(|((old, version), (new, next_version))| {
                version == next_version && equal_pixels(old.as_ref(), new.source)
            })
        {
            match &previous.after {
                CompletedOutput::Cpu(pixels) => replace_rows(canvas, first, stride, row_size, pixels)?,
                CompletedOutput::Device(output) if direct => {
                    #[cfg(windows)]
                    if !DeferredSceneReadback::active() { output.try_pixels()?; }
                    *canvas = output.clone();
                }
                CompletedOutput::Device(output) => replace_rows(canvas, first, stride, row_size, output.try_pixels()?)?,
            }
            return Ok(true);
        }
        if !in_place {
            self.ensure_target_size(target_size);
        }
        let input = if previous_device.is_none() && !cleared && !replaces_canvas && !seed_by_revision {
            let pixels = canvas.try_pixels()?;
            if regions.len() == 1 && row_size == stride {
                &pixels[first..first + target_size as usize]
            } else {
                self.scratch.clear();
                for region in regions {
                    let [first, row_size] = byte_range(*region, stride);
                    for row in 0..region.size[1] as usize {
                        let start = first + row * stride;
                        self.scratch.extend_from_slice(&pixels[start..start + row_size]);
                    }
                }
                &self.scratch
            }
        } else {
            &[][..]
        };
        let reuse_seed = seed_by_revision || (retain_result && !replaces_canvas
            && self.previous_planes.as_ref().is_some_and(|old| compatible_seed(old) && old.before == input));
        if reuse_seed && !seed_by_revision && let Some(previous) = &self.previous_planes
            && previous.parameters == parameters && previous.inputs.len() == draws.len()
            && previous.inputs.iter().zip(draws.iter().zip(&atlas_versions)).all(|((old, version), (new, next_version))| {
                version == next_version && equal_pixels(old.as_ref(), new.source)
            })
        {
            match &previous.after {
                CompletedOutput::Cpu(pixels) => replace_rows(canvas, first, stride, row_size, pixels)?,
                CompletedOutput::Device(output) if direct => {
                    #[cfg(windows)]
                    if !DeferredSceneReadback::active() {
                        output.try_pixels()?;
                    }
                    *canvas = output.clone();
                }
                CompletedOutput::Device(verified) => replace_rows(canvas, first, stride, row_size, verified.try_pixels()?)?,
            }
            return Ok(true);
        }
        let mut encoder = crate::gpu_raster::profiled_command_encoder(&self.device, &Default::default());
        self.uploads.set_viewport(bounds.size);
        let seed = if replaces_canvas {
            retain_result.then(|| (Vec::new(), None))
        } else if let Some(previous) = previous_device {
            if previous_native.is_none() && !in_place {
                let packed = previous.packed_buffer()?;
                encoder.copy_buffer_to_buffer(&packed, 0, &self.target, 0, target_size);
            }
            None
        } else if retain_result {
            let previous = self.previous_planes.take();
            let (mut before, seed) = previous.map(|old| (old.before, old.seed))
                .and_then(|(before, seed)| seed.filter(|seed| seed.size() == target_size).map(|seed| (before, seed)))
                .unwrap_or_else(|| (Vec::new(), buffer(&self.device, target_size,
                    wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC)));
            if !reuse_seed {
                before.clear();
                before.extend_from_slice(input);
                self.uploads.write_buffer(&self.device, &mut encoder, &seed, input);
            }
            encoder.copy_buffer_to_buffer(&seed, 0, &self.target, 0, target_size);
            Some((before, Some(seed)))
        } else if cleared {
            encoder.clear_buffer(&self.target, 0, Some(target_size));
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::ListSeedBytesAvoided, target_size);
            None
        } else {
            self.uploads.write_buffer(&self.device, &mut encoder, &self.target, input);
            None
        };
        if self.args_buffer.size() < arg_size {
            self.bindings.clear();
            self.args_buffer = buffer(&self.device, arg_size, UPLOAD);
        }
        let payload = &parameters[arg_size as usize..];
        if self.args_payload.size() < payload.len() as u64 {
            self.bindings.clear();
            self.args_payload = buffer(&self.device, payload.len() as u64, UPLOAD);
        }
        let parameter_bytes = parameters.len() as u64;
        if parameter_bytes <= self.limits.max_buffer_size {
            let (upload, offset) = self.uploads.allocate(&self.device, parameter_bytes);
            upload.slice(offset..offset + parameter_bytes).get_mapped_range_mut().copy_from_slice(&parameters);
            encoder.copy_buffer_to_buffer(upload, offset, &self.args_buffer, 0, arg_size);
            if !payload.is_empty() {
                encoder.copy_buffer_to_buffer(upload, offset + arg_size, &self.args_payload, 0, payload.len() as u64);
            }
            crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::BeltBytes, parameter_bytes);
        } else {
            self.uploads.write_buffer(&self.device, &mut encoder, &self.args_buffer, &parameters[..arg_size as usize]);
            self.uploads.write_buffer(&self.device, &mut encoder, &self.args_payload, payload);
        }
        self.native_frame = None;
        if !replaces_canvas && let Some(native) = &previous_native {
            if let Some(packed) = &previous_packed {
                encoder.copy_buffer_to_buffer(packed, 0, &self.target, 0, target_size);
            } else {
                // This consumer owns its packed target, so the bridge can
                // write straight into it before the first compute draw.
                native.encode_packed(&self.device, &mut encoder, &self.target);
            }
        }
        let packed_list = matches!(output, RasterOutput::CpuPixels { .. });
        let atlas_source = atlas_input.map(|(viewport, overflow)| self.atlas_texture(&mut encoder, viewport, overflow));
        let combine_list_passes = packed_list && list_raster_mode() == ListRasterMode::Batched;
        let mut first_job = full_copies.saturating_sub(1);
        let mut pass_end = 0;
        let mut pass = None;
        let source_batch = self.begin_source_batch();
        while first_job < draws.len() {
            let RasterJob { source, atlas, operation, .. } = draws[first_job];
            // Oversized uploads intentionally bypass the source cache; a
            // binding must not turn them into a second retained texture cache.
            let cache_binding = source.is_none_or(|frame| frame.pixels().len() <= self.source_cache_budget)
                && match operation {
                    Draw::Wipe { mask, .. } => mask.pixels().len() <= self.source_cache_budget,
                    _ => true,
                };
            let (source_texture, atlas_texture, page_table) = match (atlas, &atlas_source) {
                (Some(_), Some((texture, table))) => {
                    (self.empty_source.clone(), texture.clone(), table.clone())
                }
                _ => (self.batch_source_texture(source, source_batch),
                    self.empty_atlas.clone(), self.empty_page_table.clone()),
            };
            let mask_view = match operation {
                Draw::Wipe { mask, .. } => self.batch_source_texture(Some(mask), source_batch),
                _ => self.empty_source.clone(),
            };
            let [groups_x, groups_y] = draws[first_job].rect.workgroups();
            if combine_list_passes && first_job == pass_end {
                // Every ListSpan rectangle includes its halo writes. The
                // first overlap needs a new pass to make prior writes visible.
                pass_end = first_job + 1;
                for next in &draws[pass_end..] {
                    if draws[first_job..pass_end].iter().any(|earlier| earlier.rect.overlaps(next.rect)) {
                        break;
                    }
                    pass_end += 1;
                }
            }
            let mut end_job = first_job + 1;
            // Disjoint rectangles can share a dispatch. Overlapping rectangles
            // must dispatch in order because blending reads the prior result.
            while let Some(&RasterJob { rect, source: next, atlas: next_atlas, .. }) = draws.get(end_job) {
                if combine_list_passes && end_job == pass_end
                    || rect.workgroups() != [groups_x, groups_y]
                    || !same_source(source, next)
                    || atlas.is_some() != next_atlas.is_some()
                    || matches!(operation, Draw::Wipe { .. })
                    || matches!(draws[end_job].operation, Draw::Wipe { .. })
                    || draws[first_job..end_job].iter().any(|earlier| earlier.rect.overlaps(rect))
                {
                    break;
                }
                end_job += 1;
            }
            let jobs = (end_job - first_job) as u32;
            let key = RasterBindingKey {
                target: self.target.as_ref().clone(), arguments: self.args_buffer.clone(),
                source: source_texture, atlas: atlas_texture, page_table, mask: mask_view,
                offset: first_job as u64 * ARGS_BYTES, size: u64::from(jobs) * ARGS_BYTES,
            };
            let bindings = if let Some(binding) = self.bindings.get(&key).filter(|_| cache_binding) {
                binding.clone()
            } else {
                if self.bindings.len() >= 64 { self.bindings.clear(); }
                let binding = crate::gpu_raster::profiled_bind_group(&self.device, &wgpu::BindGroupDescriptor {
                label: Some("CS2 raster buffers"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: key.target.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&key.source) },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &key.arguments, offset: key.offset,
                            size: std::num::NonZeroU64::new(key.size),
                        }),
                    },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&key.atlas) },
                    wgpu::BindGroupEntry { binding: 4, resource: key.page_table.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&key.mask) },
                    wgpu::BindGroupEntry { binding: 6, resource: self.args_payload.as_entire_binding() },
                ],
                });
                if cache_binding { self.bindings.insert(key, binding.clone()); }
                binding
            };
            if pass.is_none() {
                if !combine_list_passes { pass_end = end_job; }
                let timestamp_writes = self.timing.as_ref()
                    .filter(|_| !direct && (first_job == 0 || pass_end == draws.len()))
                    .map(|timing| wgpu::ComputePassTimestampWrites {
                        query_set: &timing.queries,
                        beginning_of_pass_write_index: (first_job == 0).then_some(0),
                        end_of_pass_write_index: (pass_end == draws.len()).then_some(1),
                    });
                let mut compute = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: None, timestamp_writes })
                    .forget_lifetime();
                compute.set_pipeline(&self.pipeline);
                pass = Some(compute);
                if packed_list {
                    crate::perf_detail::gpu_command(crate::perf_detail::GpuCommand::ListComputePass, 1);
                }
            }
            let compute = pass.as_mut().unwrap();
            compute.set_bind_group(0, &bindings, &[]);
            compute.dispatch_workgroups(groups_x, groups_y, jobs);
            if end_job == pass_end { drop(pass.take()); }
            first_job = end_job;
        }
        drop(pass);
        self.uploads.finish();
        if self.failed.load(Ordering::Relaxed) {
            self.uploads.discard_unsubmitted();
            self.discard_atlas();
            bail!("raster device failed during upload");
        }
        if direct {
            #[cfg(windows)]
            let materialize = !DeferredSceneReadback::active();
            #[cfg(target_os = "android")]
            let materialize = false;
            if materialize && let Some(native) = &self.native_frame {
                native.encode_packed(&self.device, &mut encoder, &self.target);
            }
            let frame = self.publish_device_frame(bounds.size, materialize || self.native_frame.is_none());
            if deferred {
                let consumer = encoder.finish();
                if follows_native {
                    if !self.native.commands.submit_after_pending(consumer) {
                        self.uploads.discard_unsubmitted();
                        self.discard_atlas();
                        bail!("submit native raster and packed continuation");
                    }
                } else {
                    submit_gpu_commands(&self.queue, Some(consumer));
                }
                self.uploads.recall();
                if self.failed.load(Ordering::Relaxed) { bail!("raster device failed during submission"); }
                canvas.set_deferred_device_pixels(frame);
            } else {
                #[cfg(windows)]
                {
                    // Verify fallback pixels in the same submission as the draw.
                    // The previous canvas remains usable if that readback fails.
                    let result = canvas.set_device_pixels_with(frame, |pixels| {
                        let measurement = ReadbackTimer::start(ReadbackKind::Device, target_size);
                        let readback = self.readback_buffers.acquire(&self.device, target_size);
                        encoder.copy_buffer_to_buffer(&self.target, 0, &readback, 0, target_size);
                        let submitted = submit_gpu_commands(&self.queue, Some(encoder.finish()));
                        self.uploads.recall();
                        let copied = self.readback_buffers.finish(
                            &self.device, readback, submitted, &self.failed, ReadbackKind::Device, pixels,
                        );
                        if copied && let Some(measurement) = measurement { measurement.complete(); }
                        copied
                    });
                    if result.is_err() {
                        self.uploads.discard_unsubmitted();
                        self.discard_atlas();
                    }
                    result?;
                }
            }
            if let Some((before, seed)) = seed {
                self.previous_planes = Some(CompletedPlanes {
                    native: false, area: target_rect, before, before_revision, native_before: None, seed, parameters,
                    after: CompletedOutput::Device(canvas.clone()),
                    inputs: draws.iter().zip(atlas_versions).map(|(job, version)| (job.source.cloned(), version)).collect(),
                });
            }
            return Ok(true);
        }
        encoder.copy_buffer_to_buffer(&self.target, 0, &self.readback, 0, target_size);
        let map_size = if let Some(timing) = self.timing.as_ref().filter(|_| !direct) {
            encoder.resolve_query_set(&timing.queries, 0..2, &timing.resolve, 0);
            encoder.copy_buffer_to_buffer(&timing.resolve, 0, &self.readback, target_size, TIMING_BYTES);
            target_size + TIMING_BYTES
        } else {
            target_size
        };
        let measurement = ReadbackTimer::start(ReadbackKind::Packed, map_size);
        let submission = submit_gpu_commands(&self.queue, Some(encoder.finish()));
        self.uploads.recall();
        let slice = self.readback.slice(..map_size);
        let (sender, receiver) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| { let _ = sender.send(result); });
        let poll = self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_millis(250)),
        });
        if poll.is_err() { report_readback_failure("packed", &poll); }
        let ready = poll.context("wait for raster readback")
            .and_then(|_| receiver.try_recv().context("receive raster readback")?.context("map raster readback"))
            .and_then(|_| {
                if self.failed.load(Ordering::Relaxed) {
                    bail!("raster device failed during dispatch");
                }
                Ok(())
            });
        if let Err(error) = ready {
            self.readback.unmap();
            self.packed_readback_retry_at = Some(Instant::now() + Duration::from_millis(100));
            return Err(error);
        }
        let mut completed = None;
        let written: Result<()> = (|| {
            let output = slice.get_mapped_range();
            if let Some(timing) = &mut self.timing {
                let timestamps = &output[target_size as usize..];
                let start = u64::from_le_bytes(timestamps[..8].try_into().unwrap());
                let end = u64::from_le_bytes(timestamps[8..].try_into().unwrap());
                if let Some(ticks) = end.checked_sub(start).filter(|&ticks| ticks != 0) {
                    let ns = (ticks as f64 * f64::from(self.queue.get_timestamp_period())).round() as u64;
                    timing.latest = Some((timing.latest.map_or(1, |(sequence, _)| sequence + 1), ns));
                }
            }
            if let Some(transaction) = dirty_readback.take() {
                let revision = dirty_output.context("dirty transaction has no revision")?.revision;
                completed = Some(transaction.commit(canvas, revision, &output[..target_size as usize])?);
            } else {
                for (&region, offset) in regions.iter().zip(offsets) {
                    let [first, row_size] = byte_range(region, stride);
                    let at = offset as usize;
                    replace_rows(canvas, first, stride, row_size, &output[at..at + region.pixels() as usize * 4])?;
                }
            }
            if let Some((before, seed)) = seed {
                self.previous_planes = Some(CompletedPlanes {
                    native: false, area: target_rect, parameters, before, before_revision, native_before: None, seed,
                    after: CompletedOutput::Cpu(output[..target_size as usize].to_vec()),
                    inputs: draws.iter().zip(atlas_versions).map(|(job, version)| (job.source.cloned(), version)).collect(),
                });
            }
            Ok(())
        })();
        self.readback.unmap();
        written?;
        if let Some(CompletedReadback { revision, stats }) = completed
            && crate::perf_detail::gpu_profiling_active()
        {
            report(&format!(
                "list_readback scope=dirty device={} revision={} rects={} pixels={} bytes={} full_pixels={} full_bytes={}",
                revision.device, revision.gpu, stats.rectangles, stats.pixels, stats.bytes,
                stats.full_pixels, stats.full_bytes,
            ));
        }
        if let Some(measurement) = measurement { measurement.complete(); }
        if regions == [bounds] {
            self.full_target = Some((bounds.size, canvas.try_pixels()?.as_ptr() as usize));
        }
        Ok(true)
    }

    fn draw_surface(&mut self, canvas: &mut Canvas, source: &crate::native_tasks::render_tasks::surface_pass::RenderSurface,
        source_canvas: Option<&Canvas>, rect: RasterRect, operation: Draw<'_>) -> Result<bool> {
        if self.failed.load(Ordering::Relaxed) || !self.direct_output_enabled()
            || !native_raster_configured() { return Ok(false); }
        // A RenderSurface may own device-only pixels. Its sampling receivers
        // keep the native bridge even inside a packed model scene; falling
        // back here would materialize that source and stall the CPU.
        let _format = PackedSceneScope::begin(false);
        let size = [canvas.width(), canvas.height()];
        let bounds = RasterRect { origin: [0; 2], size };
        if !bounds.contains(rect) || rect.size.contains(&0) { return Ok(false); }
        let source_device = source_canvas.and_then(device_frame);
        if source_device.is_some_and(|frame| !Arc::ptr_eq(&frame.failed, &self.failed)) { return Ok(false); }
        let native_source = if let Some(frame) = source_device {
            if let Some(native) = &frame.native { Some(native.clone()) }
            else {
                let source_size = [source.width(), source.height()];
                let limits = &self.limits;
                if source_size.iter().any(|&axis| axis > limits.max_texture_dimension_2d)
                    || u64::from(source_size[0]) * u64::from(source_size[1]) * 4
                        > u64::from(limits.max_storage_buffer_binding_size) { return Ok(false); }
                let packed = frame.packed_buffer()?;
                let commands = self.native.commands.clone();
                commands.record_with_buffers(&[packed.clone()], |encoder|
                    Some(self.native.seed_packed(&self.device, encoder, source_size, &packed)))
            }
        } else { None };
        let cpu_source = if native_source.is_none() { Some(source.try_frame()?) } else { None };
        let draws = [RasterJob { rect, source: cpu_source, atlas: None, operation }];
        self.draw_native_jobs(canvas, &draws, native_source.as_ref(), false)
    }

    fn draw_native_jobs(&mut self, canvas: &mut Canvas, draws: &[RasterJob<'_>],
        native_source: Option<&native_raster::NativeFrame>, retain_result: bool) -> Result<bool> {
        if self.failed.load(Ordering::Relaxed) || !self.direct_output_enabled()
            || !native_raster_configured()
            || !native_raster_requested() && draws.iter().all(|draw| draw.operation.compute_supported())
        { return Ok(false); }
        let size = [canvas.width(), canvas.height()];
        let limits = &self.limits;
        let Some(plan) = native_raster::plan_with_source(size, draws,
            limits.max_texture_dimension_2d,
            u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size),
            u64::from(limits.min_storage_buffer_offset_alignment),
            native_source.map(native_raster::NativeFrame::size)) else { return Ok(false); };
        let parameters = &plan.parameters;
        let replaces_canvas = native_raster::starts_with_full_copy(size, draws);
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        if bytes > u64::from(self.limits.max_storage_buffer_binding_size) { return Ok(false); }
        let retain_prefix = retain_result && canvas.device_pixels().is_none() && bytes <= 16 * 1024 * 1024
            && native_source.is_none() && can_retain_plane_inputs(draws);
        let native_before = (retain_prefix && !replaces_canvas).then(|| canvas.share_snapshot());
        let previous = device_frame(canvas);
        if previous.is_some_and(|frame| !Arc::ptr_eq(&frame.failed, &self.failed)) { return Ok(false); }
        let native = previous.and_then(|frame| frame.native.clone());
        let continuation = previous.map(|frame| frame.revision).filter(|_| retain_result
            && bytes <= 16 * 1024 * 1024 && native_source.is_none() && draws.iter().all(|draw| {
                matches!(draw.operation, Draw::PlaneSpan { .. } | Draw::ImageSpan { .. } | Draw::Copy { .. })
            }));
        if let Some(input_revision) = continuation
            && let Some(cached) = &self.previous_continuation
            && cached.input_revision == input_revision && &cached.parameters == parameters
            && cached.sources.len() == draws.len()
            && cached.sources.iter().zip(draws).all(|(identity, job)| match (identity, job.source) {
                (Some(identity), Some(source)) => identity.matches(source),
                (None, None) => true,
                _ => false,
            })
        {
            self.native_frame = device_frame(&cached.output).and_then(|frame| frame.native.clone());
            *canvas = cached.output.clone();
            return Ok(true);
        }
        if retain_prefix && let Some(previous) = &self.previous_planes
            && previous.native && previous.area == (RasterRect { origin: [0; 2], size })
            && &previous.parameters == parameters
            && (replaces_canvas || match &previous.native_before {
                Some(before) => before.try_eq(canvas)?,
                None => false,
            })
            && previous.inputs.len() == draws.len()
            && previous.inputs.iter().zip(draws).all(|((old, _), new)| equal_pixels(old.as_ref(), new.source))
            && let CompletedOutput::Device(output) = &previous.after
        {
            self.native_frame = device_frame(output).and_then(|frame| frame.native.clone());
            *canvas = output.clone();
            return Ok(true);
        }
        let input = if previous.is_none() && !replaces_canvas { Some(canvas.try_pixels()?) } else { None };
        let cached_parameters = (retain_prefix || continuation.is_some()).then(|| parameters.clone());
        self.ensure_target_size(bytes);
        let packed = if !replaces_canvas && native.is_none() { previous.map(DeviceFrame::packed_buffer).transpose()? } else { None };
        let commands = self.native.commands.clone();
        let Some(frame) = commands.record(|encoder| {
            if !replaces_canvas {
                if let Some(packed) = &packed { encoder.copy_buffer_to_buffer(packed, 0, &self.target, 0, bytes); }
                else if let Some(input) = input { commands.upload(encoder, &self.target, input); }
            }
            self.native.try_encode_with_source(&self.device, &self.limits, encoder,
                size, &self.target, native.as_ref(), draws, native_source, plan)
        }) else { return Ok(false); };
        self.full_target = None;
        self.native_frame = Some(frame);
        canvas.set_deferred_device_pixels(self.publish_device_frame(size, false));
        if let Some(parameters) = cached_parameters {
            if let Some(input_revision) = continuation {
                self.previous_continuation = Some(CompletedContinuation {
                    input_revision, parameters,
                    sources: draws.iter().map(|job| job.source.map(RgbaFrame::pixel_identity)).collect(),
                    output: canvas.clone(),
                });
            } else if retain_prefix {
                self.previous_planes = Some(CompletedPlanes {
                    native: true, area: RasterRect { origin: [0; 2], size }, parameters,
                    before: Vec::new(), before_revision: native_before.as_ref().map_or(0, Canvas::content_revision),
                    native_before, seed: None, after: CompletedOutput::Device(canvas.clone()),
                    inputs: draws.iter().map(|job| (job.source.cloned(), None)).collect(),
                });
            }
        }
        Ok(true)
    }

    fn publish_device_frame(&self, size: [u32; 2], packed_ready: bool) -> Arc<DeviceFrame> {
        static NEXT_FRAME: AtomicU64 = AtomicU64::new(1);
        Arc::new(DeviceFrame {
            revision: NEXT_FRAME.fetch_add(1, Ordering::Relaxed), size,
            packed: LazyPacked::new(packed_ready.then(|| self.target.clone())),
            device: self.device.clone(), queue: self.queue.clone(),
            native: self.native_frame.clone(),
            native_commands: self.native.commands.clone(),
            #[cfg(windows)]
            instance: self.instance.clone(),
            #[cfg(windows)]
            adapter: self.adapter.clone(),
            failed: self.failed.clone(),
            readback_buffers: self.readback_buffers.clone(),
            packed_bridge_buffers: self.packed_bridge_buffers.clone(),
        })
    }

    fn ensure_target_size(&mut self, size: u64) {
        if self.target.size() < size || Arc::strong_count(&self.target) != 1 {
            self.bindings.clear();
            let target = self.spares.iter()
                .position(|slot| slot.size() >= size && Arc::strong_count(slot) == 1)
                .map(|index| self.spares.swap_remove(index))
                .unwrap_or_else(|| Arc::new(buffer(&self.device, size, TARGET)));
            let previous = std::mem::replace(&mut self.target, target);
            if self.spares.len() < 3 { self.spares.push(previous); }
        }
        if self.readback.size() < size + TIMING_BYTES {
            self.readback = buffer(&self.device, size + TIMING_BYTES, DOWNLOAD);
        }
    }
}

fn visit_changed_viewport(
    old: &RgbaFrame, new: &RgbaFrame,
    mut visit: impl FnMut([u32; 2], [u32; 2]),
) {
    const TILE: u32 = 128;
    let stride = new.width() * 4;
    let old_pixels = old.pixels();
    let new_pixels = new.pixels();
    for y in (0..new.height()).step_by(TILE as usize) {
        let height = TILE.min(new.height() - y);
        for x in (0..new.width()).step_by(TILE as usize) {
            let width = TILE.min(new.width() - x);
            let start = (y * stride + x * 4) as usize;
            let mut left = width;
            let mut right = 0;
            let mut top = height;
            let mut bottom = 0;
            for row in 0..height {
                let at = start + (row * stride) as usize;
                let end = at + (width * 4) as usize;
                let old_row = &old_pixels[at..end];
                let new_row = &new_pixels[at..end];
                if old_row == new_row { continue; }
                top = top.min(row);
                bottom = row + 1;
                let differs = |(old, new): (&[u8], &[u8])| old != new;
                let pixels = || old_row.chunks_exact(4).zip(new_row.chunks_exact(4));
                left = left.min(pixels().take(left as usize).position(differs).map_or(left, |at| at as u32));
                if let Some(at) = pixels().skip(right as usize).rposition(differs) {
                    right += at as u32 + 1;
                }
            }
            if bottom != 0 {
                visit([x + left, y + top], [right - left, bottom - top]);
            }
        }
    }
}

fn rgba_texture(device: &wgpu::Device, [width, height]: [u32; 2]) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("CS2 immutable RGBA texture"), size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Uint,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn byte_range(region: RasterRect, stride: usize) -> [usize; 2] {
    [region.origin[1] as usize * stride + region.origin[0] as usize * 4, region.size[0] as usize * 4]
}

fn same_source(left: Option<&RgbaFrame>, right: Option<&RgbaFrame>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => std::ptr::eq(left.pixels(), right.pixels()),
        (None, None) => true,
        _ => false,
    }
}

fn equal_pixels(left: Option<&RgbaFrame>, right: Option<&RgbaFrame>) -> bool {
    same_source(left, right) || left.zip(right).is_some_and(|(left, right)| {
        // The renderer records a predecessor only after detecting changed bytes.
        !right.pixel_patch().is_some_and(|(previous, _)| previous.matches(left))
            && left.pixels() == right.pixels()
    })
}

// Called after preflight. Only consecutive, in-bounds copies from regular
// textures can discard earlier source bindings without inspecting pixels.
fn leading_full_copies(size: [u32; 2], draws: &[RasterJob<'_>]) -> usize {
    draws.iter().take_while(|draw| {
        let Draw::Copy { source_origin } = draw.operation else { return false; };
        let Some(source) = draw.source else { return false; };
        draw.atlas.is_none() && draw.rect.origin == [0; 2] && draw.rect.size == size
            && source_origin[0].checked_add(size[0]).is_some_and(|end| end <= source.width())
            && source_origin[1].checked_add(size[1]).is_some_and(|end| end <= source.height())
    }).count()
}

fn can_retain_plane_inputs(draws: &[RasterJob<'_>]) -> bool {
    // Wipe masks are independent inputs outside the prefix cache key.
    draws.iter().all(|draw| !matches!(draw.operation, Draw::Wipe { .. }))
        && source_budget_allows(draws.iter().filter_map(|draw| draw.source),
            GROUP_SOURCE_BYTES, RgbaFrame::pixel_capacity_bytes)
}

fn source_budget_allows<'a>(frames: impl Iterator<Item = &'a RgbaFrame>, limit: u64,
    byte_count: impl Fn(&RgbaFrame) -> usize) -> bool {
    let mut sources = HashSet::new();
    let mut bytes = 0u64;
    for frame in frames {
        if sources.insert(frame.pixels().as_ptr()) {
            let next = byte_count(frame) as u64;
            if next > limit.saturating_sub(bytes) { return false; }
            bytes += next;
        }
    }
    true
}

fn replace_rows(canvas: &mut Canvas, first: usize, stride: usize, row_size: usize, bytes: &[u8]) -> Result<()> {
    let pixels = canvas.try_pixels_mut()?;
    if row_size == stride {
        pixels[first..first + bytes.len()].copy_from_slice(bytes);
    } else {
        for (row, source) in bytes.chunks_exact(row_size).enumerate() {
            let start = first + row * stride;
            pixels[start..start + row_size].copy_from_slice(source);
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn texture_damage_includes_every_channel_and_only_changed_bounds() -> Result<()> {
        let base = RgbaFrame::from_rgba8(4, 3, vec![0; 48])?;
        for mask in 0..4096u32 {
            let mut pixels = base.pixels().to_vec();
            let mut expected: Option<RasterRect> = None;
            for i in 0..12 {
                if mask & (1 << i) == 0 { continue; }
                pixels[(i * 4 + i % 4) as usize] = 1;
                let pixel = RasterRect { origin: [i % 4, i / 4], size: [1, 1] };
                expected = Some(expected.map_or(pixel, |area| area.union(pixel)));
            }
            let next = RgbaFrame::from_rgba8(4, 3, pixels)?;
            assert_eq!(changed_texture_region(&base, &next), expected.map(|area| Rect::new(
                area.origin[0] as i32, area.origin[1] as i32, area.size[0], area.size[1])), "mask={mask}");
        }
        Ok(())
    }

    #[test]
    fn texture_slot_reuses_bytes_and_respects_patches_leases_and_budget() -> Result<()> {
        let slot = Arc::new(());
        let frame = |bytes| RgbaFrame::from_rgba8(7, 5, bytes).map(|image| image.with_upload_slot(slot.clone()));
        let first = frame(vec![0; 140])?;
        let repeat = frame(first.pixels().to_vec())?;
        let mut pixels = first.pixels().to_vec();
        pixels[3] = 17;
        pixels[(2 * 7 + 3) * 4] = 123;
        let changed = frame(pixels)?;
        let region = Rect::new(0, 0, 4, 3);
        let mut cache = VecDeque::new();
        let budget = 4 * 2 * first.pixels().len();
        let entry = CachedTexture::new(&mut cache, budget, &first, ());
        cache.push_back(entry);
        assert_eq!(CachedTexture::plan(&cache, &repeat, |_| false), SourceUpload::Resident(0));
        assert_eq!(CachedTexture::plan(&cache, &changed, |_| true), SourceUpload::InPlace(0, region));
        assert_eq!(CachedTexture::plan(&cache, &changed, |_| false), SourceUpload::CopyPatch(0, region));
        let entry = CachedTexture::new(&mut cache, budget, &changed, ());
        cache.push_back(entry);
        assert_eq!(CachedTexture::plan(&cache, &repeat, |_| false), SourceUpload::Resident(0));
        let dense = frame(vec![127; 140])?;
        assert_eq!(CachedTexture::plan(&cache, &dense, |_| false), SourceUpload::Full);
        assert_eq!(CachedTexture::plan(&cache, &dense, |entry| entry.matches(&first)),
            SourceUpload::InPlace(0, Rect::new(0, 0, 7, 5)));
        let entry = CachedTexture::new(&mut cache, budget, &dense, ());
        cache.push_back(entry);
        assert!(cache[0].snapshot.is_none());
        assert_eq!(cache.iter().filter(|entry| entry.snapshot.is_some()).count(), 2);
        let resized = RgbaFrame::from_rgba8(5, 7, vec![0; 140])?.with_upload_slot(slot);
        assert_eq!(CachedTexture::plan(&cache, &resized, |_| true), SourceUpload::Full);
        CachedTexture::trim_snapshots(&mut cache, 0);
        let patch = Rect::new(6, 4, 1, 1);
        let patched = changed.replace_region_rgba(patch, &[9; 4])?;
        assert_eq!(CachedTexture::plan(&cache, &patched, |_| false), SourceUpload::CopyPatch(1, patch));
        assert!(CachedTexture::new(&mut cache, budget, &patched, ()).snapshot.is_none());
        cache.clear();
        assert_eq!(CachedTexture::plan(&cache, &patched, |_| true), SourceUpload::Full);
        Ok(())
    }

    #[test]
    fn sparse_slot_tracks_new_shared_frames_across_band_boundaries() -> Result<()> {
        let slot = Arc::new(());
        let image = |pixels| RgbaFrame::from_shared_vec_rgba8(257, 67, pixels).map(|f| f.with_upload_slot(slot.clone()));
        let mut bytes = vec![0; 257 * 67 * 4];
        let original = Arc::new(bytes.clone());
        let first = image(original.clone())?;
        let mut cache = VecDeque::new();
        let entry = CachedTexture::new(&mut cache, SOURCE_CACHE_BYTES, &first, ());
        cache.push_back(entry);
        drop(first);
        // A 1028-byte row yields 31 rows per band. Cross both boundaries,
        // including the final partial band, with alpha-only changes.
        for patch in [Rect::new(249, 29, 8, 4), Rect::new(0, 61, 3, 6)] {
            for y in patch.y as usize..patch.y as usize + patch.height as usize {
                for x in patch.x as usize..patch.x as usize + patch.width as usize {
                    bytes[(y * 257 + x) * 4 + 3] = 255;
                }
            }
            let shared = Arc::new(bytes.clone());
            let updated = image(shared.clone())?;
            assert_eq!(CachedTexture::plan(&cache, &updated, |_| true), SourceUpload::InPlace(0, patch));
            cache.pop_front();
            let entry = CachedTexture::new(&mut cache, SOURCE_CACHE_BYTES, &updated, ());
            let snapshot = entry.snapshot.as_ref().context("shared slot snapshot")?;
            assert!(updated.pixel_identity().matches(snapshot));
            assert_eq!(snapshot.pixels().as_ptr(), shared.as_ptr());
            cache.push_back(entry);
            let repeat = image(Arc::new(bytes.clone()))?;
            assert_eq!(CachedTexture::plan(&cache, &repeat, |_| false), SourceUpload::Resident(0));
        }
        assert_eq!(Arc::strong_count(&original), 1);
        assert!(original.iter().all(|&byte| byte == 0));
        Ok(())
    }

    #[test]
    fn texture_asset_aliases_require_equal_pixels_and_keep_both_predecessors() -> Result<()> {
        let asset = |name: &str, pixels| RgbaFrame::from_rgba8(2, 2, pixels)
            .map(|frame| frame.with_asset_source(name.into(), 0));
        let first = asset("a.hg3", vec![1; 16])?;
        let alias = asset("b.hg3", first.pixels().to_vec())?;
        let mut cache = VecDeque::new();
        let entry = CachedTexture::new(&mut cache, 64, &first, ());
        cache.push_back(entry);
        assert_eq!(CachedTexture::plan(&cache, &alias, |_| false), SourceUpload::Resident(0));
        assert!(CachedTexture::resident(&mut cache, 0, &alias).is_some());
        let patch = Rect::new(1, 1, 1, 1);
        for source in [&first, &alias] {
            assert!(cache[0].matches(source));
            let edited = source.replace_region_rgba(patch, &[1, 1, 1, 0])?;
            assert_eq!(CachedTexture::plan(&cache, &edited, |_| false), SourceUpload::CopyPatch(0, patch));
        }
        let replaced = asset("a.hg3", vec![2; 16])?;
        assert_eq!(CachedTexture::plan(&cache, &replaced, |_| true), SourceUpload::Full);
        let collision = asset("c.hg3", replaced.pixels().to_vec())?;
        cache[0].asset.as_mut().context("named resident")?.1 = collision.asset_revision();
        assert_eq!(CachedTexture::plan(&cache, &collision, |_| true), SourceUpload::Full);
        CachedTexture::trim_snapshots(&mut cache, 0);
        assert_eq!(CachedTexture::plan(&cache, &collision, |_| true), SourceUpload::Full);
        cache[0].asset.as_mut().context("trimmed resident")?.1 = first.asset_revision();
        let reloaded = asset("a.hg3", first.pixels().to_vec())?;
        assert_eq!(CachedTexture::plan(&cache, &reloaded, |_| false), SourceUpload::Resident(0));
        assert_eq!(CachedTexture::plan(&cache, &replaced, |_| false), SourceUpload::Full);
        Ok(())
    }

    #[test]
    fn texture_snapshot_charges_spare_capacity_only_to_cpu_history() -> Result<()> {
        let pixels = || {
            let mut bytes = Vec::with_capacity(128);
            bytes.resize(16, 7);
            bytes
        };
        let owned = pixels();
        let shared = Arc::new(pixels());
        for (capacity, frame) in [
            (owned.capacity(), RgbaFrame::from_rgba8(2, 2, owned)?),
            (shared.capacity(), RgbaFrame::from_shared_vec_rgba8(2, 2, shared)?),
        ] {
            let frame = frame.with_upload_slot(Arc::new(()));
            assert_eq!(frame.pixel_capacity_bytes(), capacity);
            let mut cache = VecDeque::new();
            let tight = CachedTexture::new(&mut cache, 4 * (capacity - 1), &frame, ());
            assert_eq!(tight.bytes, 16);
            assert!(tight.snapshot.is_none());
            let exact = CachedTexture::new(&mut cache, 4 * capacity, &frame, ());
            assert!(exact.snapshot.is_some());
            cache.push_back(exact);
            CachedTexture::trim_snapshots(&mut cache, capacity - 1);
            assert!(cache[0].snapshot.is_none());
            assert_eq!(cache[0].bytes, 16);
        }
        Ok(())
    }

    #[test]
    fn texture_snapshot_trim_releases_pixels_in_lru_order() -> Result<()> {
        let mut cache = VecDeque::new();
        let mut owners = Vec::new();
        for index in 0..3 {
            let pixels: Arc<[u8]> = vec![index; 32].into();
            owners.push(Arc::downgrade(&pixels));
            let image = RgbaFrame::from_shared_rgba8(4, 2, pixels)?.with_upload_slot(Arc::new(()));
            let entry = CachedTexture::new(&mut cache, 4 * 96, &image, ());
            cache.push_back(entry);
        }
        let first = cache[0].snapshot.clone().context("retained source")?;
        assert!(CachedTexture::resident(&mut cache, 0, &first).is_some());
        drop(first);
        CachedTexture::trim_snapshots(&mut cache, 64);
        assert_eq!(owners.iter().map(|owner| owner.strong_count()).collect::<Vec<_>>(), [1, 0, 1]);
        CachedTexture::trim_snapshots(&mut cache, 0);
        assert!(owners.iter().all(|owner| owner.upgrade().is_none()));
        assert_eq!(cache.len(), 3);
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn covered_copies_and_unslotted_patches_preserve_submitted_versions() -> Result<()> {
        let _deferred = DeferredSceneReadback::begin();
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let full = RasterRect { origin: [0; 2], size: [65, 3] };
        let copy = Draw::Copy { source_origin: [0; 2] };
        for packed in [false, true] {
            let _format = PackedSceneScope::begin(packed);
            let hidden = RgbaFrame::from_rgba8(65, 3, vec![0; 65 * 3 * 4])?;
            let a = RgbaFrame::from_rgba8(65, 3, [29, 53, 71, 255].repeat(65 * 3))?;
            let b = a.replace_region_rgba(Rect::new(64, 2, 1, 1), &[13, 91, 37, 0])?;
            let c = b.replace_region_rgba(Rect::new(0, 0, 1, 1), &[213, 19, 7, 127])?;
            let mut first = Canvas::new(65, 3)?;
            let draws = [&hidden, &a].map(|source| RasterJob {
                rect: full, source: Some(source), atlas: None, operation: copy,
            });
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut first, &[full], &draws, RasterOutput::Canvas, false));
            assert!(drawn? && raster.native.commands.flush());
            let rows = details.rows(0, 0, 0);
            assert!(rows.contains("texture_upload_bytes=780 "), "{rows}");
            assert!(raster.previous_planes.is_none());

            let mut second = Canvas::new(65, 3)?;
            let changed = [RasterJob { source: Some(&b), ..draws[1] }];
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut second, &[full], &changed, RasterOutput::Canvas, false));
            assert!(drawn? && raster.native.commands.flush());
            let rows = details.rows(0, 1, 0);
            assert!(rows.contains("texture_upload_bytes=4 texture_copy_bytes=0 "), "{rows}");
            if packed { assert!(rows.contains("submits=1 "), "{rows}"); }

            let wide = RasterRect { origin: [0; 2], size: [195, 3] };
            let mut third = Canvas::new(195, 3)?;
            let inputs = [&b, &c, &b];
            let draws = std::array::from_fn::<_, 3, _>(|index| RasterJob {
                rect: RasterRect { origin: [65 * index as u32, 0], size: full.size },
                source: Some(inputs[index]), atlas: None, operation: copy,
            });
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut third, &[wide], &draws, RasterOutput::Canvas, false));
            assert!(drawn?);
            let rows = details.rows(0, 2, 0);
            assert!(rows.contains("texture_upload_bytes=4 texture_copy_bytes=780 "), "{rows}");
            assert_eq!(first.try_pixels()?, a.pixels());
            assert_eq!(second.try_pixels()?, b.pixels());
            for (row, pixels) in third.try_pixels()?.chunks_exact(195 * 4).enumerate() {
                for (piece, input) in pixels.chunks_exact(65 * 4).zip(inputs) {
                    assert_eq!(piece, &input.pixels()[row * 260..(row + 1) * 260]);
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn texture_slot_interleaved_versions_match_pixels_on_native_and_packed_paths() -> Result<()> {
        let _deferred = DeferredSceneReadback::begin();
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let size = [65, 5];
        let full = RasterRect { origin: [0; 2], size: [195, 5] };
        for packed in [false, true] {
            let _format = PackedSceneScope::begin(packed);
            let slot = Arc::new(());
            let frame = |bytes| RgbaFrame::from_rgba8(size[0], size[1], bytes)
                .map(|image| image.with_upload_slot(slot.clone()));
            let mut a = [23, 67, 219, 255].repeat(65 * 5);
            let mut b = a.clone();
            b[4 * (65 * 3 + 63) + 3] = 0;
            for (pass, expected_bytes) in [65 * 5 * 4 + 4, 0, 4].into_iter().enumerate() {
                if pass == 2 { a[4 * (65 * 5 - 1)] = 198; }
                let inputs = [frame(a.clone())?, frame(b.clone())?, frame(a.clone())?];
                let draws = std::array::from_fn::<_, 3, _>(|index| RasterJob {
                    rect: RasterRect { origin: [index as u32 * 65, 0], size },
                    source: Some(&inputs[index]), atlas: None, operation: Draw::Copy { source_origin: [0; 2] },
                });
                let mut canvas = Canvas::new(full.size[0], full.size[1])?;
                let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, || {
                    raster.draw_jobs(&mut canvas, &[full], &draws, RasterOutput::Canvas, false)
                });
                assert!(drawn?);
                let rows = details.rows(0, pass as u64, 0);
                assert!(rows.contains(&format!("texture_upload_bytes={expected_bytes} ")), "{rows}");
                let copied = if pass == 0 { 65 * 5 * 4 } else { 0 };
                assert!(rows.contains(&format!("texture_copy_bytes={copied} ")), "{rows}");
                let mut expected = Vec::new();
                for row in 0..5 {
                    for input in &inputs {
                        expected.extend_from_slice(&input.pixels()[row * 260..(row + 1) * 260]);
                    }
                }
                assert_eq!(canvas.try_pixels()?, expected, "packed={packed} pass={pass}");
            }
        }
        Ok(())
    }

    #[test]
    fn local_list_regions_require_disjoint_exact_coverage() -> Result<()> {
        let canvas = Canvas::new(12, 8)?;
        let source = RgbaFrame::from_rgba8(2, 2, [71, 31, 129, 173].repeat(4))?;
        let areas = [Rect::new(0, 0, 4, 4), Rect::new(8, 0, 4, 4)];
        let jobs = [
            RasterJob { rect: RasterRect { origin: [1, 1], size: [2, 2] }, source: Some(&source),
                atlas: None, operation: Draw::Copy { source_origin: [0; 2] } },
            RasterJob { rect: RasterRect { origin: [9, 1], size: [2, 2] }, source: Some(&source),
                atlas: None, operation: Draw::Copy { source_origin: [0; 2] } },
        ];
        let regions = local_list_regions(&canvas, &areas, &jobs).context("disjoint tiles must be local")?;
        assert_eq!(regions.iter().map(|region| region.pixels()).sum::<u64>(), 32);
        assert_eq!(regions.iter().map(|region| region.pixels() * 4).sum::<u64>(), 128);
        assert!(local_list_regions(&canvas, &[Rect::new(0, 0, 12, 8)], &jobs).is_none());
        assert!(local_list_regions(&canvas,
            &[Rect::new(0, 0, 4, 4), Rect::new(3, 0, 4, 4)], &jobs).is_none());

        let mut halo = jobs[0];
        halo.rect = RasterRect { origin: [1, 1], size: [3, 2] };
        halo.operation = Draw::ListSpan { source_origin: [0; 2], width: 2, left_halo: true, opacity: 173 };
        assert!(local_list_regions(&canvas, &areas[..1], &[halo]).is_none());
        let mut overflow = jobs[0];
        overflow.atlas = Some(None);
        assert!(local_list_regions(&canvas, &areas[..1], &[overflow]).is_none());

        let mut metadata = cs2_renderer::FrameMetadata::raster([2, 2]);
        metadata.bit_depth = 16;
        let source16 = RgbaFrame::from_native_rgba8(2, 2, source.pixels().to_vec(), metadata)?;
        let mut quantized = jobs[0];
        quantized.source = Some(&source16);
        assert!(local_list_regions(&canvas, &areas[..1], &[quantized]).is_none());
        Ok(())
    }

    #[test]
    fn source_budget_counts_shared_pixels_once_and_includes_the_limit() -> Result<()> {
        let first = RgbaFrame::from_rgba8(2, 1, vec![17; 8])?;
        let shared = first.clone();
        let second = RgbaFrame::from_rgba8(3, 1, vec![23; 12])?;
        let fits = |frames: &[&RgbaFrame], limit| {
            source_budget_allows(frames.iter().copied(), limit, RgbaFrame::pixel_capacity_bytes)
        };
        assert!(fits(&[&first, &shared, &second], 20));
        assert!(!fits(&[&first, &shared, &second], 19));
        assert!(fits(&[&first, &shared], 8));
        let mut pixels = Vec::with_capacity(128);
        pixels.resize(8, 17);
        let oversized = RgbaFrame::from_rgba8(2, 1, pixels)?;
        assert!(!fits(&[&oversized], 8));
        assert!(fits(&[&oversized, &oversized], oversized.pixel_capacity_bytes() as u64));
        assert!(source_budget_allows([&oversized].into_iter(), 8, |frame| frame.pixels().len()));
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn packed_atlas_updates_resident_subrectangles_without_touching_other_pixels() -> Result<()> {
        let mut raster = Raster::new()?;
        let size = [260, 132];
        let full = RasterRect { origin: [0; 2], size };
        let mut canvas = Canvas::new(size[0], size[1])?;
        let mut pixels = [12, 39, 75, 173].repeat((size[0] * size[1]) as usize);
        for pass in 0..2 {
            if pass == 1 {
                for x in [130, 258] {
                    let offset = ((129 * size[0] + x) * 4) as usize;
                    pixels[offset..offset + 4].copy_from_slice(&[95, 31, 217, 231]);
                }
            }
            let source = RgbaFrame::from_rgba8(size[0], size[1], pixels.clone())?;
            let draws = [RasterJob {
                rect: full,
                source: Some(&source),
                atlas: Some(None),
                operation: Draw::Copy { source_origin: [0; 2] },
            }];
            assert!(raster.draw_jobs(&mut canvas, &[full], &draws, RasterOutput::Canvas, false)?);
            assert_eq!(canvas.try_pixels()?, pixels);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn native_prefix_over_source_budget_keeps_drawing_without_retaining_inputs() -> Result<()> {
        let _format = PackedSceneScope::begin(false);
        let _deferred = DeferredSceneReadback::begin();
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let mut sources = Vec::new();
        for red in 0..17u8 {
            sources.push(RgbaFrame::from_rgba8(1024, 1024, [red, 31, 47, 255].repeat(1024 * 1024))?);
        }
        let full = RasterRect { origin: [0; 2], size: [8; 2] };
        let draws: Vec<_> = sources.iter().map(|source| RasterJob { rect: full, source: Some(source),
            atlas: None, operation: Draw::Copy { source_origin: [0; 2] } }).collect();
        let mut canvas = Canvas::new(8, 8)?;
        assert!(raster.draw_jobs(&mut canvas, &[full], &draws, RasterOutput::Canvas, true)?);
        assert!(device_frame(&canvas).is_some_and(|frame| frame.native.is_some()),
            "the prefix cache budget must preserve the native rendering path");
        assert!(raster.previous_planes.is_none(), "68 MiB of distinct sources must not be retained by the prefix cache");
        assert_eq!(canvas.try_pixels()?, [16, 31, 47, 255].repeat(8 * 8),
            "skipping prefix retention must preserve every ordered copy");
        Ok(())
    }

    #[test]
    fn raster_argument_records_preserve_shader_words_and_reject_overflow() -> Result<()> {
        let mask = RgbaFrame::from_rgba8(1, 1, vec![0; 4])?;
        let vertices = [[[1.0, -2.0, 3.0, 4.0, 0.5, 0.0]; 3]];
        let mut triangles = vec![0x12345678, 3, 1, 8, 9];
        triangles.extend(vertices.iter().flatten().flatten().map(|v| f32::to_bits(*v)));
        let cases = [
            (Draw::PlaneSpan { source_origin: [2, 3], opacity: 77, blend: BlendMode::SourceOver }, vec![2, 3, 77, 0]),
            (Draw::PlaneTriangles { vertices: &vertices, source_origin: [8, 9], argb: 0x12345678,
                blend: BlendMode::Multiply }, triangles),
            (Draw::ListSpan { source_origin: [4, 5], width: 6, left_halo: true, opacity: 7 }, vec![4, 5, 6, 1, 7]),
            (Draw::ListAffine { inverse: [-1, 2, -3, 4], offset: [-5, 6], base: [7, -8], opacity: 9,
                blend: BlendMode::InvertDestination }, vec![u32::MAX, 2, (-3i32) as u32, 4, (-5i32) as u32, 6, 7, (-8i32) as u32, 9, 4]),
            (Draw::Copy { source_origin: [9, 8] }, vec![9, 8]),
            (Draw::ImageSpan { source_origin: [7, 6], opacity: 5 }, vec![7, 6, 5]),
            (Draw::DiffuseFrame { alpha: 4 }, vec![4]),
            (Draw::Wipe { mask: &mask, step: WipeStep::Hard(3) }, vec![0, 3]),
            (Draw::Wipe { mask: &mask, step: WipeStep::Soft(-2) }, vec![1, (-2i32) as u32]),
            (Draw::EffectSpans { taps: &[([-1, 2], 3), ([4, -5], 6)] }, vec![2, u32::MAX, 2, 3, 4, (-5i32) as u32, 6]),
        ];
        for (operation, expected) in cases {
            let mut record = [0u8; ARGS_BYTES as usize];
            let mut args = RasterArgs::new(&mut record[..ARGS_BYTES as usize - 4]);
            operation.append_args(&mut args);
            assert!(!args.overflow);
            assert_eq!(args.words, expected.len());
            assert_eq!(&record[..expected.len() * 4], expected.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<_>>());
            assert!(record[expected.len() * 4..].iter().all(|&byte| byte == 0));
        }
        let mut record = [0u8; 12];
        let mut args = RasterArgs::new(&mut record[..8]);
        args.extend([1, 2]);
        assert!(!args.overflow);
        args.push(3);
        assert!(args.overflow);
        assert_eq!(record, [1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn plane_prefix_survives_device_continuation() -> Result<()> {
        for packed in [false, true] {
            let _format = PackedSceneScope::begin(packed);
            verify_plane_prefix_survives_device_continuation()?;
        }
        Ok(())
    }

    fn verify_plane_prefix_survives_device_continuation() -> Result<()> {
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let full = RasterRect { origin: [0; 2], size: [64, 64] };
        let patch = RasterRect { origin: [8, 8], size: [16, 16] };
        let background = RgbaFrame::from_rgba8(64, 64, [13, 23, 43, 255].repeat(64 * 64))?;
        let foreground = RgbaFrame::from_rgba8(16, 16, [77, 55, 33, 255].repeat(16 * 16))?;
        let copy = Draw::Copy { source_origin: [0; 2] };
        let prefix = [RasterJob { rect: full, source: Some(&background), atlas: None, operation: copy }];
        let continuation = [RasterJob { rect: patch, source: Some(&foreground), atlas: None, operation: copy }];
        let mut canvas = Canvas::new(64, 64)?;

        assert!(raster.draw_jobs(&mut canvas, &[full], &prefix, RasterOutput::Canvas, true)?);
        let cached = raster.previous_planes.as_ref().context("retained full overwrite")?;
        assert!(cached.native_before.is_none() && cached.before.is_empty() && cached.seed.is_none());
        let prefix_revision = frame_revision(&canvas).context("missing device prefix")?;
        assert!(raster.draw_jobs(&mut canvas, &[patch], &continuation, RasterOutput::Canvas, true)?);
        assert_ne!(frame_revision(&canvas), Some(prefix_revision));
        assert_eq!(canvas.pixel(8, 8)?, cs2_renderer::Color::rgb(77, 55, 33));

        let mut next = Canvas::new(64, 64)?;
        next.clear(cs2_renderer::Color::rgba(31, 29, 7, 41));
        let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, ||
            raster.draw_jobs(&mut next, &[full], &prefix, RasterOutput::Canvas, true));
        assert!(drawn?);
        assert_eq!(frame_revision(&next), Some(prefix_revision));
        assert_eq!(next.pixels(), background.pixels());
        assert!(!detail.rows(0, 0, 0).contains("gpu_commands"), "unchanged prefix must reuse its device result without encoding commands");
        let changed = RgbaFrame::from_rgba8(64, 64, [17, 27, 47, 255].repeat(64 * 64))?;
        let changed_prefix = [RasterJob { source: Some(&changed), ..prefix[0] }];
        let mut changed_canvas = Canvas::new(64, 64)?;
        assert!(raster.draw_jobs(&mut changed_canvas, &[full], &changed_prefix, RasterOutput::Canvas, true)?);
        assert_ne!(frame_revision(&changed_canvas), Some(prefix_revision));
        assert_eq!(changed_canvas.pixels(), changed.pixels(), "source changes must invalidate the cached prefix");

        let mut partial = Canvas::new(64, 64)?;
        partial.clear(cs2_renderer::Color::rgba(7, 11, 13, 29));
        let mut repeated = partial.share_snapshot();
        let seed_allocation = partial.try_pixels()?.as_ptr();
        assert!(raster.draw_jobs(&mut partial, &[full], &continuation, RasterOutput::Canvas, true)?);
        let cached = raster.previous_planes.as_ref().context("retained partial prefix")?;
        if cached.native {
            let seed = cached.native_before.as_ref().context("partial prefix requires a CPU seed snapshot")?;
            assert!(seed.device_pixels().is_none());
            assert_eq!(seed.try_pixels()?.as_ptr(), seed_allocation);
        } else {
            assert!(cached.seed.is_some() && !cached.before.is_empty());
        }
        let revised = foreground.replace_region_rgba(Rect::new(15, 15, 1, 1), &[9, 31, 57, 255])?;
        let revised_draws = [RasterJob { source: Some(&revised), ..continuation[0] }];
        assert!(raster.draw_jobs(&mut repeated, &[full], &revised_draws, RasterOutput::Canvas, true)?);
        assert_eq!(repeated.pixel(0, 0)?, cs2_renderer::Color::rgba(7, 11, 13, 29));
        assert_eq!(repeated.pixel(23, 23)?, cs2_renderer::Color::rgb(9, 31, 57));
        assert_eq!(partial.pixel(23, 23)?, cs2_renderer::Color::rgb(77, 55, 33));
        let mut alternate = Canvas::new(64, 64)?;
        let outside = cs2_renderer::Color::rgba(3, 12, 45, 123);
        alternate.clear(outside);
        assert!(raster.draw_jobs(&mut alternate, &[full], &continuation, RasterOutput::Canvas, true)?);
        raster.discard_plane_output();
        assert!(raster.previous_planes.is_none() && raster.previous_continuation.is_none());
        assert_eq!(alternate.pixel(0, 0)?, outside);
        assert_eq!(alternate.pixel(8, 8)?, cs2_renderer::Color::rgb(77, 55, 33));
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn ill_conditioned_particle_edges_fall_back_to_exact_cpu_scene() -> Result<()> {
        verify_particle_precision_fallback(
            [[-9500., -9500., 0.], [500., 501., 0.], [501., 503., 0.]], [499, 500])
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn scaled_ill_conditioned_particle_edges_fall_back_to_exact_cpu_scene() -> Result<()> {
        verify_particle_precision_fallback(
            [[-1187.875, -1188., 0.], [62.125, 62.125, 0.], [62.25, 62.375, 0.]], [62, 62])
    }

    fn verify_particle_precision_fallback(points: [[f32; 3]; 3], sample: [usize; 2]) -> Result<()> {
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let background = RgbaFrame::from_rgba8(1280, 720, [13, 23, 43, 255].repeat(1280 * 720))?;
        let vertices = points.map(|position| crate::particle_vm::ParticleVertex {
                position, color: 0xfff0417b, ..Default::default()
            });
        let mut expected = Canvas::from_rgba8(1280, 720, background.pixels().to_vec())?;
        crate::particle_render::triangle(&mut expected, vertices, None, BlendMode::SourceOver)?;
        let offset = (sample[1] * 1280 + sample[0]) * 4;
        assert_eq!(&expected.pixels()[offset..offset + 4], &[240, 65, 123, 255]);
        let mut actual = Canvas::new(1280, 720)?;
        let _deferred = DeferredSceneReadback::begin();
        let full = RasterRect { origin: [0; 2], size: [1280, 720] };
        assert!(raster.draw_jobs(&mut actual, &[full], &[RasterJob { rect: full,
            source: Some(&background), atlas: None, operation: Draw::Copy { source_origin: [0; 2] },
        }], RasterOutput::Canvas, false)?);
        assert!(actual.exclusive_deferred_pixels().is_some(), "fallback setup must retain unread GPU pixels");
        RASTER.with_borrow_mut(|slot| *slot = Some(raster));
        let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
            let _scope = scene_draw_scope(77, 16);
            crate::particle_render::triangle(&mut actual, vertices, None, BlendMode::SourceOver)
        });
        drawn?;
        assert!(actual.device_pixels().is_none(), "ill-conditioned geometry must use portable precision fallback");
        let rows = detail.rows(0, 0, 0);
        assert!(rows.contains("device_calls=1"), "fallback must retain the existing complete GPU scene: {rows}");
        assert_eq!(actual.pixels(), expected.pixels(), "precision fallback must match every CPU pixel exactly");
        RASTER.with_borrow_mut(Option::take);
        Ok(())
    }

    #[test]
    #[ignore = "requires hardware DX12 and the full local vivo game fixture"]
    fn real_em_note_native_task_mixes_gpu_scene_without_readback() -> Result<()> {
        use std::time::Instant;
        use cs2_script::{KcsProgram, NativeReturn, Vm};
        let _deferred = DeferredSceneReadback::begin();
        let root = std::path::PathBuf::from(std::env::var_os("CS2_EMOTE_FIXTURE_ROOT")
            .context("full vivo game fixture directory required")?);
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let scratch = std::env::temp_dir().join(format!("cs2-note-scene-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&scratch)?;
        let mut host = crate::HeadlessPlayer::open_with_save_root(&scratch, scratch.join("save"))?;
        host.scan.resources = cs2_runtime::ResourceIndex::scan_with_name_seed(&root, Some(0x0F6BB0AE))?;
        host.scan.resources.initialize_resource_router()?;
        // Native numbering is the exact game PE's identified particle profile.
        host.data_services.particle_message_pe_sha256 = Some(
            cs2_runtime::engine_identity_quirks::ReviewedEngine::Nekopara.sha256());
        host.canvas = Canvas::new(1280, 720)?;
        host.graphics_canvas = Canvas::new(1280, 720)?;
        // CST #210 binds an existing task through the ordinary source service.
        // A live unloaded kind16 supplies this fixture's explicit position;
        // creating an M2 actor would additionally require its startup surface.
        let attachment = host.with_host(|host| Ok(host.create_task_object(16, 0, b"note-attachment", b"")?))?;
        host.scene_nodes.get_mut(&attachment).unwrap().position = [640., 360., 0.];
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let background = RgbaFrame::from_rgba8(1280, 720, [27, 67, 107, 191].repeat(1280 * 720))?;
        let full = RasterRect { origin: [0; 2], size: [1280, 720] };
        let projection = crate::movie_plane_render::MoviePlaneProjection::default();
        let cameras = BTreeMap::new();
        let mut visible_samples = 0usize;
        for (image, scale) in [("tex_em04", 100f32), ("tex_em04h", 95f32)] {
            let task = host.with_host(|host| Ok(host.create_task_object(16, 0, b"em-note-fixture", b"")?))?;
            let mut data = vec![0; 1024];
            data[..8].copy_from_slice(b"em_note\0");
            data[128..128 + image.len()].copy_from_slice(image.as_bytes());
            // scene.int/01.cst records415..419 supply partition, direction,
            // scale and fade/hold/fade. Attachment coordinates remain explicit
            // test input because the original #205/#206 were not logged.
            for (index, value) in [1f32, 640., 360., 1., scale, 30., 60., 60.].into_iter().enumerate() {
                data[256 + index * 4..260 + index * 4].copy_from_slice(&value.to_bits().to_le_bytes());
            }
            let mut vm = Vm::from_program(KcsProgram::from_code(&[0x3b], data, 1024)?)?;
            let args: Vec<u8> = [task, 0, 128, 3, 37000f32.to_bits(), 256].into_iter()
                .flat_map(u32::to_le_bytes).collect();
            let loaded = host.with_host(|host| Ok(host.load_particle_native(693, &args, &mut vm)?))?;
            assert!(matches!(loaded, NativeReturn::Value(1)), "native693 must load the real SDK2 resource");
            let binding: Vec<u8> = [task, attachment].into_iter().flat_map(u32::to_le_bytes).collect();
            host.with_host(|host| Ok(host.control_particle_native(427, &binding, &mut vm)?))?;
            host.with_host(|host| Ok(host.control_particle_native(272, &task.to_le_bytes(), &mut vm)?))?;
            let state = &host.particles[&task];
            assert!(state.plugin.is_some() && state.runner.is_none());
            assert!(state.program_name.ends_with("em_note.ppi"));
            assert!(state.image_name.contains(image));
            let program_name = state.program_name.clone();
            let image_name = state.image_name.clone();
            let texture = state.texture.clone().context("real note texture must decode")?;
            println!("real_particle_source scene=scene.int/01.cst records=415..426 original_task=35 task={task} kind=16 native=693 command=314 program={program_name:?} image={image_name:?} texture={}x{}", texture.width(), texture.height());
            for frame in 2166..=2196u32 {
                assert!(host.with_host(|host| Ok(host.advance_particle_task(task, frame, 4096)?))?);
                if ![2166, 2167, 2176, 2186, 2196].contains(&frame) { continue; }
                let snapshot = host.particles[&task].rendered.as_ref().context("native update must commit SDK snapshot")?.clone();
                assert!(snapshot.active && snapshot.frame_complete);
                let triangles = snapshot.projected_quads(&crate::particle_vm::ParticleProjection::default())?.len() * 2;
                assert!(triangles > 0, "real plugin must submit its own geometry");
                let mut expected = Canvas::from_rgba8(1280, 720, background.pixels().to_vec())?;
                let cpu_started = Instant::now();
                assert!(crate::particle_native::draw_ordinary_task(task, &mut expected, &host.particles,
                    &projection, &cameras, f32::NEG_INFINITY, f32::INFINITY)?);
                let cpu_us = cpu_started.elapsed().as_micros();
                if frame == 2176 {
                    // Keep the producing device alive, but leave the shared
                    // acceleration slot empty to exercise the original
                    // software callback after a device-owned scene layer.
                    let mut baseline = Canvas::new(1280, 720)?;
                    assert!(raster.draw_jobs(&mut baseline, &[full], &[RasterJob { rect: full,
                        source: Some(&background), atlas: None, operation: Draw::Copy { source_origin: [0; 2] },
                    }], RasterOutput::Canvas, false)?);
                    assert!(baseline.exclusive_deferred_pixels().is_some(),
                        "software fallback setup must retain unread GPU pixels");
                    let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
                        let _task = scene_draw_scope(task, 16);
                        crate::particle_native::draw_ordinary_task(task, &mut baseline, &host.particles,
                            &projection, &cameras, f32::NEG_INFINITY, f32::INFINITY)
                    });
                    assert!(drawn?);
                    let rows = detail.rows(0, u64::from(frame), 0);
                    assert!(rows.contains("device_calls=1") && rows.contains("device_bytes=3686400"),
                        "real software callback must reproduce the observed full-frame barrier: {rows}");
                    assert_eq!(baseline.pixels(), expected.pixels());
                    println!("real_particle_cpu_baseline task={task} kind=16 frame={frame} source={image_name:?}\n{rows}");
                }
                let mut actual = Canvas::new(1280, 720)?;
                assert!(raster.draw_jobs(&mut actual, &[full], &[RasterJob { rect: full,
                    source: Some(&background), atlas: None, operation: Draw::Copy { source_origin: [0; 2] },
                }], RasterOutput::Canvas, false)?);
                RASTER.with_borrow_mut(|slot| *slot = Some(raster));
                let gpu_started = Instant::now();
                let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
                    let _task = scene_draw_scope(task, 16);
                    crate::particle_native::draw_ordinary_task(task, &mut actual, &host.particles,
                        &projection, &cameras, f32::NEG_INFINITY, f32::INFINITY)
                });
                let gpu_cpu_us = gpu_started.elapsed().as_micros();
                assert!(drawn?);
                assert!(actual.device_pixels().is_some(), "real particle materialized device scene");
                let rows = detail.rows(0, u64::from(frame), 0);
                assert!(!rows.contains("gpu_output "), "real particle intermediate readback: {rows}");
                let max_error = actual.pixels().iter().zip(expected.pixels())
                    .map(|(a,b)| a.abs_diff(*b)).max().unwrap_or(0);
                assert!(max_error <= 2, "{image} frame={frame} differs from f64 reference by {max_error}");
                visible_samples += usize::from(expected.pixels() != background.pixels());
                assert_eq!(host.particles[&task].rendered.as_ref(), Some(&snapshot), "composition must not advance SDK state");
                println!("real_particle_mixed_scene task={task} kind=16 frame={frame} triangles={triangles} cpu_us={cpu_us} gpu_cpu_us={gpu_cpu_us} device_calls=0 packed_calls=0 max_error={max_error}");
                raster = RASTER.with_borrow_mut(Option::take).unwrap();
            }
        }
        assert!(visible_samples >= 4, "real texture and plugin must change the scene after fade-in");
        drop(host);
        std::fs::remove_dir_all(scratch)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn particle_triangles_preserve_device_scene_and_cpu_reference() -> Result<()> {
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let background = RgbaFrame::from_rgba8(32, 24, [23, 47, 91, 191].repeat(32 * 24))?;
        let texture = RgbaFrame::from_rgba8(2, 2, vec![
            255, 31, 47, 255, 17, 239, 59, 128, 31, 53, 251, 191, 233, 211, 7, 64,
        ])?;
        let mut actual = Canvas::new(32, 24)?;
        let mut expected = Canvas::from_rgba8(32, 24, background.pixels().to_vec())?;
        let rect = RasterRect { origin: [0; 2], size: [32, 24] };
        assert!(raster.draw_jobs(&mut actual, &[rect], &[RasterJob {
            rect, source: Some(&background), atlas: None,
            operation: Draw::Copy { source_origin: [0; 2] },
        }], RasterOutput::Canvas, false)?);
        let vertices = [
            crate::particle_vm::ParticleVertex { position: [2., 3., 0.], rhw: 1., uv: [0., 1.], color: 0xbfffffff },
            crate::particle_vm::ParticleVertex { position: [28., 3., 0.], rhw: 0.5, uv: [1., 1.], color: 0xdfafffff },
            crate::particle_vm::ParticleVertex { position: [2., 21., 0.], rhw: 2., uv: [0., 0.], color: 0xefffffaf },
        ];
        // No raster exists while computing the independent f64 software image.
        for mode in [BlendMode::SourceOver, BlendMode::AddSource, BlendMode::Multiply] {
            crate::particle_render::triangle(&mut expected, vertices, Some(&texture), mode)?;
        }
        RASTER.with_borrow_mut(|slot| *slot = Some(raster));
        let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, || -> Result<()> {
            for mode in [BlendMode::SourceOver, BlendMode::AddSource, BlendMode::Multiply] {
                crate::particle_render::triangle(&mut actual, vertices, Some(&texture), mode)?;
            }
            Ok(())
        });
        drawn?;
        assert!(actual.device_pixels().is_some(), "particle draw materialized the GPU scene on CPU");
        let rows = detail.rows(0, 0, 0);
        // Zero-readback captures omit the gpu_output row entirely.
        assert!(!rows.contains("gpu_output "), "unexpected scene readback: {rows}");
        let actual_pixels = actual.pixels();
        let max_error = actual_pixels.iter().zip(expected.pixels()).map(|(a,b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_error <= 2, "f32 filtered scene differs from f64 reference by {max_error}");
        RASTER.with_borrow_mut(Option::take);
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn movie_plane_preserves_device_scene_clip_and_cpu_reference() -> Result<()> {
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let background = RgbaFrame::from_rgba8(32, 24, [43, 79, 113, 127].repeat(32 * 24))?;
        let texture = RgbaFrame::from_rgba8(2, 2, vec![255, 0, 17, 255, 3, 251, 5, 255,
            7, 13, 239, 128, 227, 211, 199, 191])?;
        let node = crate::SceneNode { id: 81, kind: 568, parent: 0, name: "movie-probe".into(),
            size: [26., 18.], position: [0.; 3], scale: [1.; 3], color: 0xbfffffff,
            overlay_color: 0, visible: true, initialized: true, fes_block_name: Vec::new(),
            fes_object_prefix: Vec::new(), fes_bank: 0, fes_parameters: crate::SceneNode::empty_fes_parameters() };
        let properties = crate::movie_plane::PlaneProperties {
            clip: Some(Rect::new(5, 4, 18, 13)), ..Default::default()
        };
        let camera = crate::movie_plane::PlaneCamera::default();
        let projection = crate::movie_plane_render::MoviePlaneProjection::default();
        let mut expected = Canvas::from_rgba8(32, 24, background.pixels().to_vec())?;
        assert!(crate::movie_plane_render::draw_movie(&mut expected, &texture, [2., 3., 0.],
            [26., 18.], &node, &properties, &camera, &projection)?);
        let mut actual = Canvas::new(32, 24)?;
        let rect = RasterRect { origin: [0; 2], size: [32, 24] };
        assert!(raster.draw_jobs(&mut actual, &[rect], &[RasterJob { rect, source: Some(&background),
            atlas: None, operation: Draw::Copy { source_origin: [0; 2] } }], RasterOutput::Canvas, false)?);
        RASTER.with_borrow_mut(|slot| *slot = Some(raster));
        let (result, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
            crate::movie_plane_render::draw_movie(&mut actual, &texture, [2., 3., 0.],
                [26., 18.], &node, &properties, &camera, &projection)
        });
        assert!(result?);
        assert!(actual.device_pixels().is_some(), "movie plane materialized the GPU scene on CPU");
        let rows = detail.rows(0, 0, 0);
        assert!(!rows.contains("gpu_output "), "unexpected scene readback: {rows}");
        let error = actual.pixels().iter().zip(expected.pixels()).map(|(a,b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(error <= 1, "filtered movie differs from f64 reference by {error}");
        RASTER.with_borrow_mut(Option::take);
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn particle_snapshot_batches_overlapping_quads_without_readback() -> Result<()> {
        use crate::particle_vm::{ParticleCanvas, ParticleQuad, ParticleRenderSnapshot, ParticleVertex};
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let background = RgbaFrame::from_rgba8(32, 24, (0..32 * 24).flat_map(|pixel| {
            [31, 61, 97, [0, 1, 127, 255][pixel % 4]]
        }).collect())?;
        let quads: Vec<_> = [([2., 3.], 0x7f4d83cd), ([7., 6.], 0xbfcb713b)].into_iter()
            .enumerate().map(|(index, (origin, color))| ParticleQuad {
                index: index as u32, flag: 1, offset: [0.; 4], depth_bias: 0.,
                vertices: [[0., 0.], [19., 0.], [0., 13.], [19., 13.]].map(|offset| ParticleVertex {
                    position: [origin[0] + offset[0], origin[1] + offset[1], 0.], color,
                    ..Default::default()
                }),
            }).collect();
        let mut snapshot = ParticleRenderSnapshot { active: true, frame_complete: true,
            elapsed: 1, previous_elapsed: 0, current_quad: 0, render_mode: 0, opacity: 256,
            canvas: ParticleCanvas::at_depth([32, 24], 0.), quads };
        for mode in 0..6 {
            snapshot.render_mode = mode;
            let mut expected = Canvas::from_rgba8(32, 24, background.pixels().to_vec())?;
            crate::particle_render::draw(&mut expected, &snapshot, None)?;
            let mut actual = Canvas::new(32, 24)?;
            let full = RasterRect { origin: [0; 2], size: [32, 24] };
            assert!(raster.draw_jobs(&mut actual, &[full], &[RasterJob { rect: full,
                source: Some(&background), atlas: None, operation: Draw::Copy { source_origin: [0; 2] },
            }], RasterOutput::Canvas, false)?);
            RASTER.with_borrow_mut(|slot| *slot = Some(raster));
            let (drawn, detail) = crate::perf_detail::HostPerfDetails::capture(false, || {
                crate::particle_render::draw(&mut actual, &snapshot, None)
            });
            drawn?;
            assert!(actual.device_pixels().is_some(), "snapshot materialized scene for mode {mode}");
            let rows = detail.rows(0, 0, 0);
            assert!(!rows.contains("gpu_output "), "unexpected batch readback: {rows}");
            assert_eq!(actual.pixels(), expected.pixels(), "overlap/shared-edge mismatch mode {mode}");
            raster = RASTER.with_borrow_mut(Option::take).unwrap();
        }
        Ok(())
    }

    #[test]
    fn missing_emote_raster_reason_distinguishes_lifecycle_states() {
        assert_eq!(
            missing_emote_raster_reason(RasterStatus::NotCreated),
            "Raster has not been created"
        );
        assert_eq!(
            missing_emote_raster_reason(RasterStatus::InitializationFailed),
            "Raster initialization failed"
        );
        assert!(missing_emote_raster_reason(RasterStatus::Disabled).contains("disabled"));
        assert!(missing_emote_raster_reason(RasterStatus::Ready).contains("empty"));
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn scaled_tinted_text_stays_on_device_and_matches_cpu() -> Result<()> {
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        RASTER.with_borrow_mut(|slot| *slot = Some(raster));
        let _deferred = DeferredSceneReadback::begin();
        let source = RgbaFrame::from_rgba8(641, 197, (0..641 * 197).flat_map(|index| {
            let value = index as u8;
            [value, value.wrapping_add(43), value.wrapping_add(87), [0, 1, 128, 255][index % 4]]
        }).collect())?;
        let background = RgbaFrame::from_rgba8(1280, 448, (0..1280 * 448).flat_map(|index|
            [23, 45, 67, [0, 1, 128, 255][index % 4]]).collect())?;
        let full = RasterRect { origin: [0; 2], size: [1280, 448] };
        for packed in [false, true] {
        let _format = PackedSceneScope::begin(packed);
        for blend in [BlendMode::SourceOver, BlendMode::AddSource, BlendMode::AddDestination,
            BlendMode::Multiply, BlendMode::InvertDestination, BlendMode::AddMultiply,
            BlendMode::ListAlphaFromRed, BlendMode::ListAlphaFromGreen,
            BlendMode::ListAlphaFromBlue, BlendMode::ListAlphaFromAlpha] {
        for (scale, position, clip) in [
            ([1., 1.], [-3, 5], None),
            ([1.5, 2.], [7, -2], None),
            ([0.8, 0.7], [-8, 3], Some(Rect::new(9, 4, 377, 19))),
            ([2., 1.25], [0, 4], None),
        ] {
            let mut options = ImageDrawOptions::new(cs2_renderer::Point::new(position[0], position[1]));
            options.scale_x = scale[0]; options.scale_y = scale[1];
            options.clip = clip; options.opacity = if blend.is_list_alpha_mask() { 0 } else { 173 };
            options.blend_mode = blend;
            let tint = 0xb37f9dc9;
            let mut tinted = source.pixels().to_vec();
            for pixel in tinted.chunks_exact_mut(4) {
                for (value, factor) in pixel.iter_mut().zip([127u16, 157, 201, 179]) {
                    *value = ((u16::from(*value) * factor + 127) / 255) as u8;
                }
            }
            let tinted = RgbaFrame::from_rgba8(source.width(), source.height(), tinted)?;
            let mut expected = Canvas::from_rgba8(1280, 448, background.pixels().to_vec())?;
            expected.draw_frame(&tinted, &options)?;
            let mut actual = Canvas::new(1280, 448)?;
            assert!(RASTER.with_borrow_mut(|slot| slot.as_mut().unwrap().draw_jobs(&mut actual,
                &[full], &[RasterJob { rect: full, source: Some(&background), atlas: None,
                    operation: Draw::Copy { source_origin: [0; 2] } }], RasterOutput::Canvas, false))?);
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                draw_image_with_tint(&mut actual, &source, &options, tint));
            assert!(drawn);
            assert!(actual.device_pixels().is_some(), "scaled/tinted text materialized the scene");
            if packed { assert!(device_frame(&actual).unwrap().native.is_none()); }
            let rows = details.rows(0, 0, 0);
            assert!(!rows.contains("gpu_output "), "image tiles introduced a readback: {rows}");
            assert!(!rows.contains("lazy_packs=") || rows.contains("lazy_packs=0"),
                "the image draw changed its scene format: {rows}");
            assert_eq!(actual.try_pixels()?, expected.try_pixels()?, "packed={packed} blend={blend:?} scale={scale:?} clip={clip:?}");
        }
        }
        }
        RASTER.with_borrow_mut(Option::take);
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn packed_list_clears_the_shared_target_and_keeps_overlaps_ordered() -> Result<()> {
        let mut raster = Raster::new()?;
        let full = RasterRect { origin: [0; 2], size: [8, 2] };
        let sources = [
            RgbaFrame::from_rgba8(4, 2, [177, 35, 15, 182].repeat(8))?,
            RgbaFrame::from_rgba8(4, 2, [3, 69, 121, 144].repeat(8))?,
            RgbaFrame::from_rgba8(4, 2, [81, 209, 99, 164].repeat(8))?,
        ];
        let jobs = std::array::from_fn::<_, 3, _>(|index| RasterJob {
            rect: RasterRect { origin: [[0, 0], [4, 0], [2, 0]][index], size: [4, 2] },
            source: Some(&sources[index]),
            atlas: None,
            operation: Draw::ListSpan { source_origin: [0; 2], width: 4, left_halo: false, opacity: 211 },
        });
        let mut expected = Canvas::new(8, 2)?;
        for job in &jobs {
            assert!(raster.draw_jobs(&mut expected, &[full], std::slice::from_ref(job),
                RasterOutput::CpuPixels { cleared: false, dirty: None }, false)?);
        }
        let mut actual = Canvas::new(8, 2)?;
        let (rendered, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
            raster.draw_jobs(&mut actual, &[full], &jobs, RasterOutput::CpuPixels { cleared: true, dirty: None }, false));
        assert!(rendered?);
        assert_eq!(actual.try_pixels()?, expected.try_pixels()?);
        let rows = details.rows(0, 0, 0);
        assert!(rows.contains("list_compute_passes=2 list_seed_bytes_avoided=64"), "{rows}");
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn packed_list_dirty_readback_matches_full_cpu_reference() -> Result<()> {
        let mut raster = Raster::new()?;
        let full = RasterRect { origin: [0; 2], size: [16, 8] };
        let background = RgbaFrame::from_rgba8(16, 8, (0..16 * 8).flat_map(|pixel| {
            [pixel as u8, (pixel * 3) as u8, (pixel * 7) as u8, 191]
        }).collect())?;
        let previous = raster.next_list_revision()?;
        let mut actual = Canvas::new(16, 8)?;
        assert!(raster.draw_jobs(&mut actual, &[full], &[RasterJob {
            rect: full, source: Some(&background), atlas: None,
            operation: Draw::Copy { source_origin: [0; 2] },
        }], RasterOutput::CpuPixels { cleared: true, dirty: None }, false)?);

        let areas = [Rect::new(2, 2, 2, 2), Rect::new(10, 4, 2, 2)];
        let source = RgbaFrame::from_rgba8(2, 2, vec![
            19, 81, 173, 97, 201, 43, 91, 156,
            47, 229, 63, 128, 131, 27, 215, 211,
        ])?;
        let jobs = areas.map(|area| RasterJob {
            rect: RasterRect { origin: [area.x as u32, area.y as u32], size: [area.width, area.height] },
            source: Some(&source), atlas: None,
            operation: Draw::ListSpan { source_origin: [0; 2], width: 2, left_halo: false, opacity: 173 },
        });
        let mut expected = actual.clone();
        for area in areas {
            for y in area.y..area.y + area.height as i32 {
                for x in area.x..area.x + area.width as i32 {
                    let source_at = ((y - area.y) * 2 + (x - area.x)) as usize * 4;
                    let mut pixel = [0; 4];
                    crate::list_native::blend_list_pixel(
                        &mut pixel, source.pixels()[source_at..source_at + 4].try_into().unwrap(), 173,
                    );
                    expected.set_pixel(x, y, cs2_renderer::Color::rgba(pixel[0], pixel[1], pixel[2], pixel[3]))?;
                }
            }
        }
        let mut patched = actual.clone();
        RASTER.with_borrow_mut(|slot| *slot = Some(raster));
        let completed = draw_list_group_local(&mut patched, &areas, &jobs, previous);
        raster = RASTER.with_borrow_mut(Option::take).unwrap();
        let revision = completed?.context("dirty readback did not use the local path")?;
        assert_ne!(revision, previous);
        assert_eq!(patched.try_pixels()?, expected.try_pixels()?);
        assert_eq!(actual.try_pixels()?, background.pixels());
        drop(raster);
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn packed_draw_seeds_from_native_without_a_separate_bridge_submission() -> Result<()> {
        let _format = PackedSceneScope::begin(false);
        let _deferred = DeferredSceneReadback::begin();
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let full = RasterRect { origin: [0; 2], size: [8, 8] };
        let patch = RasterRect { origin: [2, 3], size: [2, 2] };
        let background = [15, 41, 229, 200].repeat(64);
        let native_source = RgbaFrame::from_rgba8(2, 2, [211, 28, 73, 218].repeat(4))?;
        let foreground = RgbaFrame::from_rgba8(2, 2, [52, 190, 33, 166].repeat(4))?;
        let seed = RasterJob {
            rect: patch, source: Some(&native_source), atlas: None,
            operation: Draw::Copy { source_origin: [0; 2] },
        };
        let overlay = RasterJob {
            rect: patch, source: Some(&foreground), atlas: None,
            operation: Draw::PlaneSpan { source_origin: [0; 2], opacity: 173, blend: BlendMode::SourceOver },
        };
        let mut expected_prior = Canvas::from_rgba8(8, 8, background.clone())?;
        assert!(raster.draw_jobs(&mut expected_prior, &[full], &[seed], RasterOutput::CpuPixels { cleared: false, dirty: None }, false)?);
        let mut expected = expected_prior.clone();
        assert!(raster.draw_jobs(&mut expected, &[full], &[overlay], RasterOutput::CpuPixels { cleared: false, dirty: None }, false)?);
        for cached in [false, true] {
            let mut canvas = Canvas::from_rgba8(8, 8, background.clone())?;
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut canvas, &[full], &[seed], RasterOutput::Canvas, false));
            assert!(drawn?);
            let rows = details.rows(0, 0, 0);
            assert!(rows.contains("encoders=1 submits=0"), "{rows}");
            let prior_canvas = canvas.clone();
            let prior = device_frame(&prior_canvas).context("missing native predecessor")?;
            assert!(prior.native.is_some());
            if cached { prior.packed_buffer()?; }
            assert_eq!(prior.packed.peek().is_some(), cached);
            let _packed = PackedSceneScope::begin(true);
            let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
                raster.draw_jobs(&mut canvas, &[full], &[overlay], RasterOutput::Canvas, false));
            assert!(drawn?);
            let rows = details.rows(0, 0, 0);
            assert!(rows.contains("encoders=1 submits=1"), "{rows}");
            assert_eq!(prior.packed.peek().is_some(), cached);
            assert_eq!(canvas.try_pixels()?, expected.try_pixels()?);
            assert_eq!(prior_canvas.try_pixels()?, expected_prior.try_pixels()?);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn direct_draw_keeps_verified_pixels_across_layers() -> Result<()> {
        let mut raster = Raster::new()?;
        let mut packed = Canvas::new(1280, 720)?;
        let mut direct = packed.clone();
        let rect = RasterRect { origin: [0; 2], size: [1280, 720] };
        let source = RgbaFrame::from_rgba8(1280, 720, [26, 91, 153, 211].repeat(1280 * 720))?;
        let mut previous = None;
        for alpha in [179, 223] {
            let jobs = [RasterJob { rect, source: Some(&source), atlas: None,
                operation: Draw::DiffuseFrame { alpha } }];
            raster.test_direct_output = false;
            assert!(raster.draw_jobs(&mut packed, &[rect], &jobs, RasterOutput::CpuPixels { cleared: false, dirty: None }, false)?);
            raster.test_direct_output = true;
            assert!(raster.draw_jobs(&mut direct, &[rect], &jobs, RasterOutput::Canvas, false)?);
            assert_eq!(packed.pixels(), direct.pixels());
            let frame = device_frame(&direct).context("missing direct output")?;
            assert_ne!(previous, Some(frame.revision));
            previous = Some(frame.revision);
            let mut pixels = vec![0; 1280 * 720 * 4];
            assert!(frame.read_rgba(&mut pixels));
            assert_eq!(pixels, direct.pixels());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a DX12 adapter"]
    fn small_device_plane_matches_cpu_for_every_blend_mode() -> Result<()> {
        let mut raster = Raster::new()?;
        raster.test_direct_output = true;
        let background: Vec<u8> = (0..64 * 64).flat_map(|index| {
            let value = index as u8;
            [value, value.wrapping_add(29), value.wrapping_add(61), match index % 4 { 0 => 0, 1 => 255, _ => 191 }]
        }).collect();
        let source_rgba: Vec<u8> = (0..16 * 16).flat_map(|index| {
            let value = index as u8;
            [value.wrapping_add(17), value.wrapping_add(43), value, [0, 1, 128, 255][index % 4]]
        }).collect();
        let background_frame = RgbaFrame::from_rgba8(64, 64, background.clone())?;
        let source = RgbaFrame::from_rgba8(16, 16, source_rgba)?;
        let full = RasterRect { origin: [0; 2], size: [64, 64] };
        RASTER.with_borrow_mut(|slot| *slot = Some(raster));
        for blend in [
            BlendMode::SourceOver, BlendMode::AddSource, BlendMode::AddDestination,
            BlendMode::Multiply, BlendMode::InvertDestination, BlendMode::AddMultiply,
            BlendMode::ListAlphaFromRed, BlendMode::ListAlphaFromGreen,
            BlendMode::ListAlphaFromBlue, BlendMode::ListAlphaFromAlpha,
        ] {
            let mut expected = Canvas::from_rgba8(64, 64, background.clone())?;
            let mut actual = expected.clone();
            let seed = [RasterJob { rect: full, source: Some(&background_frame), atlas: None,
                operation: Draw::Copy { source_origin: [0; 2] } }];
            assert!(RASTER.with_borrow_mut(|slot| slot.as_mut().unwrap()
                .draw_jobs(&mut actual, &[full], &seed, RasterOutput::Canvas, false))?);
            let rect = RasterRect { origin: [3, 5], size: [16, 16] };
            assert!(draw_job(&mut actual, RasterJob { rect, source: Some(&source), atlas: None,
                operation: Draw::PlaneSpan { source_origin: [0; 2], opacity: 173, blend } }));
            // The reference applies the same opacity before the integer blend.
            expected = Canvas::from_rgba8(64, 64, background.clone())?;
            let modulated: Vec<u8> = source.pixels().chunks_exact(4).flat_map(|pixel| {
                [pixel[0], pixel[1], pixel[2], ((u32::from(pixel[3]) * 173) / 255) as u8]
            }).collect();
            expected.blend_rgba_rows(Rect::new(3, 5, 16, 16), &modulated, 16 * 4, blend)?;
            assert_eq!(actual.pixels(), expected.pixels(), "{blend:?}");
        }
        RASTER.with_borrow_mut(Option::take);
        Ok(())
    }
}
