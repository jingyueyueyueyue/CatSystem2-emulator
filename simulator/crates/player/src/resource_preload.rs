//! Ordinary 434..438's explicit resource queue and cached bytes.
//! Interactive hosts run explicit reads on the bounded resource workers.
//! Offline replay completes the batch synchronously at native 436.
use cs2_runtime::{ResourceCandidate, ResourceIndex, ResourceStamp, RuntimeError, resource_router::ResourceMode};
use cs2_runtime::emote::{CpuMotionModel, EmoteResource};
use cs2_script::{NativeReturn, Result, Vm};
use cs2_runtime::compatibility_policy::{CompatibilityContext, CompatibilityDiagnostic, CompatibilityMode, OptionalOperation};
use std::cell::Cell;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::resource_workers::{self, Priority, Promotion};
use super::{cp932_to_utf8, expand_kcs_format, native_state_error, read_u32};

#[path = "image_predecode.rs"]
mod images;
pub(super) use images::WarmFrame;
#[path = "resource_read_ahead.rs"]
mod read_ahead;
pub(super) use read_ahead::AheadRequest;

const MAX_LIVE: usize = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_MODEL_BYTES: usize = 256 * 1024 * 1024;
const MAX_MODEL_POOL_BYTES: usize = 512 * 1024 * 1024;
const MAX_PACKED_MODEL_BYTES: usize = 32 * 1024 * 1024;
const MAX_MODELS: usize = 4;
const MAX_FES_IMAGES: usize = 48;
const MAX_FES_IMAGE: usize = 16 * 1024 * 1024;
const MAX_FES_IMAGE_BYTES: usize = 64 * 1024 * 1024;

type ExplicitReadResult = Option<Option<PreparedResource>>;

#[derive(Debug, Clone)]
struct ExplicitRead {
    name: String,
    result: Arc<Mutex<ExplicitReadResult>>,
}

struct ExplicitJob {
    reader: Arc<PreloadReader>,
    name: String,
    limit: usize,
    result: Weak<Mutex<ExplicitReadResult>>,
}

fn read_explicit(job: ExplicitJob) {
    if job.result.strong_count() == 0 { return; }
    let resource = job.reader.read(&job.name, job.limit).ok().flatten();
    if let Some(result) = job.result.upgrade() && let Ok(mut slot) = result.lock() {
        *slot = Some(resource);
    }
}

#[derive(Debug, Clone)]
pub(super) struct FesPreloadRequest {
    pub name: String,
    pub owner: u32,
    pub offset: usize,
    pub mode: CompatibilityMode,
}

type FesReadResult = std::result::Result<Option<PreparedResource>, String>;

#[derive(Debug, Clone)]
struct FesImageRead {
    request: FesPreloadRequest,
    result: Arc<Mutex<Option<FesReadResult>>>,
}

#[derive(Debug, Clone, Default)]
struct FesImages {
    queued: VecDeque<FesPreloadRequest>,
    active: Option<FesImageRead>,
    ready: Vec<(PreparedResource, Cell<u64>)>,
    bytes: usize,
    host_budget: Option<usize>,
    clock: Cell<u64>,
    diagnostics: Vec<(u32, CompatibilityDiagnostic)>,
}

impl FesImages {
    fn set_host_budget(&mut self, bytes: usize) {
        let limit = bytes.min(MAX_FES_IMAGE_BYTES);
        self.host_budget = Some(limit);
        while self.bytes > limit && self.evict_oldest() {}
    }

    fn evict_oldest(&mut self) -> bool {
        let Some((index, _)) = self.ready.iter().enumerate().min_by_key(|(_, (_, used))| used.get()) else {
            return false;
        };
        self.bytes -= self.ready.swap_remove(index).0.bytes.capacity();
        true
    }

    fn mark_used(&self, last_used: &Cell<u64>) {
        let now = self.clock.get().saturating_add(1);
        self.clock.set(now);
        last_used.set(now);
    }

    fn cached(&self, name: &str) -> Option<&PreparedResource> {
        self.cached_if(name, PreparedResource::is_current)
    }

    fn cached_if(&self, name: &str, valid: impl Fn(&PreparedResource) -> bool) -> Option<&PreparedResource> {
        let (resource, last_used) = self.ready.iter().find(|(resource, _)|
            resource.name.eq_ignore_ascii_case(name) && valid(resource))?;
        self.mark_used(last_used);
        Some(resource)
    }

    fn insert(&mut self, resource: PreparedResource) {
        let limit = self.host_budget.unwrap_or(MAX_FES_IMAGE_BYTES);
        if resource.bytes.capacity() > limit || limit == 0 { return; }
        if let Some(index) = self.ready.iter().position(|(existing, _)| existing.name.eq_ignore_ascii_case(&resource.name)) {
            self.bytes -= self.ready.swap_remove(index).0.bytes.capacity();
        }
        while self.ready.len() >= MAX_FES_IMAGES || self.bytes + resource.bytes.capacity() > limit {
            if !self.evict_oldest() { return; }
        }
        self.bytes += resource.bytes.capacity();
        let last_used = Cell::new(0);
        self.mark_used(&last_used);
        self.ready.push((resource, last_used));
    }

    fn failure(&mut self, request: &FesPreloadRequest, reason: &str) {
        let mut diagnostic = request.mode.optional_failure(OptionalOperation::FesPreloadCache,
            format!("owner={} resource={:?} cache not primed: {reason}; actual load remains required", request.owner, request.name));
        diagnostic.context = CompatibilityContext { task_kind: Some(34), fes_command: Some("PRELOAD".into()),
            script_offset: Some(request.offset), parameter_count: Some(1), ..Default::default() };
        self.diagnostics.push((request.owner, diagnostic));
    }

    fn service(&mut self, resources: &ResourceIndex, reader: &mut Option<Arc<PreloadReader>>,
        images: &mut images::ImagePredecode, fast_forward: bool) {
        if let Some(read) = &self.active {
            let Some(result) = read.result.try_lock().ok().and_then(|mut slot| slot.take()) else { return; };
            let Some(FesImageRead { request, .. }) = self.active.take() else { return; };
            match result {
                Ok(Some(resource)) if resource.is_current() && resource.bytes.capacity() <= MAX_FES_IMAGE_BYTES => {
                    if !fast_forward && resource.bytes.capacity() <= self.host_budget.unwrap_or(MAX_FES_IMAGE_BYTES) {
                        images.submit_shared(&resource.bytes);
                    }
                    self.insert(resource);
                }
                Ok(_) => self.failure(&request, "resource absent or unavailable within preload budget"),
                Err(error) => self.failure(&request, &error),
            }
        }
        let limit = self.host_budget.unwrap_or(MAX_FES_IMAGE_BYTES).min(MAX_FES_IMAGE);
        if fast_forward || limit == 0 { return; }
        use crate::resource_workers::{Priority, submit};
        let Some(request) = self.queued.pop_front() else { return; };
        let result = Arc::new(Mutex::new(None));
        let job = (PreloadReader::shared(reader, resources), request.name.clone(), limit, Arc::downgrade(&result));
        if submit(Priority::Explicit, job, read_fes_image).is_ok() {
            self.active = Some(FesImageRead { request, result });
        } else {
            self.queued.push_front(request);
        }
    }
}

