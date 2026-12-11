//! Interactive E-mote scene sampling. The pool owns only CPU work, while the
//! session validates and installs results on its existing render thread.

use super::{PreparedPose, PREPARED, RASTER, REQUIRE_RESIDENT_ATLASES, collect_pose_until_cancelled,
    mesh, own_draws, report, INDEXED_PREP_GEOMETRY_BYTES, MAX_DRAWS, MAX_INDEXED_PREP_POSES};
use cs2_runtime::emote::{CpuPlayer, CpuPlayerRenderState, CpuTextureKey, CpuViewport, EmoteRasterFrame};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering}, mpsc};
use std::time::{Duration, Instant};

const INPUT_BYTES: usize = 8 * 1024 * 1024;
const DISPLAY_BYTES: usize = 128 * 1024 * 1024;
const POSE_TIMEOUT: Duration = Duration::from_secs(2);
const CONGESTION_RETRY: Duration = Duration::from_millis(16);
const FALLBACK_RETRY: Duration = Duration::from_millis(250);
const WARN_AGE: Duration = Duration::from_millis(50);

#[derive(Default)]
struct PoseQuotas {
    input: Arc<AtomicUsize>,
    geometry: Arc<AtomicUsize>,
    display: Arc<AtomicUsize>,
}

struct Reservation {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl Reservation {
    fn acquire(used: &Arc<AtomicUsize>, limit: usize, bytes: usize) -> Option<Self> {
        used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|total| *total <= limit)
        }).ok()?;
        Some(Self { used: Arc::clone(used), bytes })
    }

    fn shrink(&mut self, bytes: usize) {
        if bytes < self.bytes {
            self.used.fetch_sub(self.bytes - bytes, Ordering::Relaxed);
            self.bytes = bytes;
        }
    }

    fn resize(&mut self, limit: usize, bytes: usize) -> bool {
        if bytes <= self.bytes {
            self.shrink(bytes);
            return true;
        }
        let additional = bytes - self.bytes;
        if self.used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(additional).filter(|total| *total <= limit)
        }).is_err() {
            return false;
        }
        self.bytes = bytes;
        true
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

struct Sample {
    tick: u64,
    revision: u64,
    scheduled: Instant,
    player: CpuPlayer,
    viewport: CpuViewport,
    variables: Arc<BTreeMap<String, f64>>,
    state: Arc<CpuPlayerRenderState>,
    _input: Reservation,
}

struct ActorGeometry {
    cache: mesh::GeometryCache,
    reservation: Option<Arc<Reservation>>,
}

impl Default for ActorGeometry {
    fn default() -> Self {
        Self { cache: mesh::GeometryCache::default(), reservation: None }
    }
}

struct Work {
    task: u32,
    generation: u64,
    sample: Arc<Sample>,
    geometry_used: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
    cache: ActorGeometry,
    done: mpsc::Sender<Completion>,
    #[cfg(test)]
    gate: Option<Arc<PoseTestGate>>,
}

#[cfg(test)]
#[derive(Default)]
pub(in crate) struct PoseTestGate {
    pub(in crate) started: AtomicBool,
    pub(in crate) released: AtomicBool,
}

struct Completion {
    task: u32,
    generation: u64,
    cache: ActorGeometry,
    result: WorkResult,
}

enum WorkResult {
    Ready(ReadyPose),
    Congested(Arc<Sample>),
    Retry(Arc<Sample>),
    Unsupported(Arc<CpuPlayerRenderState>),
}

pub(in crate) struct ReadyPose {
    sample: Arc<Sample>,
    pose: PreparedPose,
    atlas: PoseAtlas,
    atlas_keys: Vec<CpuTextureKey>,
    _geometry: Arc<Reservation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoseAtlas {
    Pending,
    Resident,
}

pub(in crate) struct InstalledReadyPose {
    player: usize,
    old_atlas_mode: bool,
    context: super::EmoteContext,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for InstalledReadyPose {
    fn drop(&mut self) {
        let _scope = super::enter_emote_context(&self.context);
        PREPARED.with_borrow_mut(|slots| slots.retain(|pose| pose.player != self.player));
        REQUIRE_RESIDENT_ATLASES.with(|resident| resident.set(self.old_atlas_mode));
    }
}

impl ReadyPose {
    pub(in crate) fn viewport_size(&self) -> [u32; 2] {
        [self.sample.viewport.width, self.sample.viewport.height]
    }

    pub(in crate) fn can_render_without_waiting(&self) -> bool {
        RASTER.try_with_borrow_mut(|slot| {
            let Some(raster) = slot.as_ref() else { return false; };
            let Some(mesh) = raster.emote.as_ref().and_then(|emote| emote.mesh.as_ref()) else { return false; };
            let Some(geometry) = self.pose.indexed.as_ref() else { return false; };
            let alignment = raster.device.limits().min_storage_buffer_offset_alignment as usize / 4;
            let stride = 16usize.next_multiple_of(alignment);
            mesh.submission.can_start_pose(&raster.device, geometry.upload_words(stride))
        }).unwrap_or(false)
    }

    pub(in crate) fn revision(&self) -> u64 {
        self.sample.revision
    }

    pub(in crate) fn sample(&self) -> (&CpuPlayer, &BTreeMap<String, f64>) {
        (&self.sample.player, &self.sample.variables)
    }

    pub(in crate) fn install(&self) -> InstalledReadyPose {
        let mut pose = self.pose.clone();
        // This address is only a same-call lookup on the renderer thread.
        pose.player = &self.sample.player as *const _ as usize;
        let player = pose.player;
        PREPARED.with_borrow_mut(|slots| slots.push(pose));
        let old_atlas_mode = REQUIRE_RESIDENT_ATLASES.with(|resident| resident.replace(true));
        InstalledReadyPose { player, old_atlas_mode, context: super::capture_emote_context(),
            _thread: std::marker::PhantomData }
    }
}

#[derive(Clone)]
struct Pool {
    workers: Arc<[PoseMailbox<Work>]>,
}

const WORKER_IDLE: u8 = 0;
const WORKER_BUSY: u8 = 1;
const WORKER_CLOSED: u8 = 2;

struct PoseMailbox<T> {
    sender: mpsc::SyncSender<T>,
    status: Arc<AtomicU8>,
}

struct PoseInbox<T> {
    receiver: mpsc::Receiver<T>,
    status: Arc<AtomicU8>,
}

impl<T> PoseMailbox<T> {
    fn new() -> (Self, PoseInbox<T>) {
        let (sender, receiver) = mpsc::sync_channel(1);
        let status = Arc::new(AtomicU8::new(WORKER_IDLE));
        (Self { sender, status: Arc::clone(&status) }, PoseInbox { receiver, status })
    }

