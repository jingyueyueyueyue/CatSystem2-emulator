//! Ordinary 681/682 and the decoded-image manager shared with ordinary 111.
//! Cache records own independent pixels; neither task wrappers nor their
//! shared-pixel aliases can mutate a cached decode.
use std::collections::{BTreeMap, VecDeque};
use std::cell::RefCell;
use std::sync::Arc;

use cs2_formats::{ConfigXml, HgFile, HgFrame};
use cs2_renderer::{AnimationFrameSelection, FrameMetadata, HgFrameAttributes, HgFrameDecoder, HgInspection, RendererError, RgbaFrame};
use cs2_runtime::{ResourceCandidate, RuntimeError};
use cs2_script::{NativeReturn, Result, Vm};

use super::{LoggingHost, cp932_to_utf8, expand_kcs_format, native_state_error, native_state_error_owned, read_u32, trim_nul};
use super::perf_detail::{ImageSourceStage, ImageSourceStep, SlowTask};

const MAX_FILE: usize = 64 * 1024 * 1024;
const MAX_PIXELS: usize = 128 * 1024 * 1024;
const MAX_CACHE: usize = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 1_000_000;

/// Native resource cache is independent from the current pixel surface.
#[derive(Debug, Clone, Copy, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(crate) struct ResourceGeometry {
    pub size: [u32; 2], pub canvas: [u32; 2], pub offset: [i32; 2], pub base: [i32; 2],
}
impl ResourceGeometry {
    pub(crate) fn from_frame(frame: &RgbaFrame) -> Self {
        let m = frame.metadata();
        let canvas = native_canvas_dimensions(frame);
        Self { size: if frame.is_empty() { [0; 2] } else { [frame.width(), frame.height()] },
            canvas: if canvas.contains(&0) { [0; 2] } else { canvas },
            offset: if frame.is_empty() { [0; 2] } else { m.offset }, base: m.base }
    }
}

/// Native 5e4770 resolves each zero axis independently. Keep this separate
/// from raw frame metadata: resize uses the stored axes, not this getter.
pub(crate) fn native_canvas_dimensions(frame: &RgbaFrame) -> [u32; 2] {
    let raw = frame.metadata().canvas_size;
    [if raw[0] == 0 { frame.width() } else { raw[0] },
        if raw[1] == 0 { frame.height() } else { raw[1] }]
}

#[path = "image_resource_transform.rs"]
mod transforms;
#[path = "image_resource_state.rs"]
mod state;
#[path = "image_resource_surface.rs"]
mod resource_surface;
#[path = "image_island_patch.rs"]
mod island_patch;
#[path = "image_material_async.rs"]
mod material_async;
pub(super) use material_async::PendingSnapshot as PendingImageSnapshot;
pub(super) use material_async::ImageRecordDestination;
#[path = "image_gallery_load.rs"]
mod gallery_load;
pub(crate) use gallery_load::GalleryImageLoad;
#[path = "image_animation_frames.rs"]
mod animation_frames;
#[path = "image_cache_recency.rs"]
mod recency;
#[path = "image_cache_key.rs"]
mod cache_key;
use recency::ImageCacheRecency;
pub(super) use state::{ImageCacheSnapshot, PreparedImageCache, PreparedResourceLayers, capture_frame,
    restore_frame, restore_owned_frame, restore_list_frame};

pub(super) struct PreparedImageLoads(material_async::Loads);

#[cfg(target_os = "android")]
pub(super) fn set_material_pool_budget(bytes: usize) {
    material_async::set_pool_budget(bytes);
}

pub(super) struct ImageManager {
    /// Interactive host policy, deliberately absent from saved image state.
    /// Offline/default players retain deterministic synchronous natives.
    async_enabled: bool,
    image_loads: material_async::Loads,
    prepared_material: Option<material_async::Ready>,
    initialized: bool,
    enabled: bool,
    capacity: usize,
    /// Constructor initializes +0x108 to one. Native 682 stores all bits.
    force_cache: u32,
    resident_byte_budget: bool,
    host_cache_limit: Option<usize>,
    fast_forward: bool,
    bytes: usize,
    rgba_bytes: usize,
    frames: BTreeMap<String, (usize, RgbaFrame)>,
    /// Most-recent order. A normal non-caching hit does not refresh it.
    recency: ImageCacheRecency,
    animation_aliases: cs2_formats::animation_alias::AnimationAliases,
    aliases_initialized: bool,
    /// Native resource layers own their frame tables and ANM interpreters.
    /// Cache eviction and releasing a task/list reference cannot detach them.
    resource_layers: BTreeMap<u32, ResourceLayers>,
    /// Derived from read-only game/DLL/pack identities, not decoded pixels or
    /// saved execution state. Restored cache/layer frames already contain the
    /// committed replacement; they must not run this decoder hook again.
    island_patch_enabled: Option<bool>,
    encoded_batch: RefCell<Option<EncodedImageBatch>>,
}

#[derive(Default)]
struct EncodedImageBatch {
    bytes: usize,
    assets: Vec<(ResourceCandidate, Arc<Vec<u8>>)>,
}

impl Default for ImageManager {
    fn default() -> Self {
        Self {
            async_enabled: false,
            image_loads: Default::default(), prepared_material: None,
            initialized: false, enabled: false, capacity: 0, force_cache: 1,
            resident_byte_budget: false, fast_forward: false,
            host_cache_limit: None,
            bytes: 0, rgba_bytes: 0, frames: BTreeMap::new(), recency: ImageCacheRecency::default(),
            animation_aliases: Default::default(), aliases_initialized: false,
            resource_layers: BTreeMap::new(),
            island_patch_enabled: None,
            encoded_batch: Default::default(),
        }
    }
}

impl super::HeadlessPlayer {
    /// Prepare image natives off-thread and resume the same logical frame.
    /// Offline players keep the synchronous native contract unless opted in.
    pub fn enable_host_async_images(&mut self) {
        self.data_services.image_manager.async_enabled = true;
        self.data_services.ordinary.enable_async_preloads();
    }
}

impl ImageManager {
    pub(super) fn enable_resident_byte_budget(&mut self) {
        self.resident_byte_budget = true;
        self.trim_resident(0);
    }

    pub(super) fn set_host_cache_limit(&mut self, bytes: usize) {
        self.host_cache_limit = Some(bytes);
        self.enable_resident_byte_budget();
    }

    fn resident_capacity(&self) -> usize {
        self.capacity.min(self.host_cache_limit.unwrap_or(MAX_CACHE))
    }

    pub(super) fn set_fast_forward(&mut self, active: bool) {
        self.fast_forward = active;
    }

    fn evict_oldest(&mut self) -> bool {
        let Some(oldest) = self.recency.pop_oldest() else { return false; };
        let (bytes, frame) = self.frames.remove(&oldest).expect("image cache recency entry");
        self.bytes -= bytes;
        self.rgba_bytes -= frame.pixels().len();
        true
    }

    fn trim_resident(&mut self, incoming: usize) {
        let capacity = self.resident_capacity();
        while self.rgba_bytes.saturating_add(incoming) > capacity {
            if !self.evict_oldest() { break; }
        }
    }

    pub(super) fn pending_image_owners(&self) -> impl Iterator<Item = u32> + '_ { self.image_loads.owners() }
    pub(crate) fn pending_image_snapshots(&self, programs: &BTreeMap<u32, &Vm>, ordinary: &crate::ordinary_native::OrdinaryNativeServices)
        -> anyhow::Result<BTreeMap<u32, PendingImageSnapshot>>
    {
        self.image_loads.snapshots(programs, ordinary)
    }

    pub(crate) fn prepare_pending_image_restore(&self, saved: BTreeMap<u32, PendingImageSnapshot>,
        program_matches: impl Fn(u32, u32, usize) -> bool, data: &crate::cst_state::PreparedScriptDataObjects,
        save_root: &std::path::Path,
    ) -> anyhow::Result<PreparedImageLoads> {
        material_async::Loads::prepare_snapshots(saved, program_matches, |handle| data.shared_raw_image(handle),
            save_root, self.aliases_initialized.then(|| self.animation_aliases.clone()), self.initialized,
            &self.frames.keys().cloned().collect()).map(PreparedImageLoads)
    }

    pub(crate) fn install_pending_image_restore(&mut self, prepared: PreparedImageLoads) {
        self.image_loads = prepared.0;
    }

    pub(super) fn cancel_image_load(&mut self, owner: u32) { self.image_loads.cancel(owner); }
    /// 69aa68..69aa77 uses the same wrapper as both a sole static source and
    /// the current image. Current-only writes must reach that retained source
    /// too; a composite's separate list output must never overwrite its layers.
    pub(super) fn synchronize_single_static_source(&mut self, handle: u32, image: &RgbaFrame) {
        if let Some(layers) = self.resource_layers.get_mut(&handle)
            && let [layer] = layers.layers.as_mut_slice()
            && layer.animation.timeline().is_none() {
            layer.frames.insert(layer.selected, image.clone());
        }
    }

    pub(super) fn release_resource_layers(&mut self, handle: u32) {
        self.resource_layers.remove(&handle);
    }

    pub(super) fn resource_has_animation(&self, handle: u32) -> bool {
        self.resource_layers.get(&handle).is_some_and(|layers|
            layers.layers.iter().any(|layer| layer.animation.timeline().is_some()))
    }
    fn key(name: &str, id: u32) -> String {
        // PE uppercases a UTF-16 path before appending signed decimal :ID.
        // CP932 fullwidth/locale case folding remains a documented boundary.
        cache_key::with_key(name, id, str::to_owned)
    }

    fn get(&self, name: &str, id: u32) -> Option<RgbaFrame> {
        cache_key::lookup(&self.frames, name, id).map(|(_, frame)| cache_copy(frame))
    }

    fn shared_frame(&self, name: &str, id: u32) -> Option<RgbaFrame> {
        cache_key::lookup(&self.frames, name, id).map(|(_, frame)| frame.clone())
    }

    /// The layer planner uses the borrowed-cache lookup, which never
    /// refreshes recency. Its pixel getters supply fallback canvas dimensions.
    fn geometry(&self, name: &str, id: u32) -> Option<[u32; 9]> {
        cache_key::lookup(&self.frames, name, id).map(|(_, frame)| {
            let meta = frame.metadata();
            let canvas = native_canvas_dimensions(frame);
            [
                meta.offset[0] as u32, meta.offset[1] as u32, frame.width(), frame.height(),
                canvas[0], canvas[1],
                u32::from(meta.bit_depth) / 8, meta.base[0] as u32, meta.base[1] as u32,
            ]
        })
    }

