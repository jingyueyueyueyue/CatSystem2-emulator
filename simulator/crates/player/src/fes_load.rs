//! Immutable ordinary 338 preparation. The owning FES task binds the driver,
//! compatibility rules and host objects only after the material is ready.
use super::{FesTask, LoggingHost, MAX_FES_BYTES, parse_document, recover_position_anchors};
use cs2_runtime::ResourceStamp;
use crate::resource_workers::{self, Priority};
use crate::{HostPhase, measure_host_operation, native_state_error, native_state_error_owned};
use cs2_runtime::{ResourceCandidate, ResourceIndex, RuntimeError};
use cs2_runtime::resource_router::game_patch_manifest::CachedFesSource;
use cs2_script::{FesDocument, FesInterpreter, FesProgram, Result, ScriptError};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 8;
const MAX_CACHED_SCRIPT: usize = 1024 * 1024;
const WAIT_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct Prepared {
    pub(super) source: Arc<CachedFesSource>,
    pub(super) document: Arc<FesDocument>,
    pub(super) interpreter: FesInterpreter,
    cacheable: bool,
}

enum Failure {
    Read(RuntimeError),
    Script(ScriptError),
}

type PrepareResult = std::result::Result<Arc<Prepared>, Failure>;
type Reply = OnceLock<PrepareResult>;

#[derive(Clone)]
pub(super) struct Pending {
    name: Vec<u8>,
    stamp: ResourceStamp,
    reply: Arc<Reply>,
    started: Instant,
}

struct Job {
    index: Arc<ResourceIndex>,
    candidate: ResourceCandidate,
    reply: Weak<Reply>,
}

struct Flight {
    stamp: ResourceStamp,
    reply: Weak<Reply>,
    started: Instant,
}

#[derive(Default)]
pub(super) struct Cache {
    ready: VecDeque<(ResourceStamp, Arc<Prepared>)>,
    in_flight: VecDeque<Flight>,
}

impl Cache {
    fn find(&mut self, version: &ResourceStamp) -> Option<Arc<Prepared>> {
        let slot = self.ready.iter().position(|(stamp, _)| stamp == version)?;
        let entry = self.ready.remove(slot)?;
        let result = entry.1.clone();
        self.ready.push_back(entry);
        Some(result)
    }

    fn remember(&mut self, stamp: ResourceStamp, prepared: Arc<Prepared>) {
        if !prepared.cacheable {
            return;
        }
        self.ready.retain(|(prior, _)| prior != &stamp);
        if self.ready.len() == MAX_ENTRIES {
            self.ready.pop_front();
        }
        self.ready.push_back((stamp, prepared));
    }

    // Only subscribers own a reply. Eviction limits discovery, never the
    // lifetime of a task's pending result or the other owners' deadlines.
    fn subscribe(&mut self, stamp: &ResourceStamp, submit: impl FnOnce(Weak<Reply>) -> bool) -> Option<Arc<Reply>> {
        self.in_flight.retain(|flight| flight.reply.strong_count() != 0 && flight.started.elapsed() < WAIT_LIMIT);
        if let Some(index) = self.in_flight.iter().position(|flight| &flight.stamp == stamp) {
            let flight = self.in_flight.remove(index)?;
            if let Some(reply) = flight.reply.upgrade()
                && reply.get().is_none_or(|result| result.as_ref().is_ok_and(|prepared| prepared.cacheable))
            {
                self.in_flight.push_back(flight);
                return Some(reply);
            }
        }
        let reply = Arc::new(OnceLock::new());
        if !submit(Arc::downgrade(&reply)) { return None; }
        if self.in_flight.len() == MAX_ENTRIES { self.in_flight.pop_front(); }
        self.in_flight.push_back(Flight {
            stamp: stamp.clone(), reply: Arc::downgrade(&reply), started: Instant::now(),
        });
        Some(reply)
    }
}

fn read(index: &ResourceIndex, candidate: &ResourceCandidate) -> PrepareResult {
    let bytes = measure_host_operation(HostPhase::ScriptRead, || index.read_candidate(candidate))
        .map_err(Failure::Read)?;
    let mut document = parse_document(&bytes).map_err(Failure::Script)?;
    recover_position_anchors(&mut document);
    let document_cost = document.sections.iter().map(|section| {
        std::mem::size_of_val(section) + section.header.len()
            + section.lines.iter().map(|line| std::mem::size_of_val(line) + line.bytes.len()).sum::<usize>()
    }).sum::<usize>();
    let interpreter = FesProgram::from_document(&document).and_then(FesInterpreter::new)
        .map_err(|error| Failure::Script(native_state_error_owned(format!("FES program initialization failed: {error:#}"))))?;
    Ok(Arc::new(Prepared {
        cacheable: bytes.len().saturating_add(document_cost) <= MAX_CACHED_SCRIPT,
        source: Arc::new(CachedFesSource::new(bytes)),
        document: Arc::new(document),
        interpreter,
    }))
}

fn run(job: Job) {
    if job.reply.strong_count() == 0 {
        return;
    }
    let result = read(&job.index, &job.candidate);
    if let Some(reply) = job.reply.upgrade() {
        let _ = reply.set(result);
    }
}