    fn try_send(&self, work: T) -> std::result::Result<(), mpsc::TrySendError<T>> {
        use mpsc::TrySendError::{Disconnected, Full};
        match self.status.compare_exchange(WORKER_IDLE, WORKER_BUSY, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => self.sender.try_send(work),
            Err(WORKER_CLOSED) => Err(Disconnected(work)),
            Err(_) => Err(Full(work)),
        }
    }
}

impl<T> PoseInbox<T> {
    fn complete(&self) {
        self.status.store(WORKER_IDLE, Ordering::Release);
    }
}

impl<T> Drop for PoseInbox<T> {
    fn drop(&mut self) {
        self.status.store(WORKER_CLOSED, Ordering::Release);
    }
}

#[derive(Default)]
struct PoolState {
    pool: Option<Pool>,
    retry_at: Option<Instant>,
}

impl PoolState {
    fn disconnected(&mut self, pool: &Pool) {
        if self.pool.as_ref().is_none_or(|current| !Arc::ptr_eq(&current.workers, &pool.workers)) { return; }
        self.pool = None;
        self.retry_at = Some(Instant::now() + FALLBACK_RETRY);
    }
}

fn pool_state() -> &'static Mutex<PoolState> {
    static POOL: OnceLock<Mutex<PoolState>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(PoolState::default()))
}

impl Pool {
    fn get() -> Option<Self> {
        let mut state = pool_state().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pool) = &state.pool { return Some(pool.clone()); }
        if state.retry_at.is_some_and(|at| Instant::now() < at) { return None; }
        let pool = {
            let available = std::thread::available_parallelism().map_or(1, |cores| cores.get());
            let limit = pose_worker_count(available, super::prep_worker_limit(), cfg!(target_os = "android"));
            let mut workers = Vec::with_capacity(limit);
            for worker in 0..limit {
                let (mailbox, inbox) = PoseMailbox::<Work>::new();
                if std::thread::Builder::new().name(format!("cs2-emote-{worker}")).spawn(move || {
                    let mut unique = HashSet::new();
                    while let Ok(work) = inbox.receiver.recv() {
                        work.run(worker, &mut unique);
                        unique.clear();
                        if unique.capacity() > 2 * MAX_DRAWS {
                            unique.shrink_to(MAX_DRAWS);
                        }
                        inbox.complete();
                    }
                }).is_ok() {
                    workers.push(mailbox);
                }
            }
            report(&format!("emote_pose_workers workers={}", workers.len()));
            (!workers.is_empty()).then(|| Self { workers: workers.into() })
        };
        state.retry_at = pool.is_none().then(|| Instant::now() + FALLBACK_RETRY);
        state.pool = pool.clone();
        pool
    }

    fn try_send(&self, mut work: Work) -> std::result::Result<(), mpsc::TrySendError<Work>> {
        use mpsc::TrySendError::{Disconnected, Full};
        let mut busy = false;
        // Give the first idle worker the current sample. A busy worker has no
        // backlog. An actor's next sample stays replaceable on the producer.
        for worker in &*self.workers {
            match worker.try_send(work) {
                Ok(()) => return Ok(()),
                Err(Full(pending)) => {
                    work = pending;
                    busy = true;
                }
                Err(Disconnected(pending)) => work = pending,
            }
        }
        Err(if busy { Full(work) } else { Disconnected(work) })
    }

    fn disconnected(&self) {
        let mut state = pool_state().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.disconnected(self);
    }
}

fn pose_worker_count(available: usize, configured: usize, mobile: bool) -> usize {
    // Reserve capacity for the logic/render owners. Sleeping worker mailboxes
    // are filled in order so a light scene only wakes the first worker.
    let reserve = if mobile { 2 } else { 1 };
    configured.min(available.saturating_sub(reserve).clamp(1, 4))
}