fn read_fes_image((reader, name, limit, result): (Arc<PreloadReader>, String, usize, Weak<Mutex<Option<FesReadResult>>>)) {
    if result.strong_count() == 0 { return; }
    let resource = (|| {
        let names = reader.resources.category_names(b"image", &name).map_err(|error| error.to_string())?;
        for name in names {
            let resource = reader.read(&name, limit).map_err(|error| error.to_string())?;
            if resource.is_some() { return Ok(resource); }
        }
        Ok(None)
    })();
    if let Some(result) = result.upgrade() && let Ok(mut slot) = result.lock() { *slot = Some(resource); }
}

type ModelResult = std::result::Result<ReadyModel, &'static str>;

#[derive(Debug)]
struct ModelBudget(AtomicUsize, AtomicUsize);
impl Default for ModelBudget {
    fn default() -> Self {
        Self(AtomicUsize::new(0), AtomicUsize::new(MAX_MODEL_POOL_BYTES))
    }
}
impl ModelBudget {
    fn reserve(budget: &Arc<Self>, maximum: usize) -> Option<ModelCharge> {
        let mut used = budget.0.load(Ordering::Acquire);
        loop {
            let allowed = budget.1.load(Ordering::Acquire).saturating_sub(used).min(maximum);
            if allowed == 0 { return None; }
            match budget.0.compare_exchange_weak(used,used+allowed,Ordering::AcqRel,Ordering::Acquire) {
                Ok(_) => return Some(ModelCharge { budget: budget.clone(), bytes: allowed }),
                Err(current) => used = current,
            }
        }
    }
}
#[derive(Debug)]
struct ModelCharge { budget: Arc<ModelBudget>, bytes: usize }
impl Drop for ModelCharge {
    fn drop(&mut self) { self.budget.0.fetch_sub(self.bytes, Ordering::AcqRel); }
}
#[derive(Debug, Clone)]
struct ReadyModel { model: Arc<CpuMotionModel>, _charge: Arc<ModelCharge> }

#[derive(Debug)]
struct ModelInbox {
    receiver: mpsc::Receiver<ModelResult>,
    result: Option<ModelResult>,
}

#[derive(Debug, Clone)]
pub(super) struct ModelSubscription {
    inbox: Arc<Mutex<ModelInbox>>,
    promotion: Promotion,
}

impl ModelSubscription {
    fn poll(&self) -> Option<ModelResult> {
        let mut inbox = match self.inbox.try_lock() {
            Ok(inbox) => inbox,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(_)) => return Some(Err("model-inbox")),
        };
        if inbox.result.is_none() {
            inbox.result = match inbox.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("model-worker-disconnected")),
                Err(mpsc::TryRecvError::Empty) => None,
            };
        }
        inbox.result.clone()
    }

    pub(super) fn poll_model(&self) -> Option<std::result::Result<Arc<CpuMotionModel>, &'static str>> {
        self.poll().map(|result| result.map(|ready| ready.model))
    }
}

#[derive(Debug)]
struct ModelJob {
    bytes: Arc<Vec<u8>>,
    receiver: Weak<Mutex<ModelInbox>>,
    result: mpsc::Sender<ModelResult>,
    budget: Arc<ModelBudget>,
}

#[derive(Debug, Clone)]
struct ModelPreload {
    name: String,
    version: ResourceStamp,
    subscription: ModelSubscription,
    ready: Option<ReadyModel>,
    finished: bool,
}

fn decode_preloaded_model(job: ModelJob) {
    if job.receiver.strong_count() == 0 {
        return;
    }
    let Some(mut charge) = ModelBudget::reserve(&job.budget, MAX_MODEL_BYTES) else {
        let _ = job.result.send(Err("model-pool-budget"));
        return;
    };
    let available = charge.bytes;
    let expanded = job.bytes.get(8..12)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()) as usize)
        .unwrap_or(usize::MAX);
    if expanded > available {
        let _ = job.result.send(Err("expanded-model/pool-budget"));
        return;
    }
    // Cloned preload graphs share this budget across active resource workers.
    let model = EmoteResource::decode(&job.bytes).map_err(|_| "PSZ-decode")
        .and_then(|resource| CpuMotionModel::load_for_preload(&resource, available)
            .map_err(|_| "model-decode/unsupported-or-capacity"));
    let model = model.and_then(|model| {
        let actual = model.estimated_storage_bytes();
        if actual > available { return Err("final-model/pool-budget"); }
        job.budget.0.fetch_sub(available.saturating_sub(actual), Ordering::AcqRel);
        charge.bytes = actual;
        Ok(ReadyModel { model: Arc::new(model), _charge: Arc::new(charge) })
    });
    let _ = job.result.send(model);
}

fn submit_model(
    priority: Priority, name: &str, version: ResourceStamp,
    bytes: &Arc<Vec<u8>>, budget: &Arc<ModelBudget>,
) -> Option<ModelPreload> {
    if bytes.len() > MAX_PACKED_MODEL_BYTES || !bytes.starts_with(b"PSZ\0") {
        return None;
    }
    let expanded = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
    if !(8..=MAX_MODEL_BYTES.min(budget.1.load(Ordering::Acquire))).contains(&expanded) {
        return None;
    }
    let (result, receiver) = mpsc::channel();
    let inbox = Arc::new(Mutex::new(ModelInbox { receiver, result: None }));
    let job = ModelJob {
        bytes: Arc::clone(bytes), receiver: Arc::downgrade(&inbox), result, budget: Arc::clone(budget),
    };
    let promotion = resource_workers::submit_promotable(priority, job, decode_preloaded_model).ok()?;
    let subscription = ModelSubscription { inbox, promotion };
    Some(ModelPreload { name: name.into(), version, subscription, ready: None, finished: false })
}

#[derive(Debug, Clone)]
pub(super) struct SourcedResource {
    pub source: ResourceCandidate,
    pub bytes: Arc<Vec<u8>>,
}