impl FesTask {
    pub(super) fn poll_script_load(
        &mut self, host: &mut LoggingHost<'_>, name: &[u8], candidate: &ResourceCandidate,
    ) -> Result<Option<Arc<Prepared>>> {
        if candidate.size > MAX_FES_BYTES as u64 {
            self.script_load = None;
            return Err(native_state_error("FES resource exceeds 64 MiB"));
        }
        let owner = self.id;
        let fallback = |host: &mut LoggingHost<'_>| load_result(host, owner, &read(host.resources, candidate)).map(Some);
        let Some(stamp) = ResourceStamp::observe(candidate) else {
            self.script_load = None;
            return fallback(host);
        };
        if let Some(pending) = self.script_load.take() {
            if pending.name != name {
                return Err(native_state_error("finish pending FES load before changing its name"));
            }
            if pending.stamp != stamp || pending.started.elapsed() >= WAIT_LIMIT {
                return fallback(host);
            }
            if let Some(result) = pending.reply.get() {
                // A retry of this stamp can already be in flight after a failure.
                host.data_services.tasks.fes.script_cache.in_flight
                    .retain(|flight| flight.reply.as_ptr() != Arc::as_ptr(&pending.reply));
                let prepared = load_result(host, owner, result)?;
                host.data_services.tasks.fes.script_cache.remember(stamp, prepared.clone());
                return Ok(Some(prepared));
            }
            self.script_load = Some(pending);
            return Ok(None);
        }
        if let Some(cached) = host.data_services.tasks.fes.script_cache.find(&stamp) {
            return Ok(Some(cached));
        }
        if !host.async_gallery_images() {
            let prepared = load_result(host, owner, &read(host.resources, candidate))?;
            host.data_services.tasks.fes.script_cache.remember(stamp, prepared.clone());
            return Ok(Some(prepared));
        }
        let resources = host.resources;
        let snapshots = &mut host.data_services.material_resources;
        let Some(reply) = host.data_services.tasks.fes.script_cache.subscribe(&stamp, |reply| {
            let index = resources.shared_snapshot(snapshots);
            let job = Job { index, candidate: candidate.clone(), reply };
            resource_workers::submit(Priority::Demand, job, run).is_ok()
        }) else { return fallback(host); };
        self.script_load = Some(Pending { name: name.to_vec(), stamp, reply, started: Instant::now() });
        Ok(None)
    }
}

fn load_result(host: &mut LoggingHost<'_>, owner: u32, result: &PrepareResult) -> Result<Arc<Prepared>> {
    match result {
        Ok(prepared) => Ok(prepared.clone()),
        Err(Failure::Read(error)) => Err(host.fes_task_error(owner, error)),
        Err(Failure::Script(error)) => Err(error.clone()),
    }
}

#[cfg(test)]
#[test]
fn concurrent_script_owners_can_cancel_share_errors_and_retry() -> anyhow::Result<()> {
    use anyhow::Context;

    let scratch = crate::tests::TempDir::new();
    std::fs::write(scratch.0.join("shared.fes"), b"#START\nwait 1\n")?;
    let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("profile"))?;
    player.enable_host_async_images();
    player.with_host(|host| {
        let candidate = host.resources.find("shared.fes").context("FES fixture")?.clone();
        let stamp = ResourceStamp::observe(&candidate).context("fixture version")?;
        let mut tasks = super::FesTaskStore::default();
        let mut task = |id| -> anyhow::Result<FesTask> {
            tasks.register(id, Vec::new(), Default::default())?;
            tasks.slots.remove(&id).and_then(|slot| slot.object).context("registered FES task")
        };
        let mut first = task(91)?;
        let mut second = task(92)?;
        let poll = |task: &mut FesTask, host: &mut LoggingHost<'_>| {
            task.poll_script_load(host, b"shared.fes", &candidate)
        };

        // Hold publication until both owners subscribe without racing a real worker.
        let cancelled = host.data_services.tasks.fes.script_cache.subscribe(&stamp, |_| true)
            .context("initial flight")?;
        let worker = Arc::downgrade(&cancelled);
        assert!(poll(&mut first, host)?.is_none());
        assert!(poll(&mut second, host)?.is_none());
        drop(cancelled);
        assert_eq!(worker.strong_count(), 2);
        first.script_load = None;
        assert_eq!(worker.strong_count(), 1);
        second.script_load = None;
        assert!(worker.upgrade().is_none());

        let failed = host.data_services.tasks.fes.script_cache.subscribe(&stamp, |_| true)
            .context("failure flight")?;
        assert!(poll(&mut first, host)?.is_none());
        assert!(poll(&mut second, host)?.is_none());
        assert!(failed.set(Err(Failure::Read(RuntimeError::Host("read failed".into())))).is_ok());
        let retry = host.data_services.tasks.fes.script_cache.subscribe(&stamp, |_| true)
            .context("retry before the old owners poll")?;
        assert!(!Arc::ptr_eq(&failed, &retry));
        for owner in [&mut first, &mut second] {
            assert!(poll(owner, host).is_err());
            let event = host.observation.events.last().context("owner error")?;
            assert_eq!(event.kind, "task-error");
            assert!(event.detail.contains(&format!("FES task={}", owner.id)));
        }
        assert!(host.data_services.tasks.fes.script_cache.find(&stamp).is_none());
        assert!(poll(&mut first, host)?.is_none());
        assert!(poll(&mut second, host)?.is_none());
        let mut prior_clone = first.clone();
        let index = host.resources.shared_snapshot(&mut host.data_services.material_resources);
        run(Job { index, candidate: candidate.clone(), reply: Arc::downgrade(&retry) });
        let old = poll(&mut prior_clone, host)?.context("cloned task response")?;
        let a = poll(&mut first, host)?.context("first response")?;
        let b = poll(&mut second, host)?.context("second response")?;
        assert!(Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&old, &a));
        let mut interpreter = Arc::unwrap_or_clone(a).interpreter;
        interpreter.return_value = b.interpreter.return_value.wrapping_add(1);
        assert_ne!(interpreter.return_value, b.interpreter.return_value);
        Ok(())
    })
}