    fn remember(&mut self, name: &str, id: u32, frame: &RgbaFrame) -> Result<()> {
        if !self.enabled { return Ok(()); }
        let key = Self::key(name, id);
        if self.frames.contains_key(&key) {
            self.recency.touch(&key);
            return Ok(());
        }
        let cost = cache_cost(frame)?;
        if self.resident_byte_budget {
            let rgba = frame.pixels().len();
            let capacity = self.resident_capacity();
            if rgba > capacity || cost > MAX_CACHE { return Ok(()); }
            // Keep the pre-skip working set. Explicit cache requests may
            // still populate unused space without evicting a resident image.
            if self.fast_forward && self.rgba_bytes.saturating_add(rgba) > capacity {
                return Ok(());
            }
            self.trim_resident(rgba);
        } else {
            // The original manager allows a sole entry larger than its native budget.
            while self.bytes.checked_add(cost).is_none_or(|sum| sum >= self.capacity) {
                if !self.evict_oldest() { break; }
            }
        }
        let total = self.bytes.checked_add(cost).filter(|&bytes| bytes <= MAX_CACHE)
            .ok_or_else(|| native_state_error("decoded image cache exceeds 256 MiB"))?;
        if self.frames.len() >= MAX_ENTRIES {
            return Err(native_state_error("decoded image cache exceeds one million entries"));
        }
        let rgba_total = self.rgba_bytes.checked_add(frame.pixels().len())
            .filter(|&bytes| bytes <= MAX_CACHE)
            .ok_or_else(|| native_state_error("decoded image cache RGBA storage exceeds 256 MiB"))?;
        self.frames.insert(key.clone(), (cost, cache_copy(frame)));
        self.recency.touch(&key);
        self.bytes = total;
        self.rgba_bytes = rgba_total;
        Ok(())
    }
}