impl Work {
    fn run(mut self, worker: usize, unique: &mut HashSet<usize>) {
        #[cfg(test)]
        if let Some(gate) = &self.gate {
            gate.started.store(true, Ordering::Release);
            while !gate.released.load(Ordering::Acquire) && !self.cancelled.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let start = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.evaluate(worker, start, unique)))
            .unwrap_or_else(|_| {
                self.cache = ActorGeometry::default();
                WorkResult::Retry(Arc::clone(&self.sample))
            });
        if !self.cancelled.load(Ordering::Relaxed) {
            let _ = self.done.send(Completion {
                task: self.task,
                generation: self.generation,
                cache: self.cache,
                result,
            });
        }
    }

    fn evaluate(&mut self, worker: usize, start: Instant, unique: &mut HashSet<usize>) -> WorkResult {
        let sample = &self.sample;
        let pose = match collect_pose_until_cancelled(&sample.player, sample.viewport, &sample.variables, true,
            Some(&self.cancelled)) {
            Ok(pose) => pose,
            Err(_) => return WorkResult::Unsupported(Arc::clone(&sample.state)),
        };
        let evaluated = Instant::now();
        if self.cancelled.load(Ordering::Relaxed) || mesh::compatible(&pose.draws).is_err() {
            return WorkResult::Unsupported(Arc::clone(&sample.state));
        }
        // Reserve working space and existing retained data before replacing
        // the previous packet. The old charge can shrink independently.
        let bytes = self.cache.cache.reservation_bytes(&pose.draws);
        if bytes > INDEXED_PREP_GEOMETRY_BYTES {
            return WorkResult::Unsupported(Arc::clone(&sample.state));
        }
        let Some(mut geometry) = Reservation::acquire(&self.geometry_used, INDEXED_PREP_GEOMETRY_BYTES, bytes) else {
            // Drop this actor's retained topology before a retry so a group of
            // busy actors cannot hold the quota while waiting for each other.
            self.cache = ActorGeometry::default();
            return WorkResult::Congested(Arc::clone(sample));
        };
        let indexed = match self.cache.cache.prepare(&pose.draws, sample.viewport) {
            Ok(indexed) => indexed,
            Err(error) => {
                self.cache = ActorGeometry::default();
                report(&format!("emote_pose_fallback task={} reason={error:#}", self.task));
                return WorkResult::Retry(Arc::clone(sample));
            }
        };
        let draws_bytes = pose.draws.iter().map(|draw| {
            size_of::<super::OwnedDraw>() + 64
                + draw.mesh.vertices.capacity() * size_of::<[f64; 4]>()
        }).fold(0usize, usize::saturating_add);
        let mut atlas_keys = Vec::new();
        for index in indexed.active_draws() {
            let texture = pose.draws[index].mesh.texture;
            let Some(key) = texture.key() else { return WorkResult::Unsupported(Arc::clone(&sample.state)); };
            if unique.insert(std::ptr::from_ref(texture) as usize) { atlas_keys.push(key.clone()); }
        }
        let atlas_bytes = atlas_keys.capacity() * size_of::<CpuTextureKey>();
        let prepared = PreparedPose {
            player: 0,
            state: Arc::clone(&sample.state),
            draws: own_draws(pose.draws).into(),
            words: Vec::new(),
            phases: [Duration::ZERO; 2],
            indexed: Some(indexed),
            has_warnings: pose.has_warnings,
        };
        geometry.shrink(self.cache.cache.retained_bytes().saturating_add(draws_bytes).saturating_add(atlas_bytes));
        let geometry = Arc::new(geometry);
        self.cache.reservation = Some(Arc::clone(&geometry));
        if sample.revision != 0 && (sample.tick.is_multiple_of(120) || start.elapsed() > WARN_AGE) {
            report(&format!(
                "emote_pose_ready task={} generation={} tick={} worker={worker} queue_us={} evaluate_us={} geometry_us={} bytes={}",
                self.task, self.generation, sample.tick, start.duration_since(sample.scheduled).as_micros(),
                (evaluated - start).as_micros(), evaluated.elapsed().as_micros(), geometry.bytes,
            ));
        }
        WorkResult::Ready(ReadyPose {
            sample: Arc::clone(sample), pose: prepared, atlas: PoseAtlas::Pending, atlas_keys,
            _geometry: geometry,
        })
    }
}

pub(in crate) enum ScenePose {
    Exact,
    Pending,
    Ready(ReadyPose),
    Reuse(EmoteRasterFrame),
}

struct Displayed {
    sample: Arc<Sample>,
    frame: EmoteRasterFrame,
    uncommitted_source: Option<EmoteRasterFrame>,
    _pixels: Reservation,
}

struct Actor {
    generation: u64,
    context: ScenePoseContext,
    waiting_since: Instant,
    retry_at: Option<Instant>,
    exact_wait: Option<(u64, Instant)>,
    cancelled: Arc<AtomicBool>,
    running: Option<Arc<Sample>>,
    dispatched_at: Option<Instant>,
    pending: Option<Arc<Sample>>,
    ready: Option<ReadyPose>,
    displayed: Option<Displayed>,
    cache: ActorGeometry,
    fallback: Option<PoseFallback>,
    warned_age: bool,
}

struct PoseFallback {
    // A deterministic geometry/input rejection is valid only for that exact
    // input. Diagnostic revisions may be zero with perf tracing disabled.
    state: Option<Arc<CpuPlayerRenderState>>,
    retry_at: Instant,
}

impl PoseFallback {
    fn new(state: Option<Arc<CpuPlayerRenderState>>) -> Self {
        Self { state, retry_at: Instant::now() + FALLBACK_RETRY }
    }

    fn may_retry(&self, changed: bool, now: Instant) -> bool {
        now >= self.retry_at && (self.state.is_none() || changed)
    }
}

impl Actor {
    fn latest(&self) -> Option<&Sample> {
        self.pending.as_deref().or(self.running.as_deref())
            .or(self.ready.as_ref().map(|pose| pose.sample.as_ref()))
            .or(self.displayed.as_ref().map(|pose| pose.sample.as_ref()))
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(in crate) struct PoseScheduler {
    actors: BTreeMap<u32, Actor>,
    quotas: PoseQuotas,
    next_generation: u64,
    next_job: usize,
    pool: Option<Pool>,
    sender: mpsc::Sender<Completion>,
    receiver: mpsc::Receiver<Completion>,
    gpu_has_room: bool,
    needed_atlases: HashSet<usize>,
    #[cfg(test)]
    gate: Option<(u32, Arc<PoseTestGate>)>,
}

impl Default for PoseScheduler {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            actors: BTreeMap::new(), quotas: PoseQuotas::default(), next_generation: 0, next_job: 0,
            pool: None,
            sender, receiver, gpu_has_room: true, needed_atlases: HashSet::new(),
            #[cfg(test)]
            gate: None,
        }
    }
}

impl PoseScheduler {
    pub(in crate) const MAX_ACTORS: usize = MAX_INDEXED_PREP_POSES;

    #[cfg(test)]
    pub(in crate) fn set_gate(&mut self, task: u32, gate: Arc<PoseTestGate>) {
        self.gate = Some((task, gate));
    }

    #[cfg(test)]
    pub(in crate) fn displayed_tick(&self, task: u32) -> Option<u64> {
        Some(self.actors.get(&task)?.displayed.as_ref()?.sample.tick)
    }

