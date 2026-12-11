//! Ordinary 434..438's explicit resource queue and cached bytes.
//! Interactive hosts run explicit reads on the bounded resource workers.
//! Offline replay completes the batch synchronously at native 436.
use cs2_runtime::{ResourceCandidate, ResourceIndex, RuntimeError, resource_router::ResourceMode};
use cs2_runtime::emote::{CpuMotionModel, EmoteArchiveVersion, EmoteResource};
use cs2_script::{NativeReturn, Result, Vm};
use cs2_runtime::compatibility_policy::{CompatibilityContext, CompatibilityDiagnostic, CompatibilityMode, OptionalOperation};
use std::cell::Cell;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{cp932_to_utf8, expand_kcs_format, native_state_error, read_u32};

#[path = "image_predecode.rs"]
mod images;
pub(super) use images::WarmFrame;
#[path = "resource_read_ahead.rs"]
mod read_ahead;
pub(super) use read_ahead::AheadRequest;
pub(crate) use read_ahead::ResourceStamp;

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
    resources: Arc<ResourceIndex>,
    name: String,
    limit: usize,
    result: Weak<Mutex<ExplicitReadResult>>,
}

fn read_explicit(job: ExplicitJob) {
    if job.result.strong_count() == 0 { return; }
    let resource = read_optional(&job.resources, &job.name, job.limit).ok().and_then(|(resource, _)| resource);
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
        let (resource, last_used) = self.ready.iter().find(|(resource, _)|
            resource.name.eq_ignore_ascii_case(name) && resource.is_current())?;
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

    fn service(&mut self, resources: &ResourceIndex, shared_index: &mut Option<Arc<ResourceIndex>>, fast_forward: bool) {
        if let Some(read) = &self.active {
            let Some(result) = read.result.try_lock().ok().and_then(|mut slot| slot.take()) else { return; };
            let Some(FesImageRead { request, .. }) = self.active.take() else { return; };
            match result {
                Ok(Some(resource)) if resource.is_current() && resource.bytes.capacity() <= MAX_FES_IMAGE_BYTES => self.insert(resource),
                Ok(_) => self.failure(&request, "resource absent or unavailable within preload budget"),
                Err(error) => self.failure(&request, &error),
            }
        }
        let limit = self.host_budget.unwrap_or(MAX_FES_IMAGE_BYTES).min(MAX_FES_IMAGE);
        if fast_forward || limit == 0 { return; }
        use crate::resource_workers::{Priority, submit};
        let Some(request) = self.queued.pop_front() else { return; };
        let result = Arc::new(Mutex::new(None));
        let index = shared_index.get_or_insert_with(|| Arc::new(resources.clone()));
        let job = (Arc::clone(index), request.name.clone(), limit, Arc::downgrade(&result));
        if submit(Priority::Explicit, job, read_fes_image).is_ok() {
            self.active = Some(FesImageRead { request, result });
        } else {
            self.queued.push_front(request);
        }
    }
}