impl LoggingHost<'_> {
    pub(super) fn async_image_records(&self) -> bool {
        self.data_services.image_manager.async_enabled
    }

    pub(super) fn queue_image_records(&mut self, name: String, destination: ImageRecordDestination) -> Result<NativeReturn> {
        let owner = self.execution.current_task_id;
        let manager = &self.data_services.image_manager;
        let aliases = manager.aliases_initialized.then(|| manager.animation_aliases.clone());
        let cached = manager.frames.keys().cloned().collect();
        let warm = self.data_services.ordinary.image_predecode_snapshot();
        let ahead = self.data_services.ordinary.image_ahead_snapshot();
        self.data_services.image_manager.image_loads.begin_records(owner, name, destination, aliases, cached, warm, ahead)?;
        self.take_image_material(owner)?;
        Ok(NativeReturn::Retry)
    }

    pub(super) fn resume_image_records(&mut self, vm: &mut Vm) -> Result<Option<NativeReturn>> {
        let owner = self.execution.current_task_id;
        if !self.data_services.image_manager.image_loads.saved(owner, material_async::Operation::Records) {
            return Ok(None);
        }
        let Some(mut ready) = self.take_image_material(owner)? else { return Ok(Some(NativeReturn::Retry)); };
        let ((name, _), destination) = ready.name.take().zip(ready.records.take())
            .ok_or_else(|| native_state_error("native 703 image preparation lost its destination"))?;
        ready.prefer_live_preloads(|name| self.data_services.ordinary.explicit_preload(name).is_some());
        self.data_services.image_manager.prepared_material = Some(ready);
        let result = self.commit_image_records(&name, destination, vm);
        self.data_services.image_manager.prepared_material = None;
        result.map(Some)
    }

    pub(super) fn with_encoded_image_batch<T>(&mut self, operation: impl FnOnce(&mut Self) -> T) -> T {
        let batch = self.data_services.image_manager.encoded_batch.get_mut();
        if batch.is_some() {
            return operation(self);
        }
        *batch = Some(EncodedImageBatch::default());
        let result = operation(self);
        *self.data_services.image_manager.encoded_batch.get_mut() = None;
        result
    }

    pub(super) fn read_encoded_image_candidate(
        &self, candidate: &ResourceCandidate,
    ) -> cs2_runtime::RuntimeResult<Arc<Vec<u8>>> {
        self.read_encoded_image_with(candidate, || self.resources.read_candidate(candidate).map(Some))?
            .ok_or_else(|| RuntimeError::Archive("image resource exceeds 64 MiB".into()))
    }

    fn read_encoded_image_with(
        &self, candidate: &ResourceCandidate,
        read: impl FnOnce() -> cs2_runtime::RuntimeResult<Option<Vec<u8>>>,
    ) -> cs2_runtime::RuntimeResult<Option<Arc<Vec<u8>>>> {
        let mut batch = self.data_services.image_manager.encoded_batch.borrow_mut();
        if let Some(batch) = batch.as_ref()
            && let Some((_, bytes)) = batch.assets.iter().find(|(source, _)| source == candidate)
        {
            return Ok(Some(bytes.clone()));
        }
        let Some(bytes) = read()?.map(Arc::new) else { return Ok(None); };
        if let Some(batch) = batch.as_mut()
            && batch.assets.len() < 256
            && batch.bytes + bytes.len() <= 24 * 1024 * 1024
        {
            batch.bytes += bytes.len();
            batch.assets.push((candidate.clone(), bytes.clone()));
        }
        Ok(Some(bytes))
    }

    /// Ordinary710 shares the category, HG decoder and layer compositor with
    /// the image manager, rather than the legacy direct CST filename guesses.
    pub(super) fn load_image_resource_native710(&mut self, args: &[u8], vm: &Vm) -> Result<NativeReturn> {
        let entered = std::time::Instant::now();
        let owner = self.execution.current_task_id;
        let operation = material_async::Operation::Resource;
        if self.data_services.image_manager.image_loads.saved(owner, operation) {
            return self.poll_image_material(operation);
        }
        if args.len() != 4 {
            return Err(native_state_error("native 710 requires exactly one filename address"));
        }
        let address = read_u32(args, 0)?;
        match vm.read(address, 1) {
            Err(cs2_script::ScriptError::MemoryOutOfBounds { .. }) => return Ok(NativeReturn::Value(0)),
            other => { other?; }
        }
        let expanded = expand_kcs_format(vm, &vm.read_string(address)?, 0)?;
        let raw = trim_nul(&expanded);
        if raw.is_empty() { return Ok(NativeReturn::Value(0)); }
        let decoded = super::sound_native::decode_name(self.execution.text_encoding, raw)?;
        // The original Unicode-mode wrapper converts to its CP932 scratch
        // buffer before category completion. Reject replacement characters.
        let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(&decoded);
        if invalid || encoded.len() >= 260 {
            return Err(native_state_error("native 710 name exceeds its CP932 buffer or is unencodable"));
        }
        if !self.data_services.image_manager.async_enabled {
            let names = self.resources.category_names(b"image", &decoded)
                .map_err(|_| native_state_error("native 710 image category resolution failed"))?;
            let Some(name) = names.first() else { return Ok(NativeReturn::Value(0)); };
            let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(name);
            if invalid { return Err(native_state_error("native 710 completed name is not CP932")); }
            let (name, id) = super::image_pixels::image_reference(&encoded)?;
            let name = super::sound_native::decode_name(super::ScriptTextEncoding::Cp932, &name)?;
            return self.commit_image_resource710(&name, id);
        }
        self.queue_image_material(operation, decoded)?;
        super::perf_detail::visual_note("image_material", format!("event=queued owner={owner} enqueue_us={}", entered.elapsed().as_micros()));
        Ok(NativeReturn::Retry)
    }

    fn queue_image_material(&mut self, operation: material_async::Operation, name: String) -> Result<()> {
        let owner = self.execution.current_task_id;
        let warm = self.data_services.ordinary.image_predecode_snapshot();
        let ahead = self.data_services.ordinary.image_ahead_snapshot();
        let manager = &mut self.data_services.image_manager;
        let aliases = manager.aliases_initialized.then(|| manager.animation_aliases.clone());
        let cached = manager.frames.keys().cloned().collect();
        manager.image_loads.begin(owner, operation, name, self.storage.save_root.to_owned(), aliases, manager.initialized, cached, warm, ahead)?;
        // Even a very fast worker cannot complete in the initial invocation.
        // Retain the KCS native PC and evaluated filename before any I/O.
        self.take_image_material(owner)?;
        Ok(())
    }

    fn take_image_material(&mut self, owner: u32) -> Result<Option<material_async::Ready>> {
        let resources = self.resources.shared_snapshot(&mut self.data_services.material_resources);
        self.data_services.image_manager.image_loads.poll(owner, resources)
    }

    fn poll_image_material(&mut self, operation: material_async::Operation) -> Result<NativeReturn> {
        let started = std::time::Instant::now();
        let owner = self.execution.current_task_id;
        let Some(mut ready) = self.take_image_material(owner)? else { return Ok(NativeReturn::Retry); };
        if let Some(raw) = ready.raw.take() {
            let frame = self.patch_decoded_image_frame(&raw.bytes, raw.id, raw.decoded?)?;
            return self.commit_raw_image_wrapper364(frame);
        }
        if let Some(list) = ready.list.take() {
            ready.prefer_live_preloads(|name| self.data_services.ordinary.explicit_preload(name).is_some());
            self.data_services.image_manager.prepared_material = Some(ready);
            let result = self.commit_image_list111(list);
            self.data_services.image_manager.prepared_material = None;
            return result;
        }
        let Some((name, id)) = ready.name.take() else { return Ok(NativeReturn::Value(0)); };
        if matches!(operation, material_async::Operation::Wrapper | material_async::Operation::Preload) {
            ready.prefer_live_preloads(|name| self.data_services.ordinary.explicit_preload(name).is_some());
        }
        let manager = &mut self.data_services.image_manager;
        if !manager.aliases_initialized && let Some(aliases) = ready.aliases.take() {
            manager.animation_aliases = aliases; manager.aliases_initialized = true;
        }
        if !manager.initialized && let Some((enabled, capacity)) = ready.configuration {
            manager.enabled = enabled; manager.capacity = capacity; manager.initialized = true;
        }
        let detail = format!("owner={owner} resource={name:?} read_us={} decode_us={} background_us={} source_bytes={} decoded_bytes={} prewarm_hits={}",
            ready.read_us, ready.decode_us, ready.wall_us, ready.source_bytes, ready.decoded_bytes, ready.warm_hits);
        manager.prepared_material = Some(ready);
        let result = match operation {
            material_async::Operation::Resource => self.commit_image_resource710(&name, id),
            material_async::Operation::Wrapper | material_async::Operation::Preload => self.commit_static_image_plan(operation, &name),
            material_async::Operation::Raw => Err(native_state_error("raw image material is missing its decoded frame")),
            material_async::Operation::List => Err(native_state_error("image list material is missing its prepared list")),
            material_async::Operation::Records => Err(native_state_error("image record material requires its VM destination")),
        };
        self.data_services.image_manager.prepared_material = None;
        let detail = format!("{detail} commit_us={}", started.elapsed().as_micros());
        super::perf_detail::visual_note("image_material", format!("event=completed {detail}"));
        self.observation.events.push(super::LogicEvent { frame: self.observation.frame, kind: "image-material".into(),
            detail });
        result
    }

    pub(super) fn image_wrapper_list111(&mut self, args: &[u8], vm: &Vm) -> Result<NativeReturn> {
        let owner = self.execution.current_task_id;
        let operation = material_async::Operation::List;
        if self.data_services.image_manager.image_loads.saved(owner, operation) {
            return self.poll_image_material(operation);
        }
        let names = expand_kcs_format(vm, &vm.read_string(read_u32(args, 0)?)?, 0)?;
        // ASCII space is the native's only list separator.
        let tokens = trim_nul(&names).split(|&byte| byte == b' ').filter(|token| !token.is_empty());
        if !self.data_services.image_manager.async_enabled
            || tokens.clone().take(material_async::MAX_LIST_PREPARATION + 1).count() > material_async::MAX_LIST_PREPARATION
        {
            let mut image = None;
            for token in tokens {
                if let Some((name, id)) = self.resolve_image_list_item(token).map_err(material_async::ListFailure::error)? {
                    self.add_image_list_item(&mut image, &name, id)?;
                }
            }
            return self.finish_image_list111(image);
        }
        let mut list = material_async::ImageList { names: Vec::new(), failure: None };
        for token in tokens {
            match self.resolve_image_list_item(token) {
                Ok(Some(item)) => list.names.push(item),
                Ok(None) => {}
                Err(error) => { list.failure = Some(error); break; }
            }
        }
        let manager = &self.data_services.image_manager;
        if list.names.iter().all(|(name, id)| manager.geometry(name, *id).is_some()) {
            return self.commit_image_list111(list);
        }
        let warm = self.data_services.ordinary.image_predecode_snapshot();
        let ahead = self.data_services.ordinary.image_ahead_snapshot();
        let cached = manager.frames.keys().cloned().collect();
        self.data_services.image_manager.image_loads.begin_list(owner, list, cached, warm, ahead)?;
        self.take_image_material(owner)?;
        Ok(NativeReturn::Retry)
    }

    fn resolve_image_list_item(&self, token: &[u8]) -> std::result::Result<Option<(String, u32)>, material_async::ListFailure> {
        let (name, id) = super::image_pixels::image_reference(token).map_err(|_| material_async::ListFailure::NameLength)?;
        let name = self.execution.text_encoding.decode(&name);
        let names = self.resources.category_names(b"image", &name).map_err(|_| material_async::ListFailure::Category)?;
        Ok(names.iter().find(|name| self.resources.find(name).is_some()).or_else(|| names.first())
            .map(|name| (name.clone(), id)))
    }

    fn add_image_list_item(&mut self, image: &mut Option<RgbaFrame>, name: &str, id: u32) -> Result<()> {
        let Some(next) = self.load_managed_image(name, id, false)? else { return Ok(()); };
        *image = Some(match image.as_ref() {
            Some(target) => super::image_pixels::composite_colors(target, &next)?,
            None => next,
        });
        Ok(())
    }

    fn commit_image_list111(&mut self, list: material_async::ImageList) -> Result<NativeReturn> {
        let mut image = None;
        for (name, id) in list.names { self.add_image_list_item(&mut image, &name, id)?; }
        if let Some(error) = list.failure { return Err(error.error()); }
        self.finish_image_list111(image)
    }

    fn finish_image_list111(&mut self, image: Option<RgbaFrame>) -> Result<NativeReturn> {
        let Some(image) = image else { return Ok(NativeReturn::Value(0)); };
        // The cache keeps its source storage depth until the wrapper copies it.
        let mut metadata = image.metadata();
        metadata.bit_depth = 32;
        Ok(NativeReturn::Value(self.register_image_wrapper(image.with_raw_metadata(metadata), true)?))
    }

    pub(super) fn raw_image_wrapper364(&mut self, args: &[u8]) -> Result<NativeReturn> {
        let owner = self.execution.current_task_id;
        let operation = material_async::Operation::Raw;
        if self.data_services.image_manager.image_loads.saved(owner, operation) {
            return self.poll_image_material(operation);
        }
        let handle = read_u32(args, 0)?;
        if handle == 0 { return Ok(NativeReturn::Value(0)); }
        let id = read_u32(args, 4)?;
        let bytes = self.data_services.ordinary.shared_raw_image(handle)?;
        if self.data_services.image_manager.async_enabled {
            let warm = self.data_services.ordinary.image_predecode_snapshot();
            self.data_services.image_manager.image_loads.begin_raw(owner, handle, bytes, id, warm)?;
            self.take_image_material(owner)?;
            return Ok(NativeReturn::Retry);
        }
        let frame = self.decode_managed_image_frame(&bytes, id)?;
        self.commit_raw_image_wrapper364(frame)
    }

    fn commit_raw_image_wrapper364(&mut self, frame: Option<RgbaFrame>) -> Result<NativeReturn> {
        let Some(mut frame) = frame else { return Ok(NativeReturn::Value(0)); };
        // 0x59794d..0x597962 converts BGR24 to BGRA32 with opaque alpha.
        if frame.metadata().bit_depth == 24 {
            let mut metadata = frame.metadata();
            metadata.bit_depth = 32;
            frame = frame.with_raw_metadata(metadata);
        }
        Ok(NativeReturn::Value(self.register_image_wrapper(frame, true)?))
    }

    fn commit_image_resource710(&mut self, name: &str, id: u32) -> Result<NativeReturn> {
        let (image, mut layers) = self.load_resource_layers710(name, id)?;
        if let Some(layers) = &mut layers && layers.surface.is_some() {
            self.ensure_canvas_state()
                .map_err(|_| native_state_error("resource list tile configuration failed"))?;
            layers.surface = resource_surface::create(&layers.layers, &layers.geometry,
                self.data_services.canvas_native.tile_size())?;
        }
        let Some(image) = image else {
            return Ok(NativeReturn::Value(0));
        };
        // A single-file resource keeps its file Alpha classification; a
        // composite scans the actual result, whose file Alpha flag is zero.
        let uses_alpha = if layers.as_ref().is_some_and(|state|
            state.layers.iter().any(|layer| layer.animation.timeline().is_some()))
            || image_plan_components(name).0.len() > 1 {
            image.has_alpha()
        } else { image.metadata().alpha_flag != 0 };
        let attributes = image.hg_attributes().iter()
            .map(|(&id, &values)| (u32::from(id), values)).collect();
        let handle = self.allocate_handle();
        self.scene.image_resources.insert(handle, super::DesktopImageResource {
            geometry: ResourceGeometry::from_frame(&image),
            image, owner: Some(self.execution.current_task_id), references: 1,
            has_source_layer: true, updated: true, uses_alpha, auxiliary: 0, attributes,
        });
        if let Some(layers) = layers {
            self.data_services.image_manager.resource_layers.insert(handle, layers);
        }
        Ok(NativeReturn::Value(handle))
    }

    fn load_resource_layers710(&mut self, name: &str, requested: u32)
        -> Result<(Option<RgbaFrame>, Option<ResourceLayers>)> {
        let (parts, extension) = image_plan_components(name);
        if parts.len() <= 1 {
            let Some(anm) = self.resolve_image_animation_resource(name)? else {
                let image = self.load_managed_image(name, requested, false)?;
                let layers = image.as_ref().map(|frame| ResourceLayer::new(
                    BTreeMap::from([(requested, frame.clone())]), Default::default()))
                    .transpose()?.map(|layer| ResourceLayers::new(vec![layer])).transpose()?;
                return Ok((image, layers));
            };
            let Some(layer) = self.load_resource_animation_layer(name, &anm)? else {
                return Ok((None, None));
            };
            let layers = ResourceLayers::new(vec![layer])?;
            return Ok((layers.compose()?, Some(layers)));
        }
        if parts.len() > 65 {
            return Err(native_state_error("native 710 exceeds 64 layer selectors"));
        }
        let selector_text = parts.join(",");
        let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(&selector_text);
        if invalid || encoded.len() >= 256 {
            return Err(native_state_error("native 710 selector table exceeds its CP932 buffer"));
        }
        // 69b7c9..69bf5b flushes each static run at an ANM transition and
        // flushes the final run. Keep that intermediate image: flattening
        // every static selector separately changes integer Alpha rounding.
        let mut layers = Vec::new();
        let mut selectors = vec!["0".to_owned(); parts.len() - 1];
        let mut static_end = None;
        for (index, selector) in parts[1..].iter().enumerate() {
            let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(selector);
            let first = encoded[0];
            if invalid || !first.is_ascii() {
                return Err(native_state_error("native 710 layer selector is not an ASCII first byte"));
            }
            if first == b'0' { continue; }
            let physical = format!("{}_{}{}.{}", parts[0], "0".repeat(index), char::from(first), extension);
            if let Some(anm) = self.resolve_image_animation_resource(&physical)? {
                self.flush_resource_static_layers(parts[0], extension, &mut selectors,
                    static_end.take(), &mut layers)?;
                if let Some(layer) = self.load_resource_animation_layer(&physical, &anm)? {
                    layers.push(layer);
                }
            } else {
                selectors[index] = char::from(first).to_string();
                static_end = Some(index + 1);
            }
        }
        self.flush_resource_static_layers(parts[0], extension, &mut selectors,
            static_end, &mut layers)?;
        if layers.is_empty() { return Ok((None, None)); }
        let layers = ResourceLayers::new(layers)?;
        Ok((layers.compose()?, Some(layers)))
    }

    fn flush_resource_static_layers(&mut self, base: &str, extension: &str,
        selectors: &mut [String], end: Option<usize>, layers: &mut Vec<ResourceLayer>) -> Result<()> {
        if let Some(end) = end {
            let name = format!("{base},{}.{}", selectors[..end].join(","), extension);
            if let Some(frame) = self.load_managed_image_plan(&name, false)? {
                layers.push(ResourceLayer::new(BTreeMap::from([(0, frame)]), Default::default())?);
            }
            selectors.fill("0".to_owned());
        }
        Ok(())
    }

    fn load_resource_animation_layer(&mut self, name: &str, anm_name: &str) -> Result<Option<ResourceLayer>> {
        let Some((path, bytes)) = self.read_shared_image_asset(name, false)? else { return Ok(None); };
        if bytes.starts_with(b"HG-3") && self.data_services.image_manager.async_enabled && !self.managed_hg3_patch_enabled() {
            let prepared = self.data_services.image_manager.prepared_material.as_ref();
            let source = match prepared.and_then(|ready| ready.animated_source(&bytes)) {
                Some(source) => source,
                None => Arc::new(animation_frames::Source::parse(path, Arc::clone(&bytes))?),
            };
            let Some(first) = source.ids().next() else { return Ok(None); };
            let Some(last) = source.ids().next_back() else { return Ok(None); };
            let image = match prepared.and_then(|ready| ready.frame(&bytes, first)) {
                Some(result) => source.retained(result?.ok_or_else(|| native_state_error("native 710 prepared animation frame is missing"))?, first),
                None => source.decode(first)?,
            };
            let animation = self.load_resource_animation(anm_name, last)?;
            return Ok(Some(ResourceLayer { frames: BTreeMap::from([(first, image)]), animation,
                selected: first, lazy: Some(animation_frames::LazyFrames::new(source, first)) }));
        }
        let mut frames = BTreeMap::new();
        if bytes.starts_with(b"HG-3") {
            let file = {
                let _timing = super::measure_host_phase(super::HostPhase::Decode);
                HgFile::parse(&bytes)
                    .map_err(|_| native_state_error("native 710 animated HG directory is malformed"))?
            };
            let mut indices = BTreeMap::new();
            for (index, source) in file.frames.iter().enumerate() {
                // Native lookup uses the first directory entry for a duplicate ID.
                indices.entry(source.id).or_insert(index);
            }
            if indices.is_empty() {
                return Ok(None);
            }
            let decoder = {
                let _timing = super::measure_host_phase(super::HostPhase::Decode);
                HgFrameDecoder::new(&bytes, &file)
                    .map_err(|_| native_state_error("image manager HG frame decode failed"))?
            };
            let mut total = 0usize;
            for (id, index) in indices {
                let frame = {
                    let _timing = super::measure_host_phase(super::HostPhase::Decode);
                    match self.data_services.image_manager.prepared_material.as_ref().and_then(|ready| ready.frame(&bytes, id)) {
                        Some(result) => result?.ok_or_else(|| native_state_error("native 710 prepared animation frame is missing"))?,
                        None => checked_hg_frame(decoder.decode(index))?,
                    }
                };
                let frame = self.apply_managed_hg3_patch(&bytes, id, Some(&file.frames[index]), frame)?;
                total = total.checked_add(frame.pixels().len()).filter(|&n| n <= MAX_CACHE)
                    .ok_or_else(|| native_state_error("native 710 retained frames exceed 256 MiB"))?;
                frames.insert(id, name_image_frame(frame, &path, id));
            }
        } else if let Some(frame) = self.decode_named_image_frame(&bytes, 0, &path)? {
            if frame.pixels().len() > MAX_CACHE {
                return Err(native_state_error("native 710 retained frames exceed 256 MiB"));
            }
            frames.insert(0, frame);
        }
        let Some((&last, _)) = frames.last_key_value() else { return Ok(None); };
        let animation = self.load_resource_animation(anm_name, last)?;
        ResourceLayer::new(frames, animation).map(Some)
    }

    fn load_resource_animation(&self, anm_name: &str, last: u32) -> Result<cs2_script::ImageAnimation> {
        let mut animation = cs2_script::ImageAnimation::default();
        if let Some(bytes) = self.read_managed_image_bytes(anm_name)? {
            // The original keeps its initial frame when companion loading
            // fails. A malformed nonempty body is an explicit diagnostic here.
            animation.load(&bytes, last)
                .map_err(|_| native_state_error("native 710 companion ANM is malformed"))?;
            animation.reset_time_on_update = true;
        }
        Ok(animation)
    }

    pub(super) fn release_image_resource_layers(&mut self, handle: u32) {
        self.data_services.image_manager.resource_layers.remove(&handle);
    }

    pub(super) fn set_image_resource_animation(&mut self, handle: u32, playing: i32, _now: u32) {
        if let Some(layers) = self.data_services.image_manager.resource_layers.get_mut(&handle) {
            for layer in &mut layers.layers {
                layer.animation.playing = playing;
                // 6a0b20 writes only +50; resume preserves ANM phase. The
                // attach marker resets origin at its first actual update.
            }
        }
    }

    pub(super) fn set_image_resource_animation_variable(&mut self, handle: u32, index: usize, value: i32) {
        if let Some(layers) = self.data_services.image_manager.resource_layers.get_mut(&handle) {
            for layer in &mut layers.layers {
                if let Some(slot) = layer.animation.timeline_mut()
                    .and_then(|timeline| timeline.interpreter.variables.get_mut(index)) { *slot = value; }
            }
        }
    }

    pub(super) fn restart_image_resource_animation(&mut self, handle: u32) {
        if let Some(layers) = self.data_services.image_manager.resource_layers.get_mut(&handle) {
            for layer in &mut layers.layers { let _ = layer.animation.frame_change(); }
            layers.pending = Some(ResourceAnimationRound {
                now: u32::MAX, cursor: 0, restart: true, started: false, changed: false,
            });
        }
    }

    pub(super) fn take_image_resource_animation_change(&mut self, handle: u32) -> bool {
        self.data_services.image_manager.resource_layers.get_mut(&handle)
            .is_some_and(|layers| std::mem::take(&mut layers.changed))
    }

    /// 6a1050 reaches 69d640 from drawing as well as from ANM updates. This
    /// flush only consumes retained dirty tiles; it never advances a timeline.
    pub(super) fn redraw_image_resource_surface(&mut self, handle: u32) -> Result<()> {
        let Some(layers) = self.data_services.image_manager.resource_layers.get_mut(&handle) else {
            return Ok(());
        };
        let Some(surface) = &layers.surface else { return Ok(()); };
        if !surface.dirty.iter().any(Option::is_some) { return Ok(()); }
        if layers.pending.is_some() {
            return Err(native_state_error("finish the pending resource ANM round before drawing"));
        }
        let resource = self.scene.image_resources.get_mut(&handle)
            .ok_or_else(|| native_state_error("resource list output was released before drawing"))?;
        let image = resource_surface::redraw(&layers.layers, surface, &resource.image)?;
        resource.attributes = image.hg_attributes().iter()
            .map(|(&id, &values)| (u32::from(id), values)).collect();
        resource.uses_alpha = image.has_alpha();
        resource.image = image;
        resource.updated = true;
        layers.surface.as_mut().unwrap().dirty.fill(None);
        layers.changed = true;
        self.synchronize_list_resource(handle)
            .map_err(|_| native_state_error("resource dirty-tile wrapper synchronization failed"))
    }

    /// Called through the existing list source update, never a second host
    /// clock. A yielded round resumes at its exact layer and instruction.
    pub(super) fn update_image_resource_animation(&mut self, handle: u32, now: u32,
        budget: usize) -> Result<bool> {
        let Some(layers) = self.data_services.image_manager.resource_layers.get_mut(&handle) else {
            return Ok(true);
        };
        let round = layers.pending.get_or_insert(ResourceAnimationRound {
            now, cursor: 0, restart: false, started: false, changed: false,
        });
        while let Some(layer) = layers.layers.get_mut(round.cursor) {
            if layer.animation.pending_frame_change().is_none() {
                let reset = layer.contains_frame(10000);
                let done = if round.restart && !round.started {
                    round.started = true;
                    layer.animation.restart_with_random(budget, reset, &mut || self.execution.script_random.next_integer())
                } else {
                    layer.animation.update_with_random(round.now, budget, reset, &mut || self.execution.script_random.next_integer())
                }.map_err(|_| native_state_error("native 710 internal ANM instruction is invalid"))?;
                if !done { return Ok(false); }
            }
            if let Some(frame) = layer.animation.pending_frame_change() {
                let id = frame as u32;
                if let Some(lazy) = &mut layer.lazy && lazy.contains(id)
                    && !lazy.prepare(id, &mut layer.frames)? { return Ok(false); }
                let _ = layer.animation.frame_change();
                // Missing frame IDs retain the previous image, but display
                // position/visibility/opacity changes still invalidate it.
                if layer.frames.contains_key(&id) { layer.selected = id; }
                round.changed = true;
                if let Some(surface) = &mut layers.surface {
                    resource_surface::invalidate(surface, layer, round.cursor, true)?;
                }
            }
            if let Some(lazy) = &mut layer.lazy {
                lazy.prefetch(layer.animation.next_literal_frames(), &layer.frames);
            }
            round.cursor += 1;
            round.started = false;
        }
        let changed = round.changed;
        layers.pending = None;
        if changed || layers.surface.as_ref().is_some_and(|s| s.dirty.iter().any(Option::is_some)) {
            let image = if let Some(surface) = &layers.surface {
                let resource = self.scene.image_resources.get(&handle)
                    .ok_or_else(|| native_state_error("animated image resource was released mid-update"))?;
                Some(resource_surface::redraw(&layers.layers, surface, &resource.image)?)
            } else { layers.compose()? };
            if let Some(image) = image {
                layers.changed = true;
                let resource = self.scene.image_resources.get_mut(&handle)
                    .ok_or_else(|| native_state_error("animated image resource was released mid-update"))?;
                resource.uses_alpha = image.has_alpha();
                resource.attributes = image.hg_attributes().iter()
                    .map(|(&id, &values)| (u32::from(id), values)).collect();
                resource.image = image;
                resource.updated = true;
            }
            if let Some(surface) = &mut layers.surface { surface.dirty.fill(None); }
            self.synchronize_list_resource(handle)
                .map_err(|_| native_state_error("internal ANM list pixel synchronization failed"))?;
        }
        Ok(true)
    }

    pub(super) fn image_manager_native(
        &mut self, index: u32, args: &[u8], vm: &Vm,
    ) -> Result<NativeReturn> {
        match index {
            430 => {
                let expanded = expand_kcs_format(vm, &vm.read_string(read_u32(args, 0)?)?, 0)?;
                let name = trim_nul(&expanded);
                if name.is_empty() { return Ok(NativeReturn::Value(0)); }
                if name.len() >= 260 {
                    return Err(native_state_error("native 430 image name exceeds its 259-byte buffer"));
                }
                let name = super::ScriptTextEncoding::Cp932.decode(name);
                let names = self.resources.category_names(b"image", &name)
                    .map_err(|_| native_state_error("native 430 image category resolution failed"))?;
                for name in &names {
                    if self.image_is_animation_resource(name)? {
                        return Ok(NativeReturn::Value(1));
                    }
                }
                Ok(NativeReturn::Value(0))
            }
            682 => {
                self.data_services.image_manager.force_cache = read_u32(args, 0)?;
                Ok(NativeReturn::Continue)
            }
            460 | 681 => {
                let operation = if index == 681 { material_async::Operation::Preload } else { material_async::Operation::Wrapper };
                if self.data_services.image_manager.image_loads.saved(self.execution.current_task_id, operation) {
                    return self.poll_image_material(operation);
                }
                let expanded = expand_kcs_format(vm, &vm.read_string(read_u32(args, 0)?)?, 0)?;
                let name = trim_nul(&expanded);
                if name.len() >= 260 {
                    return Err(native_state_error("native 681 image name exceeds 259 CP932 bytes"));
                }
                // The wrapper formats and resolves one complete name. It
                // does not use native 111's ASCII-space list parser.
                let name = String::from_utf8(cp932_to_utf8(name)).expect("CP932 conversion emits UTF-8");
                let names = self.resources.category_names(b"image", &name)
                    .map_err(|_| native_state_error("native 681 image category resolution failed"))?;
                let resolved = names.first()
                    .ok_or_else(|| native_state_error("native 681 category resolved no image names"))?;
                if self.data_services.image_manager.async_enabled {
                    let cached = managed_plan_frame_names(resolved, 0)?.iter().all(|(name, id)|
                        self.data_services.image_manager.geometry(name, *id).is_some());
                    if !cached {
                        self.queue_image_material(operation, resolved.clone())?;
                        return Ok(NativeReturn::Retry);
                    }
                }
                self.commit_static_image_plan(operation, resolved)
            }
            _ => Err(cs2_script::ScriptError::UnimplementedNativeCall { index }),
        }
    }

    fn commit_static_image_plan(&mut self, operation: material_async::Operation, name: &str) -> Result<NativeReturn> {
        let preload = operation == material_async::Operation::Preload;
        // Native 681 loads even with caching disabled and drops its wrapper.
        let image = self.load_managed_image_plan(name, preload)?;
        if preload { return Ok(NativeReturn::Continue); }
        // 460's wrapper has no ordinary task image-owner registration.
        Ok(NativeReturn::Value(match image {
            Some(frame) => self.register_image_wrapper(frame, false)?,
            None => 0,
        }))
    }

    fn initialize_animation_aliases(&mut self) -> Result<()> {
        if self.data_services.image_manager.aliases_initialized { return Ok(()); }
        let aliases = match self.cst_resource(b"image", b"anmtable.csv")? {
            Some((_, bytes)) => cs2_formats::animation_alias::AnimationAliases::parse(&bytes)
                .map_err(|_| native_state_error("image manager anmtable.csv is malformed or oversized"))?,
            None => Default::default(),
        };
        self.data_services.image_manager.animation_aliases = aliases;
        self.data_services.image_manager.aliases_initialized = true;
        Ok(())
    }

    fn ensure_image_manager(&mut self) -> Result<()> {
        if self.data_services.image_manager.initialized { return Ok(()); }
        self.initialize_animation_aliases()?;
        let mut megabytes = 32u32;
        if let Some(startup) = self.read_legacy_sound_xml("startup.xml")
            .map_err(|_| native_state_error("image cache startup XML read/parse failed"))? {
            megabytes = startup.integer(&[b"document", b"APP", b"imgcache"], 32) as u32;
        }
        let path = self.storage.save_root.join("setup.xml");
        match std::fs::read(&path) {
            Ok(bytes) => {
                if bytes.len() > MAX_FILE {
                    return Err(native_state_error("image cache private setup.xml exceeds 64 MiB"));
                }
                let user = ConfigXml::parse_runtime(&bytes)
                    .map_err(|_| native_state_error("image cache private setup.xml is malformed"))?;
                megabytes = user.integer(&[b"document", b"ETC", b"imgcache"], megabytes as i32) as u32;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(native_state_error("image cache private setup.xml read failed")),
        }
        let capacity = megabytes.wrapping_shl(20) as usize;
        if capacity > MAX_CACHE {
            return Err(native_state_error("configured image cache exceeds portable 256 MiB limit"));
        }
        let manager = &mut self.data_services.image_manager;
        manager.enabled = megabytes != 0;
        manager.capacity = capacity;
        manager.initialized = true;
        Ok(())
    }

    /// Independent pixels on every hit, matching wrapper::copy (0x5e1200).
    /// Cache lookup remains active when force_cache/request_cache are zero;
    /// those flags govern insertion and recency refresh, not lookup.
    pub(super) fn load_managed_image(
        &mut self, name: &str, id: u32, request_cache: bool,
    ) -> Result<Option<RgbaFrame>> {
        self.load_managed_frame(name, id, request_cache, false)
    }

    /// FES projections only replace whole frames. Sharing decoded bytes
    /// preserves their texture identity without exposing native wrappers.
    pub(super) fn load_managed_image_projection(&mut self, name: &str, id: u32) -> Result<Option<RgbaFrame>> {
        self.load_managed_frame(name, id, false, true)
    }

    fn load_managed_frame(
        &mut self, name: &str, id: u32, request_cache: bool, share_pixels: bool,
    ) -> Result<Option<RgbaFrame>> {
        let task = self.execution.current_task_id;
        let kind = self.scene.scene_nodes.get(&task).map_or(-1, |node| node.kind as i32);
        let scope = |operation| SlowTask::new(task, || kind, operation).named(name.as_bytes(), None).code(id);
        if !self.data_services.image_manager.initialized {
            let _detail = scope("image_manager_init");
            self.ensure_image_manager()?;
        }
        let manager = &self.data_services.image_manager;
        let cache = request_cache || manager.force_cache != 0;
        let cached = {
            let _detail = scope("image_frame_cache_lookup");
            let _stage = ImageSourceStep::new(ImageSourceStage::CacheLookup);
            if share_pixels { self.data_services.image_manager.shared_frame(name, id) }
            else { self.data_services.image_manager.get(name, id) }
        };
        if let Some(frame) = cached {
            ImageSourceStep::cache_hit();
            if cache {
                let _detail = scope("image_frame_cache_touch");
                let _stage = ImageSourceStep::new(ImageSourceStage::CacheTouch);
                self.data_services.image_manager.remember(name, id, &frame)?;
            }
            return Ok(Some(frame));
        }
        let asset = {
            let _detail = scope("image_encoded_ingress");
            let _stage = ImageSourceStep::new(ImageSourceStage::Ingress);
            self.read_shared_image_asset(name, false)?
        };
        let Some((path, bytes)) = asset else { return Ok(None); };
        let frame = {
            let _detail = scope("image_frame_decode");
            let _stage = ImageSourceStep::new(ImageSourceStage::Decode);
            self.decode_named_image_frame(&bytes, id, &path)?
        };
        let Some(frame) = frame else { return Ok(None); };
        if cache {
            let _detail = scope("image_frame_cache_insert");
            self.data_services.image_manager.remember(name, id, &frame)?;
            if share_pixels && let Some(shared) = self.data_services.image_manager.shared_frame(name, id) {
                return Ok(Some(shared));
            }
        }
        Ok(Some(frame))
    }

    pub(super) fn decode_named_image_frame(&mut self, bytes: &[u8], id: u32, path: &str)
        -> Result<Option<RgbaFrame>> {
        let frame = self.decode_managed_image_frame(bytes, id).map_err(|error| {
            native_state_error_owned(format!("image manager resource={path:?} frame_id={id}: {error}"))
        })?;
        if self.data_services.story_trace && id == 0
            && path.rsplit(['/', '\\']).next().is_some_and(|name| name.eq_ignore_ascii_case("TyukDra01.hg3"))
            && let Some(frame) = &frame
        {
            self.observation.events.push(super::LogicEvent { frame: self.observation.frame, kind: "hatsumira-large-hg".into(),
                detail: format!("resource={path:?} frame_id={id} size={}x{} rgba_bytes={}",
                    frame.width(), frame.height(), frame.pixels().len()),
            });
        }
        Ok(frame.map(|frame| name_image_frame(frame, path, id)))
    }

    /// The original translation hook runs inside native HG-3 decoding, before
    /// image cache insertion, wrapper registration, or retained-list binding.
    /// Keep one host-aware dispatcher for all three producers.
    pub(super) fn decode_managed_image_frame(&mut self, bytes: &[u8], id: u32)
        -> Result<Option<RgbaFrame>> {
        let prepared = self.data_services.image_manager.prepared_material.as_ref().and_then(|ready| ready.frame(bytes, id));
        let frame = if let Some(prepared) = prepared {
            let Some(frame) = prepared? else { return Ok(None); }; frame
        } else { match self.data_services.ordinary.take_predecoded_image(bytes, id) {
            Some(frame) => frame,
            None => {
                let Some(frame) = decode_image_frame(bytes, id)? else { return Ok(None); };
                frame
            }
        }};
        self.patch_decoded_image_frame(bytes, id, Some(frame))
    }

    fn patch_decoded_image_frame(&mut self, bytes: &[u8], id: u32, frame: Option<RgbaFrame>) -> Result<Option<RgbaFrame>> {
        let Some(frame) = frame else { return Ok(None); };
        if !bytes.starts_with(b"HG-3") { return Ok(Some(frame)); }
        self.apply_managed_hg3_patch(bytes, id, None, frame).map(Some)
    }

    fn apply_managed_hg3_patch(&mut self, bytes: &[u8], id: u32, source: Option<&HgFrame>,
        frame: RgbaFrame) -> Result<RgbaFrame> {
        let _timing = super::measure_host_phase(super::HostPhase::Patch);
        if !self.managed_hg3_patch_enabled() { return Ok(frame); }
        let mut warnings = Vec::new();
        let replacement = island_patch::apply(self.resources, bytes, id, source, frame,
            &mut |warning| warnings.push(warning));
        for warning in warnings {
            self.observation.events.push(super::LogicEvent { frame: self.observation.frame,
                kind: "island-image-patch".into(), detail: warning });
        }
        replacement
    }

    fn managed_hg3_patch_enabled(&mut self) -> bool {
        match self.data_services.image_manager.island_patch_enabled {
            Some(enabled) => enabled,
            None => {
                // Keep the precise read/directory failure. Only successful
                // identity decisions are derived cached state.
                let enabled = self.resources.game_language() != cs2_runtime::resource_router::GameLanguage::Japanese
                    && island_patch::identify(self.resources);
                self.data_services.image_manager.island_patch_enabled = Some(enabled);
                enabled
            }
        }
    }

    pub(super) fn image_is_animation_resource(&mut self, name: &str) -> Result<bool> {
        Ok(self.resolve_image_animation_resource(name)?.is_some())
    }

    pub(super) fn list_animation_filename624(&mut self, name: &str) -> Result<String> {
        match self.data_services.css_task_pe_sha256.and_then(cs2_runtime::engine_identity_quirks::ReviewedEngine::from_sha256) {
            // These actual old624 wrappers complete the image category and
            // replace the extension, then send the filename without probing
            // existence or consulting the later anmtable alias service.
            // UTATE453600, TSUNABAN44b490, CAMPANELLA44fe10.
            Some(identity) if identity.legacy_animation_filename() => {
                let names = self.resources.category_names(b"image", name)
                    .map_err(|_| native_state_error("legacy native 624 image category resolution failed"))?;
                let name = names.first()
                    .ok_or_else(|| native_state_error("legacy native 624 category resolved no name"))?;
                let name = with_extension(name, Some("anm"));
                let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(&name);
                if invalid || encoded.len() >= 260 {
                    return Err(native_state_error("legacy native 624 ANM name exceeds its CP932 buffer"));
                }
                Ok(name)
            }
            _ => Ok(self.resolve_image_animation_resource(name)?.unwrap_or_default()),
        }
    }

    /// The same image-manager lookup also supplies native624's ANM filename.
    /// Preserve the resolved alias path rather than returning a mere hit bit.
    pub(super) fn resolve_image_animation_resource(&mut self, name: &str) -> Result<Option<String>> {
        use cs2_runtime::resource_router::ResourceMode;
        let exists = |name: &str| -> Result<bool> {
            let anm = with_extension(name, Some("anm"));
            if let Some(exists) = self.data_services.image_manager.prepared_material.as_ref().and_then(|ready| ready.exists(&anm)) { return Ok(exists); }
            Ok(self.resources.resolve_mode_utf16(&with_extension(name, Some("anm")).encode_utf16().collect::<Vec<_>>(), ResourceMode::LooseFirst)
                .map_err(|_| native_state_error("image animation resource routing failed"))?.is_some())
        };
        if exists(name)? { return Ok(Some(with_extension(name, Some("anm")))); }
        self.initialize_animation_aliases()?;
        let start = name.rfind(['/', '\\']).filter(|&at| at > 0).map_or(0, |at| at + 1);
        let key = with_extension(&name[start..], None);
        let (key, _, invalid) = encoding_rs::SHIFT_JIS.encode(&key);
        if invalid || key.len() >= 256 { return Err(native_state_error("image animation alias key exceeds CP932 capacity")); }
        let Some(alias) = self.data_services.image_manager.animation_aliases.resolve(&key) else { return Ok(None); };
        let alias = super::ScriptTextEncoding::Cp932.decode(alias);
        let resolved = self.resources.category_names(b"image", &alias)
            .map_err(|_| native_state_error("image animation alias category resolution failed"))?;
        for name in resolved {
            if self.resources.resolve_mode_utf16(&with_extension(&name, Some("anm")).encode_utf16().collect::<Vec<_>>(), ResourceMode::LooseFirst)
                .map_err(|_| native_state_error("image animation alias routing failed"))?.is_some() {
                    return Ok(Some(with_extension(&name, Some("anm"))));
                }
        }
        Ok(None)
    }

    pub(super) fn load_managed_image_plan(&mut self, name: &str, request_cache: bool) -> Result<Option<RgbaFrame>> {
        self.with_encoded_image_batch(|host| host.load_managed_image_plan_selected(name, request_cache))
    }

    fn load_managed_image_plan_selected(&mut self, name: &str, request_cache: bool) -> Result<Option<RgbaFrame>> {
        let names = managed_plan_frame_names(name, 0)?;
        let (components, _) = image_plan_components(name);
        if components.is_empty() { return Ok(None); }
        if components.len() == 1 { return self.load_managed_image(name, 0, request_cache); }
        self.ensure_image_manager()?;
        let mut geometry = PlanGeometry::default();
        // 0x5c9980..0x5c9ba8 is a metadata-only pass. In particular a later
        // layer must not evict cached geometry needed by an earlier pass.
        for (part, id) in &names {
            let fields = match self.data_services.image_manager.geometry(part, *id) {
                Some(fields) => Some(fields),
                None => match self.read_shared_image_asset(part, false)? {
                    Some((_, bytes)) => cs2_runtime::native_image_metadata(&bytes, *id)?,
                    None => None,
                },
            };
            if let Some(fields) = fields { geometry.include(fields)?; }
        }
        let Some(mut output) = LayerComposition::new(geometry)? else { return Ok(None); };
        // 0x5c9cf1 borrows an existing cached layer without touching it.
        // Only a miss follows the load/insert path, then draws immediately.
        for (part, id) in &names {
            let source = match self.data_services.image_manager.get(part, *id) {
                Some(frame) => Some(frame),
                None => self.load_managed_image(part, *id, request_cache)?,
            };
            if let Some(source) = source { output.draw(&source)?; }
        }
        output.finish().map(Some)
    }

    pub(super) fn read_managed_image_bytes(&self, name: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.read_managed_image_asset(name, false)?.map(|(_, bytes)| bytes))
    }

    /// A raw-data object retains successfully opened empty files. Its later
    /// consumer, rather than the resource router, diagnoses the empty format.
    pub(crate) fn read_managed_raw_image_bytes(&self, name: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.read_managed_image_asset(name, true)?.map(|(_, bytes)| bytes))
    }

    pub(super) fn read_managed_image_asset(&self, name: &str, raw: bool) -> Result<Option<(String, Vec<u8>)>> {
        Ok(self.read_shared_image_asset(name, raw)?
            .map(|(path, bytes)| (path, Arc::unwrap_or_clone(bytes))))
    }

    pub(super) fn read_shared_image_asset(&self, name: &str, raw: bool) -> Result<Option<(String, Arc<Vec<u8>>)>> {
        let _timing = super::measure_host_phase(super::HostPhase::Read);
        if let Some(asset) = self.data_services.image_manager.prepared_material.as_ref().and_then(|ready| ready.asset(name, raw)) { return Ok(asset); }
        if name.encode_utf16().count() >= 260 {
            return Err(native_state_error("image manager name exceeds 259 UTF-16 units"));
        }
        if let Some(resource) = self.data_services.ordinary.explicit_preload(name) {
            return Ok((raw || !resource.bytes.is_empty()).then(|| (name.to_owned(), Arc::clone(&resource.bytes))));
        }
        self.resources.with_open_resource(
            name, cs2_runtime::resource_router::ResourceMode::LooseFirst,
            |candidate, metadata, read| {
                if candidate.size > MAX_FILE as u64 {
                    return Err(native_state_error("image manager resource exceeds 64 MiB"));
                }
                // Read-ahead may have completed for a mount that has since
                // lost priority. Only the current open candidate can use it.
                if let Some(resource) = self.data_services.ordinary.speculative_for_open(name, candidate, metadata) {
                    return Ok((raw || !resource.bytes.is_empty()).then(|| (name.to_owned(), Arc::clone(&resource.bytes))));
                }
                match self.read_encoded_image_with(candidate, || read(MAX_FILE)) {
                    Ok(Some(bytes)) if !raw && bytes.is_empty() => Ok(None),
                    Ok(Some(bytes)) => Ok(Some((candidate.name.clone(), bytes))),
                    Ok(None) => Err(native_state_error("image manager resource read failed")),
                    Err(RuntimeError::ResourceNotFound(_)) => Ok(None),
                    Err(RuntimeError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound
                        || (!raw && source.kind() == std::io::ErrorKind::PermissionDenied) => Ok(None),
                    Err(_) => Err(native_state_error("image manager resource read failed")),
                }
            },
        ).map_err(|_| native_state_error("image resource routing failed"))?.transpose().map(Option::flatten)
    }
}