    pub(in crate) fn retain(&mut self, tasks: &[u32]) {
        self.actors.retain(|task, _| tasks.contains(task));
        while let Ok(completion) = self.receiver.try_recv() {
            let Some(actor) = self.actors.get_mut(&completion.task) else { continue; };
            if actor.generation != completion.generation { continue; }
            actor.running = None;
            actor.dispatched_at = None;
            actor.cache = completion.cache;
            match completion.result {
                WorkResult::Ready(pose) => actor.ready = Some(pose),
                WorkResult::Congested(sample) => {
                    actor.pending.get_or_insert(sample);
                    actor.retry_at = Some(Instant::now() + CONGESTION_RETRY);
                }
                WorkResult::Retry(sample) => {
                    actor.pending.get_or_insert(sample);
                    actor.fallback = Some(PoseFallback::new(None));
                }
                WorkResult::Unsupported(state) => {
                    report(&format!("emote_pose_fallback task={} reason=unsupported_actor", completion.task));
                    actor.fallback = Some(PoseFallback::new(Some(state)));
                    actor.pending = None;
                }
            }
        }
    }

    pub(in crate) fn cancel(&mut self, task: u32) {
        self.actors.remove(&task);
    }

    pub(in crate) fn request(
        &mut self, task: u32, tick: u64, revision: u64, context: ScenePoseContext, player: &CpuPlayer,
        viewport: CpuViewport, exact: bool,
    ) {
        let Ok(variables) = player.effective_variables() else {
            self.cancel(task);
            return;
        };
        let incompatible = self.actors.get(&task).is_some_and(|actor| {
            actor.context != context || actor.latest().is_some_and(|sample| {
                !sample.state.same_display_context(player, viewport, &variables)
            })
        });
        if incompatible {
            self.cancel(task);
        }
        let actor = self.actors.entry(task).or_insert_with(|| {
            self.next_generation = self.next_generation.wrapping_add(1);
            Actor {
                generation: self.next_generation, context, waiting_since: Instant::now(), retry_at: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                exact_wait: None, running: None, dispatched_at: None, pending: None, ready: None, displayed: None,
                cache: ActorGeometry::default(),
                fallback: None, warned_age: false,
            }
        });
        if let Some(fallback) = &actor.fallback {
            let changed = fallback.state.as_ref().is_none_or(|state| !state.matches(player, viewport, &variables));
            if !fallback.may_retry(changed, Instant::now()) { return; }
            actor.fallback = None;
            actor.retry_at = None;
            actor.waiting_since = Instant::now();
            actor.cancelled.store(true, Ordering::Relaxed);
            actor.cancelled = Arc::new(AtomicBool::new(false));
            if let Some(running) = actor.running.take() { actor.pending.get_or_insert(running); }
            actor.dispatched_at = None;
            self.next_generation = self.next_generation.wrapping_add(1);
            actor.generation = self.next_generation;
        }
        if actor.displayed.take_if(|pose| !pose.frame.is_valid()).is_some() {
            actor.waiting_since = Instant::now();
        }
        if exact {
            if actor.exact_wait.is_none_or(|(previous, _)| previous != tick) {
                actor.exact_wait = Some((tick, Instant::now()));
            }
            // The last composed canvas remains available while an exact
            // capture or feedback scene waits for the requested input.
            let stale = |sample: &Sample| !sample.state.matches(player, viewport, &variables);
            actor.ready.take_if(|pose| stale(&pose.sample));
            actor.displayed.take_if(|pose| stale(&pose.sample));
        } else {
            actor.exact_wait = None;
        }
        if actor.latest().is_some_and(|sample| sample.state.matches(player, viewport, &variables)) {
            return;
        }
        let bytes = player.estimate_draw_snapshot_bytes(&variables).max(size_of::<Sample>());
        if bytes > INPUT_BYTES {
            actor.fallback = Some(PoseFallback::new(Some(Arc::new(player.render_state_snapshot(viewport, &variables)))));
            actor.cancelled.store(true, Ordering::Relaxed);
            actor.running = None;
            actor.dispatched_at = None;
            actor.pending = None;
            report(&format!("emote_pose_fallback task={task} reason=unsupported_actor input_bytes={bytes}"));
            return;
        }
        // Coalescing frees the previous input charge before requesting another.
        actor.pending = None;
        if let Some(input) = Reservation::acquire(&self.quotas.input, INPUT_BYTES, bytes) {
            let variables = Arc::new(variables);
            actor.pending = Some(Arc::new(Sample {
                tick, revision, scheduled: Instant::now(), player: player.snapshot_for_draw(),
                viewport, state: Arc::new(player.render_state_snapshot_shared(viewport, variables.clone())),
                variables, _input: input,
            }));
        }
    }