fn read_fes_image((resources, name, limit, result): (Arc<ResourceIndex>, String, usize, Weak<Mutex<Option<FesReadResult>>>)) {
    if result.strong_count() == 0 { return; }
    let resource = (|| {
        let names = resources.category_names(b"image", &name).map_err(|error| error.to_string())?;
        for name in names {
            let (resource, _) = read_optional(&resources, &name, limit).map_err(|error| error.to_string())?;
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
    demanded: Arc<AtomicBool>,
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
    bytes: Vec<u8>,
    receiver: Weak<Mutex<ModelInbox>>,
    demanded: Arc<AtomicBool>,
    result: mpsc::Sender<ModelResult>,
    budget: Arc<ModelBudget>,
}

#[derive(Debug, Clone)]
struct ModelPreload {
    name: String,
    version: EmoteArchiveVersion,
    subscription: ModelSubscription,
    ready: Option<ReadyModel>,
    finished: bool,
}

#[derive(Debug, Clone)]
struct ModelWorker {
    jobs: Arc<Mutex<VecDeque<ModelJob>>>,
    wake: mpsc::SyncSender<()>,
}

fn next_model_job(jobs: &mut VecDeque<ModelJob>) -> Option<ModelJob> {
    let first_demanded = jobs.iter().position(|job| {
        job.demanded.load(Ordering::Acquire) && job.receiver.strong_count() != 0
    });
    jobs.remove(first_demanded.unwrap_or(0))
}

fn start_model_worker() -> Option<ModelWorker> {
    let (wake, events) = mpsc::sync_channel(1);
    let jobs = Arc::new(Mutex::new(VecDeque::new()));
    let pending = Arc::clone(&jobs);
    std::thread::Builder::new().name("cs2-model-preload".into())
        .spawn(move || {
            while events.recv().is_ok() {
                loop {
                    let job = pending.lock().ok().and_then(|mut jobs| next_model_job(&mut jobs));
                    let Some(job) = job else { break };
                    decode_preloaded_model(job);
                }
            }
        }).ok()?;
    Some(ModelWorker { jobs, wake })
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
    // Compare-exchange reservations remain bounded even if a cloned
    // preload graph owns a separately started background worker.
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
    worker: &mut Option<ModelWorker>, name: &str,
    version: EmoteArchiveVersion, bytes: &[u8], budget: &Arc<ModelBudget>,
) -> Option<ModelPreload> {
    if bytes.len() > MAX_PACKED_MODEL_BYTES || !bytes.starts_with(b"PSZ\0") {
        return None;
    }
    let expanded = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
    if !(8..=MAX_MODEL_BYTES.min(budget.1.load(Ordering::Acquire))).contains(&expanded) {
        return None;
    }
    if worker.is_none() {
        *worker = start_model_worker();
    }
    let (result, receiver) = mpsc::channel();
    let subscription = ModelSubscription {
        inbox: Arc::new(Mutex::new(ModelInbox { receiver, result: None })),
        demanded: Arc::new(AtomicBool::new(false)),
    };
    let job = ModelJob {
        bytes: bytes.to_vec(), receiver: Arc::downgrade(&subscription.inbox),
        demanded: subscription.demanded.clone(), result, budget: budget.clone(),
    };
    let queue = worker.as_ref()?;
    {
        let mut jobs = queue.jobs.try_lock().ok()?;
        if jobs.len() >= MAX_MODELS { return None; }
        jobs.push_back(job);
    }
    match queue.wake.try_send(()) {
        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {
            Some(ModelPreload { name: name.into(), version, subscription, ready: None, finished: false })
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            *worker = None;
            None
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct SourcedResource {
    pub source: ResourceCandidate,
    pub bytes: Arc<Vec<u8>>,
}

pub(super) struct PreparedRead {
    source: ResourceCandidate,
    stamp: read_ahead::ResourceStamp,
    bytes: Weak<Vec<u8>>,
}

impl PreparedRead {
    pub(super) fn current_bytes(&self, candidate: &ResourceCandidate, stamp: &ResourceStamp) -> Option<Arc<Vec<u8>>> {
        if candidate != &self.source || stamp != &self.stamp { return None; }
        self.bytes.upgrade()
    }
}

#[derive(Debug, Clone)]
struct PreparedResource {
    resource: SourcedResource,
    name: String,
    stamp: read_ahead::ResourceStamp,
    version: Option<EmoteArchiveVersion>,
}
impl std::ops::Deref for PreparedResource {
    type Target = SourcedResource;
    fn deref(&self) -> &Self::Target { &self.resource }
}
impl PreparedResource {
    pub(super) fn is_current(&self) -> bool {
        read_ahead::ResourceStamp::observe(&self.source).as_ref() == Some(&self.stamp)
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
    explicit_index: Option<Arc<ResourceIndex>>,
    fes_images: FesImages,
    enabled: Option<bool>,
    requests: Vec<Request>,
    completed_through: i32,
    bytes: usize,
    host_explicit_budget: Option<usize>,
    images: images::ImagePredecode,
    model_worker: Option<ModelWorker>,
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
        self.fes_images.service(resources, &mut self.explicit_index, self.fast_forward);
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
                    self.images.submit_shared(&resource.bytes);
                    if let Some(version) = resource.version.clone()
                        && !self.models.iter().any(|model| model.version == version)
                        && let Some(model) = submit_model(&mut self.model_worker, &request.name, version, &resource.bytes, &self.model_budget)
                    {
                        if self.models.len() >= MAX_MODELS { self.models.pop_front(); }
                        self.models.push_back(model);
                    }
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
        let index = self.explicit_index.get_or_insert_with(|| Arc::new(resources.clone()));
        let job = ExplicitJob {
            resources: Arc::clone(index),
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

    pub(super) fn cached_with_source(&self, name: &str) -> Option<&SourcedResource> {
        self.requests.iter().find(|request| request.name.eq_ignore_ascii_case(name))
            .and_then(|request| request.resource.as_ref()).filter(|resource| resource.is_current())
            .or_else(|| self.fes_images.cached(name))
            .or_else(|| self.ahead.cached(name)).map(|resource| &resource.resource)
    }

    #[cfg(test)]
    fn enqueue_model(&mut self, name: &str, version: EmoteArchiveVersion, bytes: &[u8]) {
        if self.models.iter().any(|model| model.version == version) { return; }
        if let Some(model) = submit_model(&mut self.model_worker, name, version, bytes, &self.model_budget) {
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

    pub(super) fn subscribe_model(&self, version: &EmoteArchiveVersion) -> Option<ModelSubscription> {
        let model = self.models.iter().find(|model| &model.version == version)?;
        model.subscription.demanded.store(true, Ordering::Release);
        Some(model.subscription.clone())
    }

    pub(super) fn update_prefetch(&mut self, resources: &ResourceIndex,
        requests: &[AheadRequest], boundaries: &[&'static str]) {
        self.service_explicit(resources);
        self.fes_images.service(resources, &mut self.explicit_index, self.fast_forward);
        self.ahead.update_requests(resources, requests);
        self.poll_models();
        self.models.retain(|model|
            self.requests.iter().filter_map(|r| r.resource.as_ref()).any(|resource|
                resource.version.as_ref() == Some(&model.version) && resource.is_current())
            || self.ahead.resources().any(|resource| resource.version.as_ref() == Some(&model.version)));
        // Each source version generates one warm event. Never compare/copy HG3
        // sources again just because another logical frame elapsed.
        for resource in self.ahead.newly_ready().take(2) {
            self.images.submit_shared(&resource.bytes);
            if let Some(version) = resource.version.clone() {
                if self.models.len() >= MAX_MODELS || self.models.iter().any(|model| model.version == version) { continue; }
                if let Some(model) = submit_model(&mut self.model_worker, &resource.name, version, &resource.bytes, &self.model_budget) {
                    self.models.push_back(model);
                } else if self.diagnostics_remaining < 64 {
                    self.diagnostics_remaining += 1;
                    self.notes.push(format!("prefetch model rejected name={} reason=packed/header/queue-budget",resource.name));
                }
            }
        }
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
        self.requests.iter().filter_map(|request| request.resource.as_ref()).take(20)
            .chain(self.fes_images.ready.iter().map(|(resource, _)| resource))
            .chain(self.ahead.resources()).map(|resource| PreparedRead {
            source: resource.source.clone(),
            stamp: resource.stamp.clone(),
            bytes: Arc::downgrade(&resource.bytes),
        }).collect()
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
                        let (resource, version) = if let Some(prepared) = self.ahead.cached(&request.name) {
                            if prepared.bytes.capacity() <= remaining {
                                (Some(prepared.clone()), prepared.version.clone())
                            } else { (None,None) }
                        } else { read_optional(resources, &request.name, remaining)? };
                        let total = self.bytes + resource.as_ref().map_or(0, |resource| resource.bytes.capacity());
                        if let Some(resource) = &resource {
                            self.images.submit_shared(&resource.bytes);
                            if let Some(version) = version
                                && !self.models.iter().any(|model| model.version == version)
                                && let Some(model) = submit_model(&mut self.model_worker, &request.name, version, &resource.bytes, &self.model_budget) {
                                if self.models.len() >= MAX_MODELS { self.models.pop_front(); }
                                self.models.push_back(model);
                            }
                        }
                        request.resource = resource;
                        request.attempted = true;
                        self.bytes = total;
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

fn read_optional(
    resources: &ResourceIndex, name: &str, remaining: usize,
) -> Result<(Option<PreparedResource>, Option<EmoteArchiveVersion>)> {
    let Some(((candidate, stamp), bytes)) = resources.read_mode_bounded_observed(
        name, ResourceMode::LooseFirst, remaining, |candidate, metadata| {
            ResourceStamp::observe_metadata(candidate, metadata).map(|stamp| (candidate.clone(), stamp))
        },
    )
        .map_err(|_| native_state_error("native 436 resource routing failed"))? else { return Ok((None, None)); };
    match bytes {
        Ok(bytes) => {
            if ResourceStamp::observe(&candidate).as_ref() != Some(&stamp) { return Ok((None, None)); }
            let version = name.rsplit_once('.').filter(|(_, ext)| ext.eq_ignore_ascii_case("psz"))
                .map(|_| stamp.clone());
            Ok((bytes.map(|bytes| PreparedResource { resource: SourcedResource { source: candidate, bytes: Arc::new(bytes) }, name: name.into(), stamp,
                version: version.clone() }), version))
        }
        Err(RuntimeError::ResourceNotFound(_)) => Ok((None, None)),
        Err(RuntimeError::Io { source, .. }) if matches!(source.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ) => Ok((None, None)),
        Err(_) => Err(native_state_error("native 436 resource read failed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (demand, _) = read_optional(&resources, "image.int/bg.hg3", 128)?;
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
    fn demanded_model_moves_ahead_of_queued_speculation() {
        let mut jobs = VecDeque::new();
        let mut listeners = Vec::new();
        let mut demand_flags = Vec::new();
        for marker in [1, 2, 3] {
            let (result, receiver) = mpsc::channel();
            let inbox = Arc::new(Mutex::new(ModelInbox { receiver, result: None }));
            let demanded = Arc::new(AtomicBool::new(false));
            jobs.push_back(ModelJob {
                bytes: vec![marker],
                receiver: Arc::downgrade(&inbox),
                demanded: Arc::clone(&demanded),
                result,
                budget: Arc::new(ModelBudget::default()),
            });
            listeners.push(inbox);
            demand_flags.push(demanded);
        }
        demand_flags[1].store(true, Ordering::Release);
        demand_flags[2].store(true, Ordering::Release);
        drop(listeners.pop());
        assert_eq!(next_model_job(&mut jobs).unwrap().bytes, [2]);
        assert_eq!(next_model_job(&mut jobs).unwrap().bytes, [1]);
        assert_eq!(next_model_job(&mut jobs).unwrap().bytes, [3]);
        assert!(next_model_job(&mut jobs).is_none());
    }

    #[test]
    fn model_preload_keeps_multiple_versions_in_a_bounded_queue() {
        let root = std::env::temp_dir().join(format!("cs2-model-queue-{}", std::process::id()));
        std::fs::write(&root, vec![0; 64]).unwrap();
        let mut bytes = b"PSZ\0".to_vec();
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&16u32.to_le_bytes());
        let mut cache = ResourcePreloads::default();
        for i in 0..2 {
            let source = ResourceCandidate { name: format!("model{i}.psz"), size: 16, priority: 0,
                location: cs2_runtime::ResourceLocation::Archive { path: root.clone(), offset: i * 16,
                    size: 16, name_seed: None, payload_key: None } };
            cache.enqueue_model(&source.name, EmoteArchiveVersion::observe(&source).unwrap(), &bytes);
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
        let resource = read_optional(&resources, "resource.bin", 100).unwrap().0;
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
        let version = EmoteArchiveVersion::observe(candidate).unwrap();
        let packed = resources.read_candidate(candidate)?;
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

        assert!(read_optional(&resources, "resource.bin", 4).unwrap().0.is_none());
        assert!(read_optional(&resources, "missing.bin", 5).unwrap().0.is_none());
        assert_eq!(read_optional(&resources, "resource.bin", 5).unwrap().0.unwrap().bytes.as_slice(), b"grown");
        assert_eq!(resources.read("resource.bin").unwrap(), b"grown");
        std::fs::remove_dir_all(root).unwrap();
    }
}