fn name_image_frame(frame: RgbaFrame, path: &str, id: u32) -> RgbaFrame {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    frame.with_asset_source(path.trim_start_matches("./").trim_start_matches('/').into(), id)
}

fn image_plan_components(name: &str) -> (Vec<&str>, &str) {
    let dot = name.rfind('.').filter(|&dot|
        name[..dot].rfind(['/', '\\']).is_none_or(|slash| slash < dot));
    let (stem, extension) = dot.map_or((name, ""), |dot| (&name[..dot], &name[dot + 1..]));
    (stem.split(',').filter(|part| !part.is_empty()).collect(), extension)
}

fn managed_plan_frame_names(name: &str, id: u32) -> Result<Vec<(String, u32)>> {
    // 0x5c9850 removes the extension before splitting comma selectors.
    let (components, extension) = image_plan_components(name);
    let Some(base) = components.first() else { return Ok(Vec::new()); };
    if components.len() == 1 { return Ok(vec![(name.to_owned(), id)]); }
    if components.len() > 65 {
        return Err(native_state_error("native 681 image plan exceeds 64 layer selectors"));
    }
    let dot = name.rfind('.').filter(|&dot|
        name[..dot].rfind(['/', '\\']).is_none_or(|slash| slash < dot)).unwrap_or(name.len());
    let (selectors, _, invalid) = encoding_rs::SHIFT_JIS.encode(&name[..dot]);
    if invalid || selectors.len() >= 256 {
        return Err(native_state_error("image layer selector table exceeds its CP932 buffer"));
    }
    let mut names = Vec::new();
    for (index, selector) in components[1..].iter().enumerate() {
        let first = selector.as_bytes()[0];
        if first == b'0' { continue; }
        if !first.is_ascii() {
            return Err(native_state_error("native 681 non-ASCII first-byte layer selector is unsupported"));
        }
        names.push((format!("{base}_{}{first_char}.{extension}",
            "0".repeat(index), first_char = char::from(first)), 0));
    }
    Ok(names)
}