    pub(in crate) fn dispatch(&mut self, tasks: &[u32]) {
        self.gpu_has_room = tasks.is_empty() || RASTER.try_with_borrow_mut(|slot| {
            slot.as_ref().is_some_and(|raster| raster.emote.as_ref().and_then(|emote| emote.mesh.as_ref())
                .is_some_and(|mesh| {
                    let room = mesh.submission.can_start_batch(&raster.device);
                    if mesh.submission.is_failed() { raster.failed.store(true, Ordering::Relaxed); }
                    room
                }))
        }).unwrap_or(false);
        if self.gpu_has_room {
            self.stage_atlases(tasks);
        } else {
            crate::perf_detail::emote_fallback("queue_busy");
        }
        let count = tasks.len().min(MAX_INDEXED_PREP_POSES);
        if count == 0 { return; }
        if self.pool.is_none() { self.pool = Pool::get(); }
        let Some(pool) = &self.pool else {
            for actor in self.actors.values_mut() {
                actor.fallback.get_or_insert_with(|| PoseFallback::new(None));
            }
            return;
        };
        let mut order = [(u8::MAX, 0); MAX_INDEXED_PREP_POSES];
        for (offset, entry) in order[..count].iter_mut().enumerate() {
            let task = tasks[(self.next_job + offset) % count];
            if let Some(actor) = self.actors.get(&task) {
                *entry = (pose_priority(actor.exact_wait.is_some(), actor.displayed.is_none(),
                    actor.waiting_since.elapsed()), offset);
            }
        }
        order[..count].sort_unstable();
        let first = self.next_job;
        for (_, offset) in order[..count].iter().copied().filter(|&(rank, _)| rank != u8::MAX) {
            let next = (first + offset) % count;
            let task = tasks[next];
            let Some(actor) = self.actors.get_mut(&task) else { continue; };
            if actor.dispatched_at.is_some_and(|start| start.elapsed() >= POSE_TIMEOUT) {
                actor.cancelled.store(true, Ordering::Relaxed);
                self.next_generation = self.next_generation.wrapping_add(1);
                actor.generation = self.next_generation;
                actor.cancelled = Arc::new(AtomicBool::new(false));
                actor.retry_at = Some(Instant::now() + CONGESTION_RETRY);
                actor.dispatched_at = None;
                if let Some(expired) = actor.running.take() {
                    actor.pending.get_or_insert(expired);
                }
            }
            if actor.running.is_some() || actor.fallback.is_some() || actor.retry_at.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            let Some(sample) = actor.pending.take() else { continue; };
            let work = Work {
                task, generation: actor.generation, sample: Arc::clone(&sample),
                geometry_used: Arc::clone(&self.quotas.geometry),
                cancelled: Arc::clone(&actor.cancelled), cache: std::mem::take(&mut actor.cache),
                done: self.sender.clone(),
                #[cfg(test)]
                gate: self.gate.as_ref().filter(|(id, _)| *id == task).map(|(_, gate)| gate.clone()),
            };
            match pool.try_send(work) {
                Ok(()) => {
                    actor.running = Some(sample);
                    actor.dispatched_at = Some(Instant::now());
                    self.next_job = (next + 1) % count;
                }
                Err(mpsc::TrySendError::Full(work)) => {
                    actor.cache = work.cache;
                    actor.pending = Some(sample);
                    self.next_job = next;
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(work)) => {
                    actor.cache = work.cache;
                    actor.pending = Some(sample);
                    actor.fallback = Some(PoseFallback::new(None));
                    pool.disconnected();
                    self.pool = None;
                    break;
                }
            }
        }
    }

    fn stage_atlases(&mut self, tasks: &[u32]) {
        fn warming_model(actor: &Actor) -> Option<&Arc<cs2_runtime::emote::CpuMotionModel>> {
            if actor.ready.is_some() || actor.fallback.is_some() || actor.displayed.is_some() { return None; }
            let model = actor.running.as_ref().or(actor.pending.as_ref())?.player.shared_motion_model();
            // The only texture in the model can be warmed while geometry runs.
            (model.textures.len() == 1).then_some(model)
        }
        let actors = &mut self.actors;
        if !tasks.iter().filter_map(|task| actors.get(task))
            .any(|actor| actor.ready.is_some() || warming_model(actor).is_some())
        {
            return;
        }

        let needed = &mut self.needed_atlases;
        let _ = RASTER.try_with_borrow_mut(|slot| {
            let Some(raster) = slot.as_mut() else { return; };
            let Some(emote) = raster.emote.as_mut() else { return; };
            emote.poll_atlas_upload();
            let start = Instant::now();
            let background = super::mesh::atlas_upload_enabled();
            emote.atlas_upload_window.refresh(start);
            let available = emote.atlas_transfers.allowance(&raster.device,
                emote.atlas_upload_window.scene_remaining, Duration::ZERO);
            let mut remaining = available;
            // Protect every dependency already allocated before admitting any
            // new texture, including dependencies of later scene actors.
            needed.clear();
            for actor in tasks.iter().filter_map(|task| actors.get(task)) {
                if let Some(pose) = &actor.ready {
                    let model = pose.sample.player.shared_motion_model();
                    needed.extend(pose.atlas_keys.iter().filter_map(|key| model.textures.by_key(key))
                        .map(|texture| std::ptr::from_ref(texture) as usize));
                } else if let Some(model) = warming_model(actor)
                    && let Some(texture) = model.textures.values().next()
                {
                    needed.insert(std::ptr::from_ref(texture) as usize);
                }
            }
            emote.begin_atlas_batch();
            for atlas in &mut emote.atlases {
                atlas.used_by_draw = atlas.owner.strong_count() != 0 && needed.contains(&atlas.identity);
            }

            for task in tasks {
                let Some(pose) = actors.get_mut(task).and_then(|actor| actor.ready.as_mut()) else { continue; };
                let model = pose.sample.player.shared_motion_model();
                let mut status = PoseAtlas::Resident;
                for key in &pose.atlas_keys {
                    let Some(texture) = model.textures.by_key(key) else { continue; };
                    if start.elapsed() >= Duration::from_millis(2) {
                        if emote.scene_atlas_tail(model, texture) != 0 { status = PoseAtlas::Pending; }
                        continue;
                    }
                    match emote.stage_scene_atlas(&raster.device, &raster.queue, model, texture, &mut remaining, background) {
                        Ok(Some(false)) => status = PoseAtlas::Pending,
                        Ok(Some(true)) => {}
                        // Unadmitted resources use the existing CPU fallback
                        // under the residency guard.
                        Ok(None) | Err(_) => {
                            status = PoseAtlas::Resident;
                            break;
                        }
                    }
                }
                pose.atlas = status;
            }
            for model in tasks.iter().filter_map(|task| actors.get(task)).filter_map(warming_model) {
                if remaining == 0 || start.elapsed() >= Duration::from_millis(2) { break; }
                let Some(texture) = model.textures.values().next() else { continue; };
                let _ = emote.stage_scene_atlas(&raster.device, &raster.queue, model, texture, &mut remaining, background);
            }
            let bytes = available - remaining;
            if bytes != 0 {
                emote.atlas_upload_window.scene_remaining -= bytes;
                if background {
                    report(&format!("emote_atlas_scene_enqueued_bytes={bytes} stage_us={}", start.elapsed().as_micros()));
                } else {
                    let submitted = super::super::submit_gpu_commands(&raster.queue, []);
                    emote.atlas_transfers.submitted(submitted, bytes);
                    report(&format!("emote_atlas_scene_stage_bytes={bytes} submit_us={}", start.elapsed().as_micros()));
                }
            }
        });
    }