#[derive(Debug)]
pub(super) struct ReadReference {
    source: ResourceCandidate,
    stamp: ResourceStamp,
    bytes: Weak<Vec<u8>>,
}

impl ReadReference {
    fn new(resource: &PreparedResource) -> Self {
        Self { source: resource.source.clone(), stamp: resource.stamp.clone(), bytes: Arc::downgrade(&resource.bytes) }
    }

    fn current_bytes(&self, candidate: &ResourceCandidate, stamp: &ResourceStamp) -> Option<Arc<Vec<u8>>> {
        if candidate != &self.source || stamp != &self.stamp { return None; }
        self.bytes.upgrade()
    }
}

pub(super) enum PreparedRead {
    Published(ReadReference),
    Recent(Weak<PreloadReader>),
}

impl PreparedRead {
    pub(super) fn current_bytes(&self, candidate: &ResourceCandidate, stamp: &ResourceStamp) -> Option<Arc<Vec<u8>>> {
        match self {
            Self::Published(entry) => entry.current_bytes(candidate, stamp),
            Self::Recent(reader) => reader.upgrade()?.lookup(candidate, stamp),
        }
    }
}

// The pool runs one speculative job at a time. Publish a weak reference here
// before returning to it, so even jobs queued before the next host poll can
// reuse a completed read. Only the original budgeted owners retain payloads.
#[derive(Debug)]
pub(super) struct PreloadReader {
    resources: ResourceIndex,
    recent: Mutex<VecDeque<ReadReference>>,
}

impl PreloadReader {
    fn shared(reader: &mut Option<Arc<Self>>, resources: &ResourceIndex) -> Arc<Self> {
        if reader.as_ref().is_some_and(|old| !resources.shares_routing_with(&old.resources)) {
            *reader = None;
        }
        Arc::clone(reader.get_or_insert_with(|| Arc::new(Self {
            resources: resources.clone(), recent: Mutex::default(),
        })))
    }

    fn read(&self, name: &str, limit: usize) -> Result<Option<PreparedResource>> {
        read_optional_reusing(&self.resources, name, limit, Some(self))
    }

    fn lookup(&self, candidate: &ResourceCandidate, stamp: &ResourceStamp) -> Option<Arc<Vec<u8>>> {
        let recent = self.recent.try_lock().ok()?;
        recent.iter().rev().find_map(|entry| entry.current_bytes(candidate, stamp))
    }

    fn remember(&self, resource: &PreparedResource) {
        const MAX_RECENT: usize = MAX_FES_IMAGES + 2 * read_ahead::MAX_AHEAD;
        let Ok(mut recent) = self.recent.try_lock() else { return; };
        if recent.back().is_some_and(|last| last.bytes.as_ptr() == Arc::as_ptr(&resource.bytes)) { return; }
        recent.retain(|entry| entry.bytes.strong_count() != 0 && entry.source != resource.source);
        if recent.len() >= MAX_RECENT { recent.pop_front(); }
        recent.push_back(ReadReference::new(resource));
    }
}

#[derive(Debug, Clone)]
struct PreparedResource {
    resource: SourcedResource,
    name: String,
    stamp: ResourceStamp,
    is_model: bool,
}
impl std::ops::Deref for PreparedResource {
    type Target = SourcedResource;
    fn deref(&self) -> &Self::Target { &self.resource }
}
impl PreparedResource {
    pub(super) fn is_current(&self) -> bool {
        ResourceStamp::observe(&self.source).as_ref() == Some(&self.stamp)
    }

    fn warm_explicit(
        &self, images: &mut images::ImagePredecode, models: &mut VecDeque<ModelPreload>,
        budget: &Arc<ModelBudget>,
    ) {
        images.submit_shared(&self.bytes);
        if self.is_model && !models.iter().any(|model| model.version == self.stamp)
            && let Some(model) = submit_model(Priority::Explicit, &self.name, self.stamp.clone(), &self.bytes, budget)
        {
            if models.len() >= MAX_MODELS { models.pop_front(); }
            models.push_back(model);
        }
    }
}

#[derive(Debug, Clone)]
struct Request {
    name: String,
    priority: i32,
    age: i32,
    attempted: bool,
    scheduled: bool,
    resource: Option<PreparedResource>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ResourcePreloads {
    fast_forward: bool,
    async_enabled: bool,
    explicit_active: bool,
    explicit: Option<ExplicitRead>,
    reader: Option<Arc<PreloadReader>>,
    fes_images: FesImages,
    enabled: Option<bool>,
    requests: Vec<Request>,
    completed_through: i32,
    bytes: usize,
    host_explicit_budget: Option<usize>,
    images: images::ImagePredecode,
    models: VecDeque<ModelPreload>,
    staging_cursor: usize,
    ahead: read_ahead::ReadAhead,
    diagnostics_remaining: u8,
    notes: Vec<String>,
    seen_reasons: Vec<&'static str>,
    previous_stats: (usize, usize, usize, usize, usize),
    model_budget: Arc<ModelBudget>,
}

impl ResourcePreloads {
    pub(super) fn set_host_budgets(&mut self, explicit: usize, fes_images: usize, images: usize, ahead: usize, models: usize) {
        self.host_explicit_budget = Some(explicit.min(MAX_LIVE));
        self.fes_images.set_host_budget(fes_images);
        self.images.set_host_budget(images);
        self.ahead.set_host_budget(ahead);
        let models = models.min(MAX_MODEL_POOL_BYTES);
        let previous = self.model_budget.1.swap(models, Ordering::AcqRel);
        if models < previous {
            // Active demand holds its own subscription and still receives the
            // result even after the optional retention window is removed.
            self.models.retain(|model| Arc::strong_count(&model.subscription.inbox) > 1);
        }
    }

    pub(super) fn enable_async(&mut self) {
        self.async_enabled = true;
        crate::resource_workers::start();
    }

    pub(super) fn preload_fes_image(&mut self, request: FesPreloadRequest, resources: &ResourceIndex) -> bool {
        if !self.async_enabled || request.mode == CompatibilityMode::Strict { return false; }
        if self.fes_images.queued.iter().any(|entry| entry.name.eq_ignore_ascii_case(&request.name))
            || self.fes_images.active.as_ref().is_some_and(|entry| entry.request.name.eq_ignore_ascii_case(&request.name)) {
            return true;
        }
        if self.fes_images.queued.len() >= MAX_FES_IMAGES { self.fes_images.queued.pop_front(); }
        self.fes_images.queued.push_back(request);
        self.fes_images.service(resources, &mut self.reader, &mut self.images, self.fast_forward);
        true
    }

    pub(super) fn drain_fes_preload_diagnostics(&mut self) -> Vec<(u32, CompatibilityDiagnostic)> {
        std::mem::take(&mut self.fes_images.diagnostics)
    }