fn with_extension(name: &str, extension: Option<&str>) -> String {
    let stem = name.rfind('.').filter(|&dot|
        name[..dot].rfind(['/', '\\']).is_none_or(|slash| slash < dot))
        .map_or(name, |dot| &name[..dot]);
    match extension {
        Some(extension) => format!("{stem}.{extension}"),
        None => stem.to_owned(),
    }
}

fn cache_copy(frame: &RgbaFrame) -> RgbaFrame {
    // 0x5e3530 deep-copies through the canvas getter, which resolves zero
    // canvas axes to current pixel dimensions. Cold loads keep their raw
    // metadata; the independent cache and subsequent copies get these values.
    let mut meta = frame.metadata();
    meta.canvas_size = native_canvas_dimensions(frame);
    frame.clone().with_raw_metadata(meta)
}

fn cache_cost(frame: &RgbaFrame) -> Result<usize> {
    let depth = if frame.metadata().bit_depth == 24 { 3 } else { 4 };
    let row = (frame.width() as usize).checked_mul(depth)
        .ok_or_else(|| native_state_error("image cache native allocation size overflow"))?;
    // JPEG BGR rows align to four bytes; HG rows retain packed allocation.
    let row = if frame.metadata().bit_depth == 24
        && frame.metadata().container == cs2_renderer::HgContainer::None {
        row.checked_add(3).map(|row| row & !3)
            .ok_or_else(|| native_state_error("image cache JPEG stride overflow"))?
    } else { row };
    row.checked_mul(frame.height() as usize)
        .ok_or_else(|| native_state_error("image cache native allocation size overflow"))
}