    pub(in crate) fn scene_ready(&self, task: u32) -> bool {
        let Some(actor) = self.actors.get(&task) else { return true; };
        if actor.fallback.is_some() || actor.displayed.as_ref().is_some_and(|pose| pose.frame.is_valid()) {
            return true;
        }
        let resident_ready = actor.ready.as_ref().is_some_and(|pose| pose.atlas != PoseAtlas::Pending);
        if actor.exact_wait.is_some() && self.gpu_has_room && resident_ready {
            return true;
        }
        // A ready first pose blocked only by queue pressure must remain ready
        // for admission on the next retry, rather than timing out to CPU work.
        pose_timeout_fallback(actor.exact_wait.is_some(), resident_ready,
            actor.exact_wait.map_or(actor.waiting_since, |(_, start)| start).elapsed())
    }

    pub(in crate) fn has_displayed(&self, task: u32) -> bool {
        self.actors.get(&task).and_then(|actor| actor.displayed.as_ref())
            .is_some_and(|pose| pose.frame.is_valid())
    }

    pub(in crate) fn can_capture_scene_pose(&self, task: u32) -> bool {
        self.actors.get(&task).is_some_and(|actor| actor.fallback.is_none() && actor.exact_wait.is_none()
            && actor.displayed.as_ref().is_some_and(|pose| pose.frame.is_valid()))
    }

    pub(in crate) fn take_interactive_ready(&mut self, task: u32) -> Option<ReadyPose> {
        let actor = self.actors.get_mut(&task)?;
        if actor.fallback.is_some() || actor.exact_wait.is_some()
            || actor.ready.as_ref().is_none_or(|pose| pose.atlas == PoseAtlas::Pending)
        {
            return None;
        }
        actor.ready.take()
    }

    pub(in crate) fn restore_ready(&mut self, task: u32, pose: ReadyPose) {
        if let Some(actor) = self.actors.get_mut(&task) {
            actor.ready.get_or_insert(pose);
        }
    }

    pub(in crate) fn take_scene_source(&mut self, task: u32) -> Option<EmoteRasterFrame> {
        self.actors.get_mut(&task)?.displayed.as_mut()?.uncommitted_source.take()
    }

    pub(in crate) fn scene_source(&self, task: u32) -> Option<EmoteRasterFrame> {
        self.actors.get(&task)?.displayed.as_ref()?.uncommitted_source.clone()
    }

    pub(in crate) fn acknowledge_scene_source(&mut self, task: u32, source: &EmoteRasterFrame) {
        if let Some(displayed) = self.actors.get_mut(&task).and_then(|actor| actor.displayed.as_mut())
            && displayed.uncommitted_source.as_ref().is_some_and(|pending| pending.shares_pixels(source))
        {
            displayed.uncommitted_source = None;
            displayed._pixels.shrink(displayed.frame.width() as usize * displayed.frame.height() as usize * 4);
        }
    }

    pub(in crate) fn take(&mut self, task: u32, tick: u64) -> ScenePose {
        let Some(actor) = self.actors.get_mut(&task) else { return ScenePose::Exact; };
        if let Some(fallback) = &actor.fallback {
            crate::perf_detail::emote_fallback(if fallback.state.is_some() { "unsupported_pose_input" } else { "pose_worker_retry" });
            return ScenePose::Exact;
        }
        if actor.exact_wait.is_some() && self.gpu_has_room
            && actor.ready.as_ref().is_some_and(|pose| pose.atlas != PoseAtlas::Pending)
        {
            return ScenePose::Ready(actor.ready.take().unwrap());
        }
        if let Some(displayed) = actor.displayed.as_ref().filter(|pose| pose.frame.is_valid()) {
            let age = displayed.sample.scheduled.elapsed();
            let lag = tick.saturating_sub(displayed.sample.tick);
            let changing = actor.running.is_some() || actor.pending.is_some() || actor.ready.is_some();
            crate::perf_detail::emote_scene_pose(false, changing, lag, age);
            // Static input is permitted to stay resident indefinitely.
            if (lag > 2 || age > WARN_AGE) && actor.running.is_some() && !actor.warned_age
                && crate::perf_detail::enabled()
            {
                actor.warned_age = true;
                report(&format!("emote_pose_age task={task} generation={} requested_tick={tick} displayed_tick={} age_us={}",
                    actor.generation, displayed.sample.tick, age.as_micros()));
            }
            return ScenePose::Reuse(displayed.frame.clone());
        }
        let resident_ready = actor.ready.as_ref().is_some_and(|pose| pose.atlas != PoseAtlas::Pending);
        if pose_timeout_fallback(actor.exact_wait.is_some(), resident_ready,
            actor.exact_wait.map_or(actor.waiting_since, |(_, start)| start).elapsed())
        {
            let step = if actor.ready.is_some() { "atlas" } else if actor.exact_wait.is_some() { "exact_pose" } else { "first_pose" };
            report(&format!("emote_pose_timeout task={task} generation={} step={step}", actor.generation));
            let now = Instant::now();
            actor.waiting_since = now;
            if let Some((_, start)) = &mut actor.exact_wait { *start = now; }
            return ScenePose::Exact;
        }
        ScenePose::Pending
    }

    pub(in crate) fn record_render(&mut self, task: u32, tick: u64, pose: ReadyPose,
        frame: &EmoteRasterFrame, uncommitted_source: Option<EmoteRasterFrame>,
    ) {
        let Some(actor) = self.actors.get_mut(&task) else { return; };
        if crate::perf_detail::enabled() {
            crate::perf_detail::emote_scene_pose(true, true, tick.saturating_sub(pose.sample.tick), pose.sample.scheduled.elapsed());
        }
        let mut bytes = frame.width() as usize * frame.height() as usize * 4;
        if let Some(source) = &uncommitted_source
            && !source.shares_pixels(frame)
        {
            bytes = bytes.saturating_add(source.width() as usize * source.height() as usize * 4);
        }
        if let Some(displayed) = &mut actor.displayed {
            if !displayed._pixels.resize(DISPLAY_BYTES, bytes) { return; }
            displayed.sample = pose.sample;
            displayed.frame = frame.clone();
            displayed.uncommitted_source = uncommitted_source;
        } else if let Some(pixels) = Reservation::acquire(&self.quotas.display, DISPLAY_BYTES, bytes) {
            actor.displayed = Some(Displayed { sample: pose.sample, frame: frame.clone(),
                uncommitted_source, _pixels: pixels });
        } else {
            return;
        }
        actor.waiting_since = Instant::now();
        actor.warned_age = false;
        let sample = &actor.displayed.as_ref().unwrap().sample;
        if crate::perf_detail::enabled() && sample.tick.is_multiple_of(120) {
            report(&format!("emote_pose_consumed task={task} generation={} tick={} age_us={}",
                actor.generation, sample.tick, sample.scheduled.elapsed().as_micros()));
        }
    }
}