    fn service_explicit(&mut self, resources: &ResourceIndex) {
        if !self.explicit_active { return; }
        if let Some(read) = &self.explicit {
            let Some(result) = read.result.try_lock().ok().and_then(|mut slot| slot.take()) else { return; };
            if let Some(request) = self.requests.iter_mut().find(|request| request.name == read.name) {
                // The dispatch reservation predates a pressure notification.
                // Let that explicit read complete under its original cap.
                let resource = result.filter(|resource| resource.is_current()
                    && resource.bytes.capacity() <= MAX_LIVE.saturating_sub(self.bytes));
                if let Some(resource) = &resource {
                    self.bytes += resource.bytes.capacity();
                    resource.warm_explicit(&mut self.images, &mut self.models, &self.model_budget);
                }
                request.resource = resource;
                request.attempted = true;
                self.completed_through = request.priority;
            }
            self.explicit = None;
        }
        if self.fast_forward { return; }
        let Some(request) = self.requests.iter().find(|request| request.scheduled && !request.attempted) else {
            self.completed_through = i32::MAX;
            self.explicit_active = false;
            return;
        };
        let result = Arc::new(Mutex::new(None));
        let job = ExplicitJob {
            reader: PreloadReader::shared(&mut self.reader, resources),
            name: request.name.clone(),
            limit: self.host_explicit_budget.unwrap_or(MAX_LIVE).saturating_sub(self.bytes),
            result: Arc::downgrade(&result),
        };
        if crate::resource_workers::submit(crate::resource_workers::Priority::Explicit, job, read_explicit).is_ok() {
            self.explicit = Some(ExplicitRead { name: request.name.clone(), result });
        }
    }

    pub(super) fn set_fast_forward(&mut self, active: bool) {
        self.fast_forward = active;
    }

    pub(crate) fn graph_request_count(&self) -> usize { self.requests.len() }
    pub(super) fn cached(&self, name: &str) -> Option<&[u8]> {
        self.cached_with_source(name).map(|resource| resource.bytes.as_slice())
    }

    /// Only a completed 435/436 request binds a virtual name to its source until 434.
    pub(super) fn explicit_with_source(&self, name: &str) -> Option<&SourcedResource> {
        self.requests.iter().find(|request| request.name.eq_ignore_ascii_case(name))
            .and_then(|request| request.resource.as_ref()).filter(|resource| resource.is_current())
            .map(|resource| &resource.resource)
    }

    pub(super) fn speculative_with_source(&self, name: &str) -> Option<&SourcedResource> {
        self.fes_images.cached(name).or_else(|| self.ahead.cached(name))
            .map(|resource| &resource.resource)
    }

    pub(super) fn speculative_for_open(
        &self, name: &str, candidate: &ResourceCandidate, metadata: &std::fs::Metadata,
    ) -> Option<&SourcedResource> {
        let valid = |resource: &PreparedResource| {
            &resource.source == candidate
                && ResourceStamp::observe_metadata(candidate, metadata).as_ref() == Some(&resource.stamp)
        };
        self.fes_images.cached_if(name, valid)
            .or_else(|| self.ahead.resources().find(|r| r.name.eq_ignore_ascii_case(name) && valid(r)))
            .map(|resource| &resource.resource)
    }

    pub(super) fn cached_with_source(&self, name: &str) -> Option<&SourcedResource> {
        self.explicit_with_source(name).or_else(|| self.speculative_with_source(name))
    }

    pub(super) fn packed_model(&self, source: &ResourceCandidate, version: &ResourceStamp) -> Option<Arc<Vec<u8>>> {
        self.requests.iter().filter_map(|request| request.resource.as_ref())
            .chain(self.ahead.resources())
            .find(|resource| &resource.source == source && &resource.stamp == version)
            .map(|resource| Arc::clone(&resource.bytes))
    }

    #[cfg(test)]
    fn enqueue_model(&mut self, name: &str, version: ResourceStamp, bytes: &Arc<Vec<u8>>) {
        if self.models.iter().any(|model| model.version == version) { return; }
        if let Some(model) = submit_model(Priority::Prefetch, name, version, bytes, &self.model_budget) {
            if self.models.len() >= MAX_MODELS { self.models.pop_front(); }
            self.models.push_back(model);
        }
    }

    fn poll_models(&mut self) {
        for model in &mut self.models {
            if model.finished { continue; }
            let Some(result) = model.subscription.poll() else { continue; };
            model.finished = true;
            match result {
                Ok(ready) => model.ready = Some(ready),
                Err(reason) if self.diagnostics_remaining < 64 => {
                    self.diagnostics_remaining += 1;
                    self.notes.push(format!("prefetch model rejected name={} reason={reason}", model.name));
                }
                Err(_) => {},
            }
        }
    }

    pub(super) fn ready_model(&mut self) -> Option<&Arc<CpuMotionModel>> {
        self.poll_models();
        let count = self.models.len();
        for _ in 0..count {
            let index = self.staging_cursor % count;
            self.staging_cursor = (index + 1) % count;
            if self.models[index].ready.is_some() { return self.models[index].ready.as_ref().map(|ready| &ready.model); }
        }
        None
    }

    pub(super) fn subscribe_model(&self, version: &ResourceStamp) -> Option<ModelSubscription> {
        let model = self.models.iter().find(|model| &model.version == version)?;
        model.subscription.promotion.demand();
        Some(model.subscription.clone())
    }