#[cfg(test)]
mod fast_forward_tests {
    use super::*;

    #[test]
    fn borrowed_cache_lookup_preserves_metadata_aliases_recency_eviction_and_restore() -> anyhow::Result<()> {
        let mut manager = ImageManager::default();
        manager.initialized = true;
        manager.enabled = true;
        manager.aliases_initialized = true;
        manager.capacity = 9;
        let frame = RgbaFrame::from_rgba8(1, 1, vec![11, 22, 33, 255])?;
        let identity = frame.pixel_identity();
        manager.remember("image/Mixed.hg3", u32::MAX, &frame)?;
        manager.remember("image/other.hg3", 0, &frame)?;
        let recency = manager.recency.snapshot();
        let hit = manager.get("IMAGE/mIXED.HG3", u32::MAX).unwrap();
        assert!(identity.matches(&hit));
        assert_eq!(hit.metadata().canvas_size, [1, 1]);
        assert!(identity.matches(&manager.shared_frame("IMAGE/MIXED.hg3", u32::MAX).unwrap()));
        assert_eq!(manager.geometry("image/mixed.hg3", u32::MAX), Some([0, 0, 1, 1, 1, 1, 4, 0, 0]));
        assert!(manager.get("image/mixed.hg3", 0).is_none());
        assert_eq!(manager.recency.snapshot(), recency);

        let restored = ImageManager::prepare_cache_restore(manager.cache_snapshot())?;
        manager.install_cache_restore(restored);
        assert_eq!(manager.recency.snapshot(), recency);
        assert_eq!(manager.get("image/MIXED.hg3", u32::MAX).unwrap(), hit);
        manager.remember("image/new.hg3", 0, &frame)?;
        assert!(manager.get("image/mixed.hg3", u32::MAX).is_none());
        assert!(manager.get("image/other.hg3", 0).is_some());
        assert_eq!(manager.frames.len(), 2);
        Ok(())
    }

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> anyhow::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cs2-image-manager-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pending_image_load_retains_the_frame_until_script_resumes() -> anyhow::Result<()> {
        let scratch = Scratch::new()?;
        let mut player = super::super::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.enable_host_async_images();
        let (completion, gate) = std::sync::mpsc::channel();
        let manager = &mut player.data_services.image_manager;
        manager.aliases_initialized = true;
        manager.image_loads.gate = Some(Arc::new(std::sync::Mutex::new(gate)));
        let mut code = Vec::new();
        let mut data = vec![0; 64];
        for (address, name) in [(0, b"image/first.jpg\0".as_slice()), (32, b"image/second.jpg\0")] {
            data[address..address + name.len()].copy_from_slice(name);
            for (opcode, operands) in [(0x25, &[address as u32][..]), (0x2b, &[710, 4][..])] {
                code.push(opcode);
                for &value in operands {
                    let operand = cs2_script::Operand::immediate(value);
                    code.push(operand.flags.bits());
                    code.extend_from_slice(&operand.payload.to_le_bytes());
                }
            }
        }
        code.push(0x3b);
        let vm = Vm::from_program(cs2_script::KcsProgram::from_code(&code, data, 64)?)?;
        let owner = player.current_task_id;
        player.data_services.tasks.set_factory_external(vm.external_binding());
        player.data_services.tasks.register_external_task(owner, 0, &player.data_services.language.languages)?;
        player.vm = Some(vm);

        let frame = player.state.clock.frame + 1;
        let completed_materials = |player: &super::super::HeadlessPlayer| {
            player.events().iter().filter(|event| event.kind == "image-material" && event.frame == frame).count()
        };
        for loaded in 0..2 {
            for _ in 0..3 {
                assert!(!player.advance_host_frame_with_retries(1000)?);
                assert_eq!(player.state.clock.frame, frame);
                assert_eq!(completed_materials(&player), loaded);
            }
            completion.send(())?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !player.data_services.image_manager.image_loads.result_ready(owner) {
                assert!(std::time::Instant::now() < deadline, "image worker did not complete");
                std::thread::yield_now();
            }
        }
        assert!(player.advance_host_frame_with_retries(1000)?);
        assert_eq!(player.state.clock.frame, frame);
        assert_eq!(completed_materials(&player), 2);
        Ok(())
    }