fn pose_timeout_fallback(exact: bool, resident_ready: bool, elapsed: Duration) -> bool {
    (exact || !resident_ready) && elapsed >= POSE_TIMEOUT
}

fn pose_priority(exact: bool, first_frame: bool, age: Duration) -> u8 {
    if exact { 0 } else if first_frame || age >= WARN_AGE { 1 } else { 2 }
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn interactive_ready_first_pose_survives_pressure_without_a_cpu_timeout() {
        assert!(!pose_timeout_fallback(false, true, POSE_TIMEOUT * 10),
            "a completed resident first pose stays ready until the GPU can admit it");
        assert!(!pose_timeout_fallback(false, false, POSE_TIMEOUT / 2));
        assert!(pose_timeout_fallback(false, false, POSE_TIMEOUT),
            "missing geometry or atlases retain the existing recovery deadline");
        assert!(pose_timeout_fallback(true, true, POSE_TIMEOUT),
            "exact capture keeps its original synchronous recovery contract");
        assert!(!pose_timeout_fallback(true, true, POSE_TIMEOUT / 2));
    }

    #[test]
    fn delayed_pool_disconnect_does_not_evict_a_replacement_worker_pool() {
        let (mailbox, inbox) = PoseMailbox::new();
        drop(inbox);
        let old = Pool { workers: [mailbox].into() };
        let mut state = PoolState { pool: Some(old.clone()), retry_at: None };
        state.disconnected(&old);
        assert!(state.pool.is_none());
        assert!(state.retry_at.is_some());

        let (mailbox, _inbox) = PoseMailbox::new();
        let replacement = Pool { workers: [mailbox].into() };
        state.pool = Some(replacement.clone());
        state.retry_at = None;
        state.disconnected(&old);
        assert!(Arc::ptr_eq(&state.pool.as_ref().unwrap().workers, &replacement.workers));
        assert!(state.retry_at.is_none());

        let transient = PoseFallback::new(None);
        assert!(!transient.may_retry(false, transient.retry_at - Duration::from_millis(1)));
        assert!(transient.may_retry(false, transient.retry_at));
    }

    #[test]
    fn pose_mailboxes_accept_only_one_job_per_worker_and_wake_independently() {
        let (first, first_inbox) = PoseMailbox::new();
        let (second, second_inbox) = PoseMailbox::new();
        first.try_send(10).unwrap();
        assert_eq!(first_inbox.receiver.try_recv().unwrap(), 10);
        assert!(matches!(first.try_send(11), Err(mpsc::TrySendError::Full(11))));

        second.try_send(11).unwrap();
        assert_eq!(second_inbox.receiver.try_recv().unwrap(), 11);
        first_inbox.complete();
        first.try_send(12).unwrap();
        assert_eq!(first_inbox.receiver.try_recv().unwrap(), 12);
        drop(first_inbox);
        assert!(matches!(first.try_send(13), Err(mpsc::TrySendError::Disconnected(13))));
    }

    #[test]
    fn pose_worker_policy_reserves_cores_and_prioritizes_first_and_exact_frames() {
        assert_eq!(pose_worker_count(1, 4, true), 1);
        assert_eq!(pose_worker_count(4, 4, true), 2);
        assert_eq!(pose_worker_count(4, 4, false), 3);
        assert_eq!(pose_worker_count(12, 2, true), 2);
        assert_eq!(pose_worker_count(12, 10, true), 4);
        assert!(pose_priority(true, false, Duration::ZERO) < pose_priority(false, true, Duration::ZERO));
        assert!(pose_priority(false, true, Duration::ZERO) < pose_priority(false, false, Duration::ZERO));
        assert_eq!(pose_priority(false, false, WARN_AGE), pose_priority(false, true, Duration::ZERO));
    }

    #[test]
    fn input_budgets_isolate_parallel_and_alternating_sessions() {
        let first = PoseScheduler::default();
        let second = PoseScheduler::default();
        let (held_sender, held_receiver) = mpsc::channel();
        let mut releases = Vec::new();
        let mut workers = Vec::new();
        for used in [Arc::clone(&first.quotas.input), Arc::clone(&second.quotas.input)] {
            let (release_sender, release_receiver) = mpsc::channel::<()>();
            releases.push(release_sender);
            let held_sender = held_sender.clone();
            workers.push(std::thread::spawn(move || {
                let reservation = Reservation::acquire(&used, INPUT_BYTES, INPUT_BYTES);
                held_sender.send(reservation.is_some()).unwrap();
                let _ = release_receiver.recv();
                drop(reservation);
            }));
        }
        drop(held_sender);
        for _ in 0..2 {
            assert!(held_receiver.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(first.quotas.input.load(Ordering::Relaxed), INPUT_BYTES);
        assert_eq!(second.quotas.input.load(Ordering::Relaxed), INPUT_BYTES);
        assert!(Reservation::acquire(&first.quotas.input, INPUT_BYTES, 1).is_none());
        assert!(Reservation::acquire(&second.quotas.input, INPUT_BYTES, 1).is_none());
        drop(releases);
        for worker in workers { worker.join().unwrap(); }
        assert_eq!(first.quotas.input.load(Ordering::Relaxed), 0);
        assert_eq!(second.quotas.input.load(Ordering::Relaxed), 0);

        for (session, peer) in [(&first, &second), (&second, &first)] {
            let reservation = Reservation::acquire(&session.quotas.input, INPUT_BYTES, INPUT_BYTES).unwrap();
            assert_eq!(session.quotas.input.load(Ordering::Relaxed), INPUT_BYTES);
            assert_eq!(peer.quotas.input.load(Ordering::Relaxed), 0);
            drop(reservation);
            assert_eq!(session.quotas.input.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn display_over_budget_resize_and_drop_are_session_local() {
        let first = PoseScheduler::default();
        let second = PoseScheduler::default();
        let mut displayed = Reservation::acquire(&first.quotas.display, DISPLAY_BYTES, 64).unwrap();
        assert!(Reservation::acquire(&first.quotas.display, DISPLAY_BYTES, DISPLAY_BYTES).is_none());
        assert_eq!(first.quotas.display.load(Ordering::Relaxed), 64);

        let peer = Reservation::acquire(&second.quotas.display, DISPLAY_BYTES, DISPLAY_BYTES).unwrap();
        assert_eq!(second.quotas.display.load(Ordering::Relaxed), DISPLAY_BYTES);
        assert!(!displayed.resize(DISPLAY_BYTES, DISPLAY_BYTES + 1));
        assert_eq!(first.quotas.display.load(Ordering::Relaxed), 64);
        assert!(displayed.resize(DISPLAY_BYTES, 128));
        assert_eq!(first.quotas.display.load(Ordering::Relaxed), 128);
        displayed.shrink(32);
        assert_eq!(first.quotas.display.load(Ordering::Relaxed), 32);
        assert_eq!(second.quotas.display.load(Ordering::Relaxed), DISPLAY_BYTES);
        drop(displayed);
        assert_eq!(first.quotas.display.load(Ordering::Relaxed), 0);
        assert_eq!(second.quotas.display.load(Ordering::Relaxed), DISPLAY_BYTES);
        drop(peer);
        assert_eq!(second.quotas.display.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn late_worker_and_ready_clones_release_the_closed_session_after_reentry() {
        let closed = PoseScheduler::default();
        let old_input = Arc::clone(&closed.quotas.input);
        let old_geometry = Arc::clone(&closed.quotas.geometry);
        let pending = Arc::new(Reservation::acquire(&closed.quotas.input, INPUT_BYTES, 256).unwrap());
        let retry = Arc::clone(&pending);
        let running = Arc::clone(&pending);
        let geometry = Arc::new(Reservation::acquire(
            &closed.quotas.geometry, INDEXED_PREP_GEOMETRY_BYTES, 128,
        ).unwrap());
        let ready = Arc::clone(&geometry);
        let cache = Arc::clone(&geometry);
        let worker_cache = Arc::clone(&geometry);
        let (release_sender, release_receiver) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _running = running;
            let _cache = worker_cache;
            let _ = release_receiver.recv();
        });

        drop(pending);
        drop(retry);
        drop(ready);
        drop(geometry);
        drop(closed);
        assert_eq!(old_input.load(Ordering::Relaxed), 256);
        assert_eq!(old_geometry.load(Ordering::Relaxed), 128);
        drop(cache);
        assert_eq!(old_geometry.load(Ordering::Relaxed), 128);
        assert!(Reservation::acquire(&old_geometry, INDEXED_PREP_GEOMETRY_BYTES,
            INDEXED_PREP_GEOMETRY_BYTES).is_none());

        let reopened = PoseScheduler::default();
        assert!(!Arc::ptr_eq(&old_input, &reopened.quotas.input));
        assert!(!Arc::ptr_eq(&old_geometry, &reopened.quotas.geometry));
        let new_input = Reservation::acquire(&reopened.quotas.input, INPUT_BYTES, INPUT_BYTES).unwrap();
        let new_geometry = Reservation::acquire(
            &reopened.quotas.geometry, INDEXED_PREP_GEOMETRY_BYTES, INDEXED_PREP_GEOMETRY_BYTES,
        ).unwrap();
        let new_display = Reservation::acquire(&reopened.quotas.display, DISPLAY_BYTES, DISPLAY_BYTES).unwrap();
        assert_eq!(old_input.load(Ordering::Relaxed), 256);
        assert_eq!(old_geometry.load(Ordering::Relaxed), 128);

        drop(release_sender);
        worker.join().unwrap();
        assert_eq!(old_input.load(Ordering::Relaxed), 0);
        assert_eq!(old_geometry.load(Ordering::Relaxed), 0);
        assert_eq!(reopened.quotas.input.load(Ordering::Relaxed), INPUT_BYTES);
        assert_eq!(reopened.quotas.geometry.load(Ordering::Relaxed), INDEXED_PREP_GEOMETRY_BYTES);
        assert_eq!(reopened.quotas.display.load(Ordering::Relaxed), DISPLAY_BYTES);
        drop(new_input);
        drop(new_geometry);
        drop(new_display);
        assert_eq!(reopened.quotas.input.load(Ordering::Relaxed), 0);
        assert_eq!(reopened.quotas.geometry.load(Ordering::Relaxed), 0);
        assert_eq!(reopened.quotas.display.load(Ordering::Relaxed), 0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate) struct ScenePoseContext {
    pub(in crate) imports: u32,
    pub(in crate) base_color: u32,
    pub(in crate) color_percentages: Option<[u32; 3]>,
    pub(in crate) blend: cs2_renderer::BlendMode,
}

pub(in crate) fn pose_jobs_available() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        #[cfg(windows)]
        return std::env::var_os("CS2_EMOTE_POSE_JOBS").is_none_or(|value| value != "0");
        #[cfg(target_os = "android")]
        return !super::super::android_property(c"debug.cs2.emote_pose_jobs", |value| value == b"0").unwrap_or(false);
    });
    enabled && mesh::enabled() && RASTER.try_with_borrow_mut(|state| state.as_ref().is_some_and(|raster| {
        if raster.emote.as_ref().and_then(|emote| emote.mesh.as_ref())
            .is_some_and(|mesh| mesh.submission.is_failed())
        {
            raster.failed.store(true, Ordering::Relaxed);
            return false;
        }
        raster.direct_output_enabled() && !raster.failed.load(Ordering::Relaxed)
            && raster.emote.as_ref().is_some_and(|emote| emote.mesh.is_some())
    })).unwrap_or(true)
}
