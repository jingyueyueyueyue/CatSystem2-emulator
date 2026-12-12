#[cfg(target_os = "android")]
use super::{RASTER, Raster, RasterStatus, enable, report, set_raster_status};
use std::io::{self, Read};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}, mpsc};
#[cfg(target_os = "android")]
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const PRESSURE_SAMPLE_INTERVAL: Duration = Duration::from_millis(50);
const MAX_SAMPLE_AGE: Duration = Duration::from_millis(500);
const TRIM_INTERVAL: Duration = Duration::from_secs(2);
const TRIM_AT: usize = 16_384;
const RETIRE_AT: usize = 32_768;
const RESUME_BELOW: usize = RETIRE_AT - 4_096;
const RECOVERY_DELAY: Duration = Duration::from_secs(1);
const FAILED_RETRY_DELAY: Duration = Duration::from_secs(2);

#[cfg(target_os = "android")]
struct MemoryRetry;
#[cfg(target_os = "android")]
static RECOVER_AT: MemoryRetry = MemoryRetry;
#[cfg(target_os = "android")]
impl MemoryRetry {
    fn get(&self) -> Option<Instant> { super::with_recovery(|state| state.memory_retry_at) }
    fn set(&self, value: Option<Instant>) { super::with_recovery(|state| state.memory_retry_at = value); }
}

#[derive(Clone, Copy)]
struct MapSample {
    generation: u64,
    started_at: Instant,
    completed_at: Instant,
    maps: Result<usize, io::ErrorKind>,
}

impl MapSample {
    fn fresh_count(self, now: Instant) -> Option<usize> {
        (now.saturating_duration_since(self.started_at) <= MAX_SAMPLE_AGE)
            .then(|| self.maps.ok()).flatten()
    }
}

#[derive(Clone)]
struct Sampler {
    request: mpsc::SyncSender<()>,
    latest: Arc<Mutex<Option<MapSample>>>,
}

impl Sampler {
    fn start(mut read: impl FnMut() -> io::Result<usize> + Send + 'static) -> io::Result<Self> {
        // One pending request coalesces all logic/render/presenter callers.
        // Neither the result lock nor the request queue is held during I/O.
        let (request, receive) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(None));
        let output = latest.clone();
        std::thread::Builder::new().name("cs2-vma-sampler".into()).spawn(move || {
            static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
            let mut next_sample: Option<Instant> = None;
            while receive.recv().is_ok() {
                if let Some(deadline) = next_sample {
                    // This is the sampler thread's pacing delay. Leaving the
                    // one-slot queue full coalesces even unpaced fast-forward
                    // callers without repeatedly waking/draining the worker.
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                }
                let started_at = Instant::now();
                let maps = read().map_err(|error| error.kind());
                let completed_at = Instant::now();
                let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
                let sample = MapSample { generation, started_at, completed_at, maps };
                *output.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sample);
                let interval = if maps.is_ok_and(|count| count >= TRIM_AT) {
                    PRESSURE_SAMPLE_INTERVAL
                } else { SAMPLE_INTERVAL };
                next_sample = Some(completed_at + interval);
                // No maintenance requests means no periodic filesystem work:
                // the next loop waits indefinitely for its first request.
            }
        })?;
        Ok(Self { request, latest })
    }

    fn request_latest(&self) -> Result<Option<MapSample>, ()> {
        match self.request.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => {},
            Err(mpsc::TrySendError::Disconnected(())) => return Err(()),
        }
        Ok(match self.latest.try_lock() {
            Ok(sample) => *sample,
            Err(std::sync::TryLockError::Poisoned(error)) => *error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => None,
        })
    }
}

#[cfg(target_os = "android")]
#[derive(Default)]
struct SamplerControl {
    sampler: Option<Sampler>,
    retry_at: Option<Instant>,
}