    #[test]
    fn fast_forward_twenty_image_cache_cycles() -> anyhow::Result<()> {
        let scratch = Scratch::new()?;
        let backgrounds = scratch.0.join("bg");
        std::fs::create_dir(&backgrounds)?;
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&vec![0; 512 * 512 * 3], 512, 512, image::ExtendedColorType::Rgb8)?;
        for round in 1..=20 {
            for index in 0..8 {
                std::fs::write(backgrounds.join(format!("{round}-{index}.jpg")), &jpeg)?;
            }
        }
        let mut player = super::super::HeadlessPlayer::open_with_save_root(&scratch.0, &scratch.0)?;
        let mut router = cs2_runtime::resource_router::ResourceRouter::default();
        router.slots[0] = cs2_runtime::resource_router::ResourceSlot {
            prefix: "bg".encode_utf16().collect(),
            loose_directory: "bg".encode_utf16().collect(),
            loose_enabled: true,
            archive: None,
        };
        player.scan.resources.set_resource_router(router)?;
        assert_eq!(player.enable_host_fast_forward(6 * 1024_u64.pow(3)), 768 * 1024 * 1024);
        let manager = &mut player.data_services.image_manager;
        manager.initialized = true;
        manager.enabled = true;
        manager.force_cache = 0;
        manager.capacity = 4 * 1024 * 1024;
        let ctrl = cs2_runtime::InputKey::Keyboard(17);
        for index in 0..4 {
            let name = format!("bg/1-{index}.jpg");
            player.with_host(|host| Ok(host.load_managed_image(&name, 0, true)?))?;
        }
        for round in 1..=20 {
            player.apply_host_input(cs2_runtime::InputEvent::KeyDown(ctrl))?;
            assert!(player.advance_host_frame(1000)?);
            assert!(player.data_services.fast_forward);
            for index in 0..8 {
                let name = format!("bg/{round}-{index}.jpg");
                let frame = player.with_host(|host| Ok(host.load_managed_image_projection(&name, 0)?))?
                    .expect("mock background should decode");
                assert_eq!(frame.metadata().bit_depth, 24);
                if index == 4 {
                    player.with_host(|host| Ok(host.load_managed_image(&name, 0, true)?))?;
                }
                let manager = &player.data_services.image_manager;
                assert_eq!(manager.frames.len(), 4);
                assert_eq!(manager.rgba_bytes, 4 * 1024 * 1024);
                assert!(manager.shared_frame("bg/1-0.jpg", 0).is_some());
                player.advance_host_frame(1000)?;
            }
            player.apply_host_input(cs2_runtime::InputEvent::KeyUp(ctrl))?;
            assert!(player.advance_host_frame(1000)?);
            assert!(!player.data_services.fast_forward);
        }
        let name = "bg/20-7.jpg";
        player.with_host(|host| Ok(host.load_managed_image(name, 0, true)?))?;
        assert!(player.data_services.image_manager.shared_frame(name, 0).is_some());
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ResourceLayer {
    frames: BTreeMap<u32, RgbaFrame>,
    animation: cs2_script::ImageAnimation,
    selected: u32,
    lazy: Option<animation_frames::LazyFrames>,
}

impl ResourceLayer {
    fn new(frames: BTreeMap<u32, RgbaFrame>, animation: cs2_script::ImageAnimation) -> Result<Self> {
        let selected = *frames.first_key_value()
            .ok_or_else(|| native_state_error("retained image layer has no frames"))?.0;
        Ok(Self { frames, animation, selected, lazy: None })
    }

    fn contains_frame(&self, id: u32) -> bool {
        self.frames.contains_key(&id) || self.lazy.as_ref().is_some_and(|lazy| lazy.contains(id))
    }