    pub(super) fn update_prefetch(&mut self, resources: &ResourceIndex,
        requests: &[AheadRequest], boundaries: &[&'static str]) {
        self.service_explicit(resources);
        self.fes_images.service(resources, &mut self.reader, &mut self.images, self.fast_forward);
        self.ahead.update_requests(resources, requests, &mut self.reader);
        self.poll_models();
        // A model held by the current window needs no additional explicit
        // owner. Checking that owner can involve a long queue and a stat.
        self.models.retain(|model|
            self.ahead.resources().any(|resource| resource.is_model && resource.stamp == model.version)
            || self.requests.iter().filter_map(|r| r.resource.as_ref()).any(|resource|
                resource.is_model && resource.stamp == model.version && resource.is_current()));
        // Each source version generates one warm event. Never compare/copy HG3
        // sources again just because another logical frame elapsed.
        for resource in self.ahead.newly_ready().take(2) {
            self.images.submit_shared(&resource.bytes);
            if resource.is_model {
                if self.models.len() >= MAX_MODELS || self.models.iter().any(|model| model.version == resource.stamp) { continue; }
                if let Some(model) = submit_model(Priority::Ahead, &resource.name, resource.stamp.clone(), &resource.bytes, &self.model_budget) {
                    self.models.push_back(model);
                } else if self.diagnostics_remaining < 64 {
                    self.diagnostics_remaining += 1;
                    self.notes.push(format!("prefetch model rejected name={} reason=packed/header/queue-budget",resource.name));
                }
            }
        }
        if self.diagnostics_remaining >= 64 { return; }
        let stats = self.ahead.stats();
        let current = (stats.0, stats.1, stats.2, self.models.len(), self.model_budget.0.load(Ordering::Acquire));
        if current != self.previous_stats && self.diagnostics_remaining < 64 {
            self.previous_stats = current;
            self.diagnostics_remaining += 1;
            self.notes.push(format!("prefetch scan_limit=20 candidates={} ready={} reserved_bytes={} models={} model_bytes={} model_pool_limit={}",
                current.0,current.1,current.2,current.3,current.4,self.model_budget.1.load(Ordering::Acquire)));
        }
        for note in self.ahead.drain_notes() { self.note(note); }
        for reason in boundaries.iter().copied() {
            if !matches!(reason, "block-end" | "command-limit") { self.note(reason); }
        }
    }

    fn note(&mut self, reason: &'static str) {
        if self.diagnostics_remaining >= 64 || self.seen_reasons.contains(&reason) { return; }
        self.diagnostics_remaining += 1;
        self.seen_reasons.push(reason);
        self.notes.push(format!("prefetch reason={reason}; FES scan<=20, KCS stops at first native"));
    }
    pub(super) fn drain_notes(&mut self) -> Vec<String> { std::mem::take(&mut self.notes) }

    pub(super) fn predecode_image(&mut self, bytes: &[u8]) {
        if !self.fast_forward { self.images.submit(bytes); }
    }

    pub(super) fn image_predecode_snapshot(&self) -> Vec<WarmFrame> {
        self.images.snapshot()
    }

    pub(super) fn image_ahead_snapshot(&self) -> Vec<PreparedRead> {
        self.requests.iter().filter_map(|request| request.resource.as_ref()).take(read_ahead::MAX_AHEAD)
            .chain(self.fes_images.ready.iter().map(|(resource, _)| resource))
            .chain(self.ahead.resources()).map(|resource| PreparedRead::Published(ReadReference::new(resource)))
            // A read can finish between demand submission and execution.
            .chain(self.reader.as_ref().map(|reader| PreparedRead::Recent(Arc::downgrade(reader))))
            .collect()
    }

    pub(super) fn take_predecoded_image(&mut self, bytes: &[u8], id: u32) -> Option<cs2_renderer::RgbaFrame> {
        self.images.take(bytes, id)
    }

    pub(super) fn call(
        &mut self, index: u32, args: &[u8], vm: &Vm, resources: &ResourceIndex,
    ) -> Result<NativeReturn> {
        self.initialize(resources)?;
        match index {
            434 => {
                if self.enabled == Some(true) {
                    self.explicit = None;
                    self.explicit_active = false;
                    self.requests.clear();
                    self.images.clear();
                    self.models.clear();
                    self.bytes = 0;
                    self.completed_through = i32::MAX;
                }
                Ok(NativeReturn::Continue)
            }
            435 => {
                // The wrapper formats category before filename, even when
                // caching is disabled. Both are bounded stack buffers.
                let category = formatted(vm, read_u32(args, 4)?)?;
                let name = formatted(vm, read_u32(args, 0)?)?;
                let priority = read_u32(args, 8)? as i32;
                let name = String::from_utf8(cp932_to_utf8(&name))
                    .expect("CP932 conversion emits UTF-8");
                let candidates = resources.category_names(&category, &name)
                    .map_err(|_| native_state_error("native 435 category resolution failed"))?;
                // Registration completes the name without opening it. The
                // batch worker performs the exact per-slot read later.
                let resolved = candidates.first()
                    .ok_or_else(|| native_state_error("native 435 category resolved no names"))?;
                if resolved.encode_utf16().count() >= 260 {
                    return Err(native_state_error("native 435 resolved name exceeds 259 UTF-16 units"));
                }
                if self.enabled == Some(true) {
                    if let Some(existing) = self.requests.iter_mut()
                        .find(|request| request.name.eq_ignore_ascii_case(resolved))
                    {
                        // Re-registration refreshes priority only; the
                        // completed buffer/attempt flag and age remain.
                        existing.priority = priority;
                    } else {
                        if self.requests.len() >= MAX_ENTRIES {
                            return Err(native_state_error("native 435 resource queue exceeds one million entries"));
                        }
                        self.requests.push(Request {
                            name: resolved.clone(), priority, age: priority,
                            attempted: false, scheduled: false, resource: None,
                        });
                    }
                }
                Ok(NativeReturn::Continue)
            }
            436 => {
                if self.enabled == Some(true) {
                    self.ready_model();
                    // The list sort uses +0x218's age, not refreshed
                    // +0x214 priority (0x52ac20..0x52ac2c).
                    self.requests.sort_by_key(|request| request.age);
                    self.completed_through = 0;
                    if self.async_enabled && !self.fast_forward {
                        for request in &mut self.requests { request.scheduled = true; }
                        self.explicit_active = true;
                        self.service_explicit(resources);
                        return Ok(NativeReturn::Continue);
                    }
                    for request in &mut self.requests {
                        if request.attempted { continue; }
                        if self.fast_forward {
                            // Demand loading still resolves the current scene.
                            // Leave speculative reads eligible after Ctrl is released.
                            self.completed_through = request.priority;
                            continue;
                        }
                        let remaining = self.host_explicit_budget.unwrap_or(MAX_LIVE).saturating_sub(self.bytes);
                        // A surviving read-ahead entry can belong to an earlier route.
                        // Bind 436 to the current candidate and reuse only matching bytes.
                        let resource = read_optional_reusing(resources, &request.name, remaining, self.reader.as_deref())?
                            .filter(|resource| resource.bytes.capacity() <= remaining);
                        if let Some(resource) = &resource {
                            self.bytes += resource.bytes.capacity();
                            resource.warm_explicit(&mut self.images, &mut self.models, &self.model_budget);
                        }
                        request.resource = resource;
                        request.attempted = true;
                        self.completed_through = request.priority;
                    }
                    self.completed_through = i32::MAX;
                }
                Ok(NativeReturn::Continue)
            }
            437 => {
                let priority = read_u32(args, 0)? as i32;
                self.service_explicit(resources);
                if self.explicit_active {
                    return Ok(NativeReturn::Value(u32::from(!self.requests.iter()
                        .any(|request| request.scheduled && request.priority <= priority && !request.attempted))));
                }
                Ok(NativeReturn::Value(u32::from(
                    self.enabled != Some(true) || priority <= self.completed_through,
                )))
            }
            438 => {
                if self.enabled == Some(true) {
                    for request in &mut self.requests {
                        request.priority = request.priority.wrapping_sub(1);
                        if request.priority >= 0 { request.age = request.age.wrapping_sub(1); }
                    }
                    let mut reclaimed = 0;
                    self.requests.retain(|request| {
                        if request.priority < 0 {
                            reclaimed += request.resource.as_ref().map_or(0, |resource| resource.bytes.capacity());
                            false
                        } else { true }
                    });
                    self.bytes -= reclaimed;
                    if self.explicit.as_ref().is_some_and(|read| !self.requests.iter()
                        .any(|request| request.name == read.name)) {
                        self.explicit = None;
                    }
                    self.models.retain(|model| self.requests.iter().any(|request| request.name == model.name)
                        || self.ahead.resources().any(|resource| resource.name == model.name));
                    self.completed_through = self.completed_through.wrapping_sub(1);
                }
                Ok(NativeReturn::Continue)
            }
            _ => Err(cs2_script::ScriptError::UnimplementedNativeCall { index }),
        }
    }

    fn initialize(&mut self, resources: &ResourceIndex) -> Result<()> {
        if self.enabled.is_some() { return Ok(()); }
        if let Some(config) = resources.startup_configuration_ref()
            .map_err(|_| native_state_error("resource preload startup configuration failed"))? {
            self.enabled = Some(config.integer(&[b"document", b"ETC", b"cache"], 1) != 0);
            return Ok(());
        }
        self.enabled = Some(true);
        Ok(())
    }
}

fn formatted(vm: &Vm, address: u32) -> Result<Vec<u8>> {
    let expanded = expand_kcs_format(vm, &vm.read_string(address)?, 0)?;
    let bytes = &expanded[..expanded.iter().position(|&byte| byte == 0).unwrap_or(expanded.len())];
    if bytes.len() >= 260 {
        return Err(native_state_error("native 435 filename/category exceeds 259 bytes"));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
fn read_optional(
    resources: &ResourceIndex, name: &str, remaining: usize,
) -> Result<Option<PreparedResource>> {
    read_optional_reusing(resources, name, remaining, None)
}

fn read_optional_reusing(
    resources: &ResourceIndex, name: &str, remaining: usize, reader: Option<&PreloadReader>,
) -> Result<Option<PreparedResource>> {
    let selected = resources.with_open_resource(name, ResourceMode::LooseFirst, |candidate, metadata, read| {
        let stamp = ResourceStamp::observe_metadata(candidate, metadata)?;
        let cached = reader.and_then(|reader| reader.lookup(candidate, &stamp))
            .filter(|bytes| bytes.capacity() <= remaining && bytes.len() as u64 == stamp.payload_size());
        let bytes = match cached {
            Some(bytes) => Ok(Some(bytes)),
            None => read(remaining).map(|bytes| bytes.map(Arc::new)),
        };
        Some((candidate.clone(), stamp, bytes))
    }).map_err(|_| native_state_error("native 436 resource routing failed"))?;
    let Some((candidate, stamp, bytes)) = selected.flatten() else { return Ok(None); };
    match bytes {
        Ok(Some(bytes)) => {
            if ResourceStamp::observe(&candidate).as_ref() != Some(&stamp) { return Ok(None); }
            let resource = PreparedResource {
                resource: SourcedResource { source: candidate, bytes }, name: name.into(), stamp,
                is_model: name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("psz")),
            };
            if let Some(reader) = reader { reader.remember(&resource); }
            Ok(Some(resource))
        }
        Ok(None) | Err(RuntimeError::ResourceNotFound(_)) => Ok(None),
        Err(RuntimeError::Io { source, .. }) if matches!(source.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ) => Ok(None),
        Err(_) => Err(native_state_error("native 436 resource read failed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_reads_recheck_routing_file_version_and_each_budget() -> anyhow::Result<()> {
        use cs2_runtime::resource_router::{ResourceRouter, ResourceSlot};
        let scratch = crate::tests::TempDir::new();
        for directory in ["first", "second"] {
            std::fs::create_dir(scratch.0.join(directory))?;
            std::fs::write(scratch.0.join(directory).join("bg.hg3"), directory.as_bytes())?;
        }
        let router = |directory: &str| {
            let mut router = ResourceRouter::default();
            router.slots[0] = ResourceSlot {
                prefix: "image".encode_utf16().collect(),
                loose_directory: directory.encode_utf16().collect(),
                loose_enabled: true, archive: None,
            };
            router
        };
        let mut resources = ResourceIndex::scan(&scratch.0)?;
        resources.set_resource_router(router("first"))?;
        let mut worker = None;
        let first_index = resources.shared_snapshot(&mut worker);
        assert!(Arc::ptr_eq(&first_index, &resources.shared_snapshot(&mut worker)));
        let mut shared = None;
        let reader = PreloadReader::shared(&mut shared, &resources);
        let first = reader.read("image/bg.hg3", 5)?.unwrap();
        assert!(reader.read("image/bg.hg3", 4)?.is_none());
        let repeated = reader.read("image/bg.hg3", 5)?.unwrap();
        assert!(Arc::ptr_eq(&first.bytes, &repeated.bytes));
        let weak = Arc::downgrade(&first.bytes);
        drop(repeated);
        drop(first);
        assert!(weak.upgrade().is_none(), "the reuse index must not pin encoded bytes");

        let original = reader.read("image/bg.hg3", 16)?.unwrap();
        let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
        player.scan.resources = resources.clone();
        player.with_host(|host| {
            let name = "image/bg.hg3";
            let window = [AheadRequest::Named(name.into())];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while host.data_services.ordinary.cached_resource_with_source(name).is_none() {
                host.data_services.ordinary.update_prefetch(host.resources, &window, &[]);
                anyhow::ensure!(std::time::Instant::now() < deadline, "read-ahead stalled");
                std::thread::yield_now();
            }
            let (_, bytes) = host.read_shared_image_asset(name, false)?.unwrap();
            let prior = host.data_services.ordinary.cached_resource_with_source(name).unwrap();
            assert!(Arc::ptr_eq(&bytes, &prior.bytes));
            Ok(())
        })?;
        player.scan.resources.set_resource_router(router("second"))?;
        player.with_host(|host| {
            let (_, bytes) = host.read_shared_image_asset("image/bg.hg3", false)?.unwrap();
            assert_eq!(bytes.as_slice(), b"second");
            assert_eq!(original.bytes.as_slice(), b"first");
            Ok(())
        })?;
        std::fs::write(scratch.0.join("first/bg.hg3"), b"changed")?;
        let changed = reader.read("image/bg.hg3", 16)?.unwrap();
        assert!(!Arc::ptr_eq(&original.bytes, &changed.bytes));
        assert_eq!(changed.bytes.as_slice(), b"changed");
        resources.set_resource_router(router("second"))?;
        let next_index = resources.shared_snapshot(&mut worker);
        assert!(!Arc::ptr_eq(&first_index, &next_index));
        assert_eq!(first_index.read("image/bg.hg3")?, b"changed");
        assert_eq!(next_index.read("image/bg.hg3")?, b"second");
        assert!(!ResourceIndex::scan(&scratch.0)?.shares_routing_with(&resources));
        let rerouted = PreloadReader::shared(&mut shared, &resources).read("image/bg.hg3", 16)?.unwrap();
        assert_eq!(rerouted.bytes.as_slice(), b"second");
        Ok(())
    }

    #[test]
    fn explicit_async_read_reuses_ahead_bytes_and_accounts_for_them() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        std::fs::write(scratch.0.join("bg.hg3"), b"prepared background")?;
        let resources = ResourceIndex::scan(&scratch.0)?;
        let mut preloads = ResourcePreloads { enabled: Some(true), ..Default::default() };
        preloads.enable_async();
        let window = [AheadRequest::Named("bg.hg3".into())];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        preloads.update_prefetch(&resources, &window, &[]);
        let early_snapshot = preloads.image_ahead_snapshot();
        let ahead = loop {
            preloads.update_prefetch(&resources, &window, &[]);
            if let Some(resource) = preloads.ahead.cached("bg.hg3") {
                let late = early_snapshot.iter().find_map(|read| read.current_bytes(&resource.source, &resource.stamp)).unwrap();
                assert!(Arc::ptr_eq(&late, &resource.bytes));
                break Arc::clone(&resource.bytes);
            }
            assert!(std::time::Instant::now() < deadline, "read-ahead did not complete");
            std::thread::yield_now();
        };
        preloads.requests.push(Request { name: "bg.hg3".into(), priority: 1, age: 1, attempted: false,
            scheduled: false, resource: None });
        let vm = Vm::new();
        preloads.call(436, &[], &vm, &resources)?;
        while preloads.call(437, &1u32.to_le_bytes(), &vm, &resources)? != NativeReturn::Value(1) {
            assert!(std::time::Instant::now() < deadline, "explicit read did not complete");
            std::thread::yield_now();
        }
        preloads.update_prefetch(&resources, &[], &[]);
        let explicit = preloads.requests[0].resource.as_ref().unwrap();
        assert!(Arc::ptr_eq(&explicit.bytes, &ahead));
        assert_eq!(preloads.bytes, ahead.capacity());
        preloads.call(434, &[], &vm, &resources)?;
        assert_eq!(preloads.bytes, 0);
        assert!(preloads.cached("bg.hg3").is_none());
        Ok(())
    }

    #[test]
    fn fes_preload_publishes_encoded_bytes_and_rejects_replaced_sources() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        std::fs::create_dir(scratch.0.join("image"))?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")?;
        let image = scratch.0.join("image/bg.hg3");
        std::fs::write(&image, b"prepared background")?;
        let resources = ResourceIndex::scan(&scratch.0)?;
        let mut preloads = ResourcePreloads::default();
        preloads.enable_async();
        assert!(preloads.preload_fes_image(FesPreloadRequest { name: "bg".into(),
            owner: 1, offset: 10, mode: CompatibilityMode::Tolerant }, &resources));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while preloads.cached("image.int/bg.hg3").is_none() {
            assert!(std::time::Instant::now() < deadline, "FES resource read did not complete");
            preloads.update_prefetch(&resources, &[], &[]);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(preloads.cached("image.int/bg.hg3"), Some(b"prepared background".as_slice()));
        preloads.set_host_budgets(0, 0, 0, 0, 0);
        assert!(preloads.cached("image.int/bg.hg3").is_none());
        let demand = read_optional(&resources, "image.int/bg.hg3", 128)?;
        assert_eq!(demand.as_ref().map(|resource| resource.bytes.as_slice()), Some(b"prepared background".as_slice()));
        std::fs::write(&image, b"changed")?;
        assert!(demand.is_some_and(|resource| !resource.is_current()));
        assert!(preloads.cached("image.int/bg.hg3").is_none());
        Ok(())
    }

    #[test]
    fn explicit_async_read_is_visible_to_437_and_can_be_cancelled() -> anyhow::Result<()> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!("cs2-explicit-preload-{stamp}"));
        std::fs::create_dir_all(&directory)?;
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let directory = Scratch(directory);
        std::fs::write(directory.0.join("bg.hg3"), b"prepared background")?;
        let resources = ResourceIndex::scan(&directory.0)?;
        let mut preloads = ResourcePreloads { enabled: Some(true), ..ResourcePreloads::default() };
        preloads.enable_async();
        preloads.requests.push(Request { name: "bg.hg3".into(), priority: 1, age: 1, attempted: false,
            scheduled: false, resource: None });
        let vm = Vm::new();
        assert_eq!(preloads.call(436, &[], &vm, &resources)?, NativeReturn::Continue);
        preloads.set_host_budgets(0, 0, 0, 0, 0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while preloads.call(437, &1u32.to_le_bytes(), &vm, &resources)? != NativeReturn::Value(1) {
            assert!(std::time::Instant::now() < deadline, "explicit resource read did not complete");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(preloads.cached("bg.hg3"), Some(b"prepared background".as_slice()));
        assert_eq!(preloads.call(434, &[], &vm, &resources)?, NativeReturn::Continue);
        assert!(preloads.cached("bg.hg3").is_none());
        Ok(())
    }

    #[test]
    fn model_preload_keeps_multiple_versions_in_a_bounded_queue() {
        let root = std::env::temp_dir().join(format!("cs2-model-queue-{}", std::process::id()));
        std::fs::write(&root, vec![0; 64]).unwrap();
        let mut bytes = b"PSZ\0".to_vec();
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&16u32.to_le_bytes());
        let bytes = Arc::new(bytes);
        let mut cache = ResourcePreloads::default();
        for i in 0..2 {
            let source = ResourceCandidate { name: format!("model{i}.psz"), size: 16, priority: 0,
                location: cs2_runtime::ResourceLocation::Archive { path: root.clone(), offset: i * 16,
                    size: 16, name_seed: None, payload_key: None } };
            cache.enqueue_model(&source.name, ResourceStamp::observe(&source).unwrap(), &bytes);
        }
        assert_eq!(cache.models.len(), 2, "preparing one model must not discard the next model");
        std::fs::remove_file(root).unwrap();
    }

    #[test]
    fn model_budget_parallel_reservations_never_exceed_aggregate_limit() {
        let budget = Arc::new(ModelBudget::default());
        let (sender,receiver) = mpsc::channel();
        let mut threads = Vec::new();
        for _ in 0..8 {
            let budget = budget.clone(); let sender = sender.clone();
            threads.push(std::thread::spawn(move || {
                sender.send(ModelBudget::reserve(&budget,MAX_MODEL_BYTES)).unwrap();
            }));
        }
        drop(sender);
        let leases = receiver.into_iter().flatten().collect::<Vec<_>>();
        for thread in threads { thread.join().unwrap(); }
        let total = leases.iter().map(|lease|lease.bytes).sum::<usize>();
        assert_eq!(total,MAX_MODEL_POOL_BYTES);
        assert_eq!(budget.0.load(Ordering::Acquire),total);
        drop(leases);
        assert_eq!(budget.0.load(Ordering::Acquire),0);
    }

    #[test]
    fn model_budget_leases_release_only_after_the_last_queue_clone() {
        let budget = Arc::new(ModelBudget::default());
        budget.0.store(1024, Ordering::Release);
        let lease = Arc::new(ModelCharge { budget: budget.clone(), bytes: 1024 });
        let clone = lease.clone();
        drop(lease);
        assert_eq!(budget.0.load(Ordering::Acquire), 1024);
        drop(clone);
        assert_eq!(budget.0.load(Ordering::Acquire), 0);
    }

    #[test]
    fn explicit_cached_bytes_reject_replaced_file_identity() {
        let root = std::env::temp_dir().join(format!("cs2-preload-version-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("resource.bin"), b"old").unwrap();
        let resources = ResourceIndex::scan(&root).unwrap();
        let resource = read_optional(&resources, "resource.bin", 100).unwrap();
        let mut cache = ResourcePreloads::default();
        cache.requests.push(Request { name: "resource.bin".into(), priority: 0, age: 0,
            attempted: true, scheduled: false, resource });
        assert_eq!(cache.cached("resource.bin"), Some(b"old".as_slice()));
        std::fs::write(root.join("resource.bin"), b"new content").unwrap();
        assert!(cache.cached("resource.bin").is_none(), "stale bytes must never be paired with a new model version");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires the local PSZ fixture"]
    fn model_worker_reuses_the_exact_archived_source() -> anyhow::Result<()> {
        let root = std::env::var_os("CS2_EMOTE_FIXTURE_ROOT").unwrap();
        let resources = ResourceIndex::scan_with_name_seed(root, Some(0x0F6BB0AE))?;
        let name = "ca01_l_body_1.psz";
        let candidate = resources.resolve_mode_candidate(&format!("psz.int/{name}"), ResourceMode::LooseFirst)?.unwrap();
        let version = ResourceStamp::observe(candidate).unwrap();
        let packed = Arc::new(resources.read_candidate(candidate)?);
        let mut preloads = ResourcePreloads::default();
        preloads.enqueue_model(name, version.clone(), &packed);
        let first = preloads.subscribe_model(&version).expect("worker accepted the packed model");
        let second = preloads.subscribe_model(&version).expect("second request subscribes to the same preload");
        eprintln!("prefetch fixture packed={} expanded={} limit={}",packed.len(),u32::from_le_bytes(packed[8..12].try_into().unwrap()),MAX_MODEL_BYTES);
        for _ in 0..1000 {
            if preloads.ready_model().is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let model = first.poll_model().expect("worker prepared the registered model").unwrap();
        assert!(Arc::ptr_eq(&model, &second.poll_model().unwrap().unwrap()));
        eprintln!("prefetch fixture resident_estimate={}",model.estimated_storage_bytes());
        assert!(!model.textures.is_empty());
        assert!(model.estimated_storage_bytes() <= MAX_MODEL_BYTES);
        drop(preloads);
        assert!(Arc::ptr_eq(&model, &second.poll_model().unwrap().unwrap()));
        Ok(())
    }

    #[test]
    fn resource_preload_budget_miss_leaves_demand_read_available() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-preload-budget-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("resource.bin"), b"x").unwrap();
        let resources = ResourceIndex::scan(&root).unwrap();
        std::fs::write(root.join("resource.bin"), b"grown").unwrap();

        assert!(read_optional(&resources, "resource.bin", 4).unwrap().is_none());
        assert!(read_optional(&resources, "missing.bin", 5).unwrap().is_none());
        assert_eq!(read_optional(&resources, "resource.bin", 5).unwrap().unwrap().bytes.as_slice(), b"grown");
        assert_eq!(resources.read("resource.bin").unwrap(), b"grown");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
#[test]
#[ignore = "offline measurement of repeated FES reads, without image decoding"]
fn benchmark_repeated_fes_preload() -> anyhow::Result<()> {
    let scratch = crate::tests::TempDir::new();
    std::fs::create_dir(scratch.0.join("image"))?;
    std::fs::write(scratch.0.join("startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
        <document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext>
        <dir>image</dir></int00></INT></document>"#)?;
    const SIZE: usize = 4 * 1024 * 1024;
    std::fs::write(scratch.0.join("image/bg.hg3"), vec![0x79; SIZE])?;
    let resources = ResourceIndex::scan(&scratch.0)?;
    let mut preloads = ResourcePreloads::default();
    preloads.enable_async();
    preloads.set_host_budgets(0, MAX_FES_IMAGE_BYTES, 0, 0, 0);
    let mut previous = Weak::new();
    for sample in 0..34 {
        let started = std::time::Instant::now();
        assert!(preloads.preload_fes_image(FesPreloadRequest {
            name: "bg".into(), owner: 1, offset: sample, mode: CompatibilityMode::Tolerant,
        }, &resources));
        while preloads.fes_images.active.is_some() || !preloads.fes_images.queued.is_empty() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            preloads.update_prefetch(&resources, &[], &[]);
            std::thread::yield_now();
        }
        let elapsed = started.elapsed().as_micros();
        assert!(preloads.drain_fes_preload_diagnostics().is_empty());
        let current = &preloads.fes_images.cached("image.int/bg.hg3").unwrap().bytes;
        assert_eq!(current.len(), SIZE);
        let reused = previous.ptr_eq(&Arc::downgrade(current));
        if sample >= 2 {
            println!("fes_read sample={sample} us={elapsed} reused={reused} bytes={SIZE}");
        }
        previous = Arc::downgrade(current);
    }
    Ok(())
}