#[cfg(target_os = "android")]
fn latest_map_sample() -> Option<MapSample> {
    static SAMPLER: OnceLock<Mutex<SamplerControl>> = OnceLock::new();
    let control = SAMPLER.get_or_init(|| Mutex::new(SamplerControl::default()));
    let mut control = match control.try_lock() {
        Ok(control) => control,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    if let Some(sampler) = &control.sampler {
        match sampler.request_latest() {
            Ok(sample) => return sample,
            Err(()) => {
                control.sampler = None;
                control.retry_at = Some(Instant::now() + FAILED_RETRY_DELAY);
                return None;
            }
        }
    }
    if control.retry_at.is_some_and(|deadline| Instant::now() < deadline) { return None; }
    match Sampler::start(|| std::fs::File::open("/proc/self/maps").and_then(map_count)) {
        Ok(sampler) => {
            let sample = sampler.request_latest().ok().flatten();
            control.sampler = Some(sampler);
            control.retry_at = None;
            sample
        }
        Err(_) => {
            control.retry_at = Some(Instant::now() + FAILED_RETRY_DELAY);
            None
        }
    }
}

#[derive(Default)]
pub(super) struct MemoryMaintenance {
    sampled_generation: Option<u64>,
    trimmed_at: Option<Instant>,
    pub(super) retired: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum MaintenanceAction { None, Trim, Retire }

impl MemoryMaintenance {
    fn observe(&mut self, sample: Option<MapSample>, now: Instant) -> MaintenanceAction {
        let Some(sample) = sample else { return MaintenanceAction::None; };
        if self.sampled_generation == Some(sample.generation) { return MaintenanceAction::None; }
        self.sampled_generation = Some(sample.generation);
        let Some(maps) = sample.fresh_count(now) else { return MaintenanceAction::None; };
        if maps < TRIM_AT { return MaintenanceAction::None; }
        // Newly observed high pressure bypasses the trim cooldown.
        if maps >= RETIRE_AT {
            self.retired = true;
            self.trimmed_at = Some(now);
            return MaintenanceAction::Retire;
        }
        if self.trimmed_at.is_some_and(|at| now.saturating_duration_since(at) < TRIM_INTERVAL) {
            return MaintenanceAction::None;
        }
        self.trimmed_at = Some(now);
        MaintenanceAction::Trim
    }
}

pub(in crate::gpu_raster) fn map_count(mut maps: impl Read) -> io::Result<usize> {
    let mut count = 0;
    let mut buffer = [0; 8192];
    loop {
        let len = maps.read(&mut buffer)?;
        if len == 0 { return Ok(count); }
        count += buffer[..len].iter().filter(|&&byte| byte == b'\n').count();
        if count >= RETIRE_AT { return Ok(count); }
    }
}

#[cfg(target_os = "android")]
pub(crate) fn maintain(at_frame_boundary: bool) {
    let sample = latest_map_sample();
    let Some(retired) = RASTER.try_with_borrow_mut(|slot| {
        if slot.as_mut().is_some_and(|raster| raster.maintain_android_memory(sample)) {
            set_raster_status(RasterStatus::Recovering);
            slot.take();
            return true;
        }
        false
    }) else { return; };
    if retired {
        RECOVER_AT.set(Some(Instant::now() + RECOVERY_DELAY));
    } else if at_frame_boundary {
        recover(sample);
    }
    if RECOVER_AT.get().is_some() { crate::perf_detail::emote_fallback("vma_retired"); }
}

#[cfg(target_os = "android")]
pub(super) fn clear_recovery() { RECOVER_AT.set(None); }

fn recovery_count(sample: Option<MapSample>, deadline: Instant, now: Instant) -> Option<usize> {
    if now < deadline { return None; }
    let sample = sample?;
    // A low result begun before the release grace period cannot authorize
    // allocation, even if its slow I/O completed after retirement.
    if sample.started_at < deadline { return None; }
    sample.fresh_count(now).filter(|&maps| maps < RESUME_BELOW)
}

#[cfg(target_os = "android")]
fn recover(sample: Option<MapSample>) {
    let Some(deadline) = RECOVER_AT.get() else { return; };
    let Some(maps) = recovery_count(sample, deadline, Instant::now()) else { return; };
    if enable() {
        report(&format!("memory_recovery maps={maps} backend=vulkan"));
    } else {
        RECOVER_AT.set(Some(Instant::now() + FAILED_RETRY_DELAY));
        report(&format!("memory_recovery maps={maps} retry=scheduled"));
    }
}

#[cfg(target_os = "android")]
impl Raster {
    pub(super) fn apply_android_cache_budget(&mut self, bytes: usize, severe: bool) {
        let sources = (bytes / 4).min(super::SOURCE_CACHE_BYTES);
        self.native.set_cache_budget(sources, bytes / 2, severe);
        if severe || sources < self.source_cache_budget && self.source_bytes > sources {
            self.bindings.clear();
            while self.source_bytes > sources {
                let Some(source) = self.sources.pop_front() else { break; };
                self.source_bytes -= source.bytes;
            }
        }
        if severe || sources < self.source_cache_budget {
            super::CachedTexture::trim_snapshots(&mut self.sources, if severe { 0 } else { sources / 4 });
        }
        self.source_cache_budget = sources;
        if severe {
            self.discard_plane_output();
            self.discard_atlas();
            self.uploads = Default::default();
            self.trim_android_work_caches(0);
        }
    }

    fn trim_android_work_caches(&mut self, retained_spares: usize) {
        if let Some(effekseer) = &mut self.effekseer { effekseer.trim(); }
        // Published frames lease their buffers independently of these caches.
        self.model_mesh = None;
        self.spares.truncate(retained_spares);
        self.packed_bridge_buffers.trim();
        if let Some(emote) = &mut self.emote { emote.trim_android_caches(); }
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    fn maintain_android_memory(&mut self, sample: Option<MapSample>) -> bool {
        let action = self.memory.observe(sample, Instant::now());
        if action == MaintenanceAction::None { return false; }
        let Some(sample) = sample else { return false; };
        let Ok(maps) = sample.maps else { return false; };
        self.bindings.clear();
        self.native.trim();
        if action == MaintenanceAction::Retire { self.discard_plane_output(); }
        super::CachedTexture::trim_snapshots(&mut self.sources, 0);
        for _ in 0..(self.sources.len() / 2).min(16) {
            if let Some(source) = self.sources.pop_front() { self.source_bytes -= source.bytes; }
        }
        self.trim_android_work_caches(2);
        report(&format!("memory_reclaim maps_sampled={maps} age_us={} retired={}",
            sample.completed_at.elapsed().as_micros(), self.memory.retired));
        if action != MaintenanceAction::Retire { return false; }
        // No second synchronous read after trimming. Retire conservatively
        // while the sampler observes reclamation and published frames release.
        report(&format!("memory_reclaim maps={maps} backend=cpu reason=vma_retired"));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(generation: u64, now: Instant, maps: Result<usize, io::ErrorKind>) -> MapSample {
        MapSample { generation, started_at: now, completed_at: now, maps }
    }

    #[test]
    fn fast_pressure_increases_retire_without_waiting_for_the_trim_cooldown() {
        let now = Instant::now();
        let mut maintenance = MemoryMaintenance::default();
        assert_eq!(maintenance.observe(Some(sample(1, now, Ok(TRIM_AT - 1))), now), MaintenanceAction::None);
        let trim = now + Duration::from_millis(10);
        assert_eq!(maintenance.observe(Some(sample(2, trim, Ok(TRIM_AT))), trim), MaintenanceAction::Trim);
        let high = trim + Duration::from_millis(10);
        assert_eq!(maintenance.observe(Some(sample(3, high, Ok(RETIRE_AT))), high), MaintenanceAction::Retire);
        assert!(maintenance.retired);
        assert_eq!(maintenance.observe(Some(sample(3, high, Ok(RETIRE_AT))), high), MaintenanceAction::None);
    }

    #[test]
    fn recovery_needs_a_fresh_low_sample_started_after_the_release_grace_period() {
        let retired = Instant::now();
        let deadline = retired + RECOVERY_DELAY;
        let now = deadline + Duration::from_millis(20);
        let low = RESUME_BELOW - 1;
        assert_eq!(recovery_count(Some(sample(1, retired, Ok(low))), deadline, now), None);
        let started_early = MapSample { completed_at: now, ..sample(2, retired, Ok(low)) };
        assert_eq!(recovery_count(Some(started_early), deadline, now), None);
        let slow_read = MapSample { completed_at: now + MAX_SAMPLE_AGE,
            ..sample(2, now, Ok(low)) };
        assert_eq!(recovery_count(Some(slow_read), deadline,
            now + MAX_SAMPLE_AGE + Duration::from_nanos(1)), None);
        assert_eq!(recovery_count(Some(sample(3, now, Err(io::ErrorKind::PermissionDenied))), deadline, now), None);
        assert_eq!(recovery_count(Some(sample(4, now, Ok(RESUME_BELOW))), deadline, now), None);
        assert_eq!(recovery_count(Some(sample(5, now, Ok(low))), deadline, now), Some(low));
        assert_eq!(recovery_count(Some(sample(5, now, Ok(low))), deadline, now + MAX_SAMPLE_AGE + Duration::from_nanos(1)), None);
        let retry = now + FAILED_RETRY_DELAY;
        assert_eq!(recovery_count(Some(sample(5, now, Ok(low))), retry, retry), None);
    }

    #[test]
    fn missing_failed_and_stale_samples_do_not_act_as_low_pressure() {
        let now = Instant::now();
        let mut maintenance = MemoryMaintenance::default();
        assert_eq!(maintenance.observe(None, now), MaintenanceAction::None);
        assert_eq!(maintenance.observe(Some(sample(1, now, Err(io::ErrorKind::Other))), now), MaintenanceAction::None);
        assert_eq!(maintenance.observe(Some(sample(2, now, Ok(RETIRE_AT))), now + MAX_SAMPLE_AGE + Duration::from_nanos(1)), MaintenanceAction::None);
        assert!(!maintenance.retired);
    }

    #[test]
    fn a_blocked_sampler_never_blocks_or_grows_the_callers_request_queue() {
        let (started, running) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let sampler = Sampler::start(move || {
            let _ = started.try_send(());
            blocked.recv().map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
            Ok(RETIRE_AT)
        }).unwrap();
        assert!(sampler.request_latest().unwrap().is_none());
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        let result_locked = sampler.latest.lock().unwrap();
        assert!(sampler.request_latest().unwrap().is_none(), "result contention cannot wait on the caller");
        drop(result_locked);
        for _ in 0..1000 { assert!(sampler.request_latest().unwrap().is_none()); }
        assert!(matches!(sampler.request.try_send(()), Err(mpsc::TrySendError::Full(()))));
        release.send(()).unwrap();
        drop(sampler);
        drop(release);
    }

    #[test]
    fn map_count_handles_short_reads_errors_and_the_retirement_bound() {
        struct ShortReads<'a>(&'a [u8]);
        impl Read for ShortReads<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                let len = self.0.len().min(output.len()).min(3);
                output[..len].copy_from_slice(&self.0[..len]);
                self.0 = &self.0[len..];
                Ok(len)
            }
        }
        assert_eq!(map_count(ShortReads(b"a\nbb\nccc\n")).unwrap(), 3);
        struct Failure;
        impl Read for Failure {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Err(io::ErrorKind::PermissionDenied.into()) }
        }
        assert_eq!(map_count(Failure).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let data = vec![b'\n'; RETIRE_AT + 8192];
        assert_eq!(map_count(data.as_slice()).unwrap(), RETIRE_AT);
    }
}