    fn materialize_all(&mut self) -> Result<()> {
        if let Some(lazy) = self.lazy.take() {
            for id in lazy.source.ids() {
                if let std::collections::btree_map::Entry::Vacant(slot) = self.frames.entry(id) {
                    slot.insert(lazy.source.decode(id)?);
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ResourceAnimationRound {
    now: u32,
    cursor: usize,
    restart: bool,
    started: bool,
    changed: bool,
}

#[derive(Debug, Clone)]
struct ResourceLayers {
    layers: Vec<ResourceLayer>,
    geometry: PlanGeometry,
    pending: Option<ResourceAnimationRound>,
    changed: bool,
    surface: Option<cs2_runtime::object_graph::ImageResourceSurfaceSnapshot>,
}

impl ResourceLayers {
    fn new(layers: Vec<ResourceLayer>) -> Result<Self> {
        let geometry = Self::directory_geometry(&layers)?;
        let surface = resource_surface::create(&layers, &geometry, None)?;
        Ok(Self { layers, geometry, pending: None, changed: false, surface })
    }

    fn directory_geometry(layers: &[ResourceLayer]) -> Result<PlanGeometry> {
        let mut geometry = PlanGeometry::default();
        let mut bytes = 0usize;
        for layer in layers {
            if let Some(lazy) = &layer.lazy {
                bytes = bytes.checked_add(lazy.source.include_geometry(&mut geometry)?)
                    .filter(|&n| n <= MAX_CACHE).ok_or_else(|| native_state_error("retained image layers exceed 256 MiB"))?;
                continue;
            }
            for frame in layer.frames.values() {
                bytes = bytes.checked_add(frame.pixels().len()).filter(|&n| n <= MAX_CACHE)
                    .ok_or_else(|| native_state_error("retained image layers exceed 256 MiB"))?;
                let meta = frame.metadata();
                let canvas = native_canvas_dimensions(frame);
                geometry.include([meta.offset[0] as u32, meta.offset[1] as u32,
                    frame.width(), frame.height(), canvas[0], canvas[1],
                    u32::from(meta.bit_depth) / 8, meta.base[0] as u32, meta.base[1] as u32])?;
            }
        }
        Ok(geometry)
    }

    fn compose(&self) -> Result<Option<RgbaFrame>> {
        if let [layer] = self.layers.as_slice()
            && layer.animation.timeline().is_none() {
            return Ok(Some(layer.frames[&layer.selected].clone()));
        }
        let Some(mut target) = LayerComposition::new(self.geometry.clone())? else { return Ok(None); };
        for layer in &self.layers {
            let frame = &layer.frames[&layer.selected];
            let display = layer.animation.display();
            let animated = layer.animation.timeline().is_some();
            if !animated || display.visible != 0 {
                target.draw_animation(frame, if animated { [display.x, display.y] } else { [0; 2] },
                    if animated { display.compose((0., 0.), 255, 1).blend as u32 } else { 255 })?;
            }
        }
        target.finish().map(Some)
    }
}

#[derive(Default, Debug, Clone)]
struct PlanGeometry {
    bounds: Option<[i32; 4]>,
    canvas: [u32; 2],
    base: Option<[i32; 2]>,
}

impl PlanGeometry {
    fn include(&mut self, fields: [u32; 9]) -> Result<()> {
        let x = fields[0] as i32;
        let y = fields[1] as i32;
        let width = i32::try_from(fields[2])
            .map_err(|_| native_state_error("image plan metadata width exceeds signed coordinates"))?;
        let height = i32::try_from(fields[3])
            .map_err(|_| native_state_error("image plan metadata height exceeds signed coordinates"))?;
        let right = x.checked_add(width)
            .ok_or_else(|| native_state_error("image plan crop X overflows signed coordinates"))?;
        let top = y.checked_add(height)
            .ok_or_else(|| native_state_error("image plan crop Y overflows signed coordinates"))?;
        if width > 0 && height > 0 {
            self.bounds = Some(match self.bounds {
                Some(bounds) => [bounds[0].min(x), bounds[1].min(y),
                    bounds[2].max(right), bounds[3].max(top)],
                None => [x, y, right, top],
            });
        }
        for axis in 0..2 {
            // Raw metadata retains zero canvas axes. Cache hits above use
            // the native pixel getter and therefore already resolve zero.
            if fields[4 + axis] as i32 > self.canvas[axis] as i32 {
                self.canvas[axis] = fields[4 + axis];
            }
        }
        self.base.get_or_insert([fields[7] as i32, fields[8] as i32]);
        Ok(())
    }
}

struct LayerComposition {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    metadata: FrameMetadata,
    attributes: BTreeMap<u16, [u32; 5]>,
}

impl LayerComposition {
    fn new(geometry: PlanGeometry) -> Result<Option<Self>> {
        // A retained directory of zero-sized frames still owns sources and
        // ANM state. Only an absent directory has neither bounds nor base.
        if geometry.bounds.is_none() && geometry.base.is_none() { return Ok(None); }
        let bounds = geometry.bounds.unwrap_or([0; 4]);
        let width = u32::try_from(i64::from(bounds[2]) - i64::from(bounds[0]))
            .map_err(|_| native_state_error("native 681 composed width overflow"))?;
        let height = u32::try_from(i64::from(bounds[3]) - i64::from(bounds[1]))
            .map_err(|_| native_state_error("native 681 composed height overflow"))?;
        let length = (width as usize).checked_mul(height as usize).and_then(|size| size.checked_mul(4))
            .filter(|&size| size <= MAX_PIXELS)
            .ok_or_else(|| native_state_error("native 681 composed pixels exceed 128 MiB"))?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(length)
            .map_err(|_| native_state_error("native 681 composed pixel allocation failed"))?;
        pixels.resize(length, 0);
        Ok(Some(Self {
            width, height, pixels, attributes: BTreeMap::new(),
            metadata: FrameMetadata {
                offset: [bounds[0], bounds[1]], canvas_size: geometry.canvas,
                base: geometry.base.unwrap_or([0; 2]), bit_depth: 32,
                ..FrameMetadata::default()
            },
        }))
    }

    fn draw(&mut self, source: &RgbaFrame) -> Result<()> {
        let width = self.width;
        let height = self.height;
        let offset = self.metadata.offset;
        let base = self.metadata.base;
        let bounds = [
            i64::from(offset[0]), i64::from(offset[1]),
            i64::from(offset[0]) + i64::from(width),
            i64::from(offset[1]) + i64::from(height),
        ];
        let meta = source.metadata();
        // Same global rectangle gate and independent local clip as the PE.
        // It deliberately uses destination width/height in the first gate.
        let left = i64::from(meta.offset[0]).max(i64::from(offset[0]));
        let top = i64::from(meta.offset[1]).max(i64::from(offset[1]));
        let right = (i64::from(meta.offset[0]) + i64::from(width)).min(bounds[2]);
        let bottom = (i64::from(meta.offset[1]) + i64::from(height)).min(bounds[3]);
        if left >= right || top >= bottom { return Ok(()); }
        let at = [
            left - i64::from(offset[0]) + i64::from(base[0]) - i64::from(meta.base[0]),
            top - i64::from(offset[1]) + i64::from(base[1]) - i64::from(meta.base[1]),
        ];
        let target_x = at[0].max(0).min(i64::from(width));
        let target_y = at[1].max(0).min(i64::from(height));
        let source_width = source.width().min(width);
        let source_height = source.height().min(height);
        let end_x = (at[0] + i64::from(source_width)).max(0).min(i64::from(width));
        let end_y = (at[1] + i64::from(source_height)).max(0).min(i64::from(height));
        let draw_width = (end_x - target_x).min(i64::from(source_width));
        let draw_height = (end_y - target_y).min(i64::from(source_height));
        if draw_width <= 0 || draw_height <= 0 { return Ok(()); }
        let pixels = &mut self.pixels;
        for row in 0..draw_height as usize {
            let source_start = row * source.width() as usize * 4;
            let target_start = ((target_y as usize + row) * width as usize
                + target_x as usize) * 4;
            if target_x > 0 {
                super::image_blit::seed_rgb(&mut pixels[target_start - 4..target_start],
                    source.pixels()[source_start..source_start + 4].try_into().expect("source pixel"));
            }
            for column in 0..draw_width as usize {
                let input = source_start + column * 4;
                let output = target_start + column * 4;
                super::image_blit::blend_pixel_integer(&mut pixels[output..output + 4],
                    source.pixels()[input..input + 4].try_into().expect("source pixel"));
            }
            if target_x + draw_width < i64::from(width) {
                let input = source_start + (draw_width as usize - 1) * 4;
                let output = target_start + draw_width as usize * 4;
                super::image_blit::seed_rgb(&mut pixels[output..output + 4],
                    source.pixels()[input..input + 4].try_into().expect("source pixel"));
            }
        }
        self.attributes.extend(source.hg_attributes().iter().map(|(&id, &values)| (id, values)));
        Ok(())
    }

    /// Internal resource list layers use the normal list Alpha rule and top-origin
    /// coordinates. The output rectangle stays the retained directory union;
    /// moving frames outside it are clipped, rather than reallocating it.
    fn draw_animation(&mut self, source: &RgbaFrame, position: [i32; 2], opacity: u32) -> Result<()> {
        let meta = source.metadata();
        let at = [meta.offset[0].wrapping_add(position[0]).wrapping_sub(self.metadata.offset[0]),
            meta.offset[1].wrapping_add(position[1]).wrapping_sub(self.metadata.offset[1])];
        self.draw_animation_at(source, [i64::from(at[0]), i64::from(at[1])], opacity, None)
    }

    fn draw_animation_at(&mut self, source: &RgbaFrame, at: [i64; 2], opacity: u32,
        clip: Option<[i32; 4]>) -> Result<()> {
        self.attributes.extend(source.hg_attributes().iter().map(|(&id, &values)| (id, values)));
        if opacity == 0 { return Ok(()); }
        let y_min = clip.map_or(0, |r| i64::from(r[1]).max(0));
        let y_max = clip.map_or(i64::from(self.height), |r| i64::from(r[3]).min(i64::from(self.height)));
        let x_min = clip.map_or(0, |r| i64::from(r[0]).max(0));
        let x_max = clip.map_or(i64::from(self.width), |r| i64::from(r[2]).min(i64::from(self.width)));
        if y_min >= y_max || x_min >= x_max { return Ok(()); }
        let sy_start = (y_min - at[1]).max(0).min(i64::from(source.height())) as u32;
        let sy_end = (y_max - at[1]).max(0).min(i64::from(source.height())) as u32;
        let sx_start = (x_min - at[0]).max(0).min(i64::from(source.width())) as u32;
        let sx_end = (x_max - at[0]).max(0).min(i64::from(source.width())) as u32;
        if sy_start >= sy_end || sx_start >= sx_end { return Ok(()); }
        let meta = source.metadata();
        let opaque = match meta.container {
            cs2_renderer::HgContainer::Hg3V300 => meta.alpha_flag == 0,
            _ => !source.has_alpha(),
        };
        let src = source.pixels();
        let src_width = source.width() as usize;
        let dst_width = self.width as usize;
        if opaque && opacity == 255 {
            let row_bytes = (sx_end - sx_start) as usize * 4;
            let dst_x = (at[0] + i64::from(sx_start)) as usize;
            for sy in sy_start..sy_end {
                let y = (at[1] + i64::from(sy)) as usize;
                let input = (sy as usize * src_width + sx_start as usize) * 4;
                let output = (y * dst_width + dst_x) * 4;
                self.pixels[output..output + row_bytes]
                    .copy_from_slice(&src[input..input + row_bytes]);
            }
            return Ok(());
        }
        for sy in sy_start..sy_end {
            let y = (at[1] + i64::from(sy)) as usize;
            let src_row = sy as usize * src_width;
            let dst_row = y * dst_width;
            for sx in sx_start..sx_end {
                let x = at[0] + i64::from(sx);
                let input = (src_row + sx as usize) * 4;
                let output = (dst_row + x as usize) * 4;
                let pixel = [src[input], src[input + 1], src[input + 2], src[input + 3]];
                super::list_native::blend_list_pixel(&mut self.pixels[output..output + 4], pixel, opacity);
                for neighbor in [x - 1, x + 1] {
                    if neighbor >= x_min && neighbor < x_max {
                        let neighbor_at = (dst_row + neighbor as usize) * 4;
                        super::image_blit::seed_rgb(&mut self.pixels[neighbor_at..neighbor_at + 4], pixel);
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<RgbaFrame> {
        RgbaFrame::from_native_rgba8(self.width, self.height, self.pixels, self.metadata)
            .map(|frame| frame.with_raw_metadata(self.metadata)
                .with_hg_attributes(HgFrameAttributes::new(self.attributes)))
            .map_err(|_| native_state_error("native 681 composed frame construction failed"))
    }
}

pub(super) fn decode_image_frame(bytes: &[u8], id: u32) -> Result<Option<RgbaFrame>> {
    let _timing = super::measure_host_phase(super::HostPhase::Decode);
    if bytes.get(..2) == Some(b"BM") {
        let bitmap = cs2_formats::BitmapImage::decode(bytes)
            .map_err(|_| native_state_error("image manager malformed/unsupported BMP layout"))?;
        return RgbaFrame::from_rgba8(bitmap.width, bitmap.height, bitmap.pixels)
            .map(|frame| Some(frame.with_raw_metadata(FrameMetadata::raster([bitmap.width, bitmap.height]))))
            .map_err(|_| native_state_error("image manager BMP frame construction failed"));
    }
    if bytes.get(..2) == Some(b"\xff\xd8") {
        // 0x5fbae0 does not read its frame argument. Keep native 24-bit
        // metadata until callers such as ordinary 111/364 convert to 32 bits.
        let jpeg = cs2_formats::JpegImage::decode(bytes)
            .map_err(|_| native_state_error("image dispatcher malformed/unsupported JPEG pixels"))?;
        let mut metadata = FrameMetadata::raster([jpeg.metadata.width, jpeg.metadata.height]);
        metadata.bit_depth = 24;
        return RgbaFrame::from_rgba8(jpeg.metadata.width, jpeg.metadata.height, jpeg.pixels)
            .map(|frame| Some(frame.with_raw_metadata(metadata)))
            .map_err(|_| native_state_error("image dispatcher JPEG frame construction failed"));
    }
    let file = HgFile::parse(bytes).map_err(hg_header_parse_error)?;
    decode_parsed_image_frame(bytes, &file, id, None)
}

fn hg_header_parse_error(error: cs2_formats::hg::HgError) -> cs2_script::ScriptError {
    native_state_error_owned(format!("image manager HG header parse failed: {error}"))
}

fn hg_frame_index(file: &HgFile, id: u32) -> Option<usize> {
    if file.signature == *b"HG-2" && file.version as u16 == 0x10 {
        Some(0)
    } else {
        file.frames.iter().position(|frame| frame.id == id)
    }
}

fn decode_parsed_image_frame(
    bytes: &[u8],
    file: &HgFile,
    id: u32,
    inspection: Option<std::result::Result<&HgInspection, &RendererError>>,
) -> Result<Option<RgbaFrame>> {
    let Some(index) = hg_frame_index(file, id) else { return Ok(None); };
    let frame = match inspection {
        Some(Ok(inspection)) => HgFrameDecoder::with_inspection(bytes, file, inspection).decode(index),
        Some(Err(error)) => Err(error.clone()),
        None => RgbaFrame::decode_parsed_hg(bytes, file, AnimationFrameSelection::Index(index)),
    };
    checked_hg_frame(frame).map(Some)
}

fn checked_hg_frame(frame: cs2_renderer::Result<RgbaFrame>) -> Result<RgbaFrame> {
    let frame = frame.map_err(|error| native_state_error_owned(format!("image manager HG frame decode failed: {error}")))?;
    if frame.pixels().len() > MAX_PIXELS {
        return Err(native_state_error("image manager decoded pixels exceed 128 MiB"));
    }
    Ok(frame)
}
