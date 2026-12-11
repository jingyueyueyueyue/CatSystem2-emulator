//! Immutable ordinary 338 preparation. The owning FES task binds the driver,
//! compatibility rules and host objects only after the material is ready.
use super::{FesTask, LoggingHost, MAX_FES_BYTES, parse_document, recover_position_anchors};
use crate::resource_preload::ResourceStamp;
use crate::resource_workers::{self, Priority};
use crate::{HostPhase, measure_host_operation, native_state_error, native_state_error_owned};
use cs2_runtime::{ResourceCandidate, ResourceIndex, RuntimeError};
use cs2_script::{FesDocument, FesInterpreter, FesProgram, Result, ScriptError};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 8;
const MAX_CACHED_SCRIPT: usize = 1024 * 1024;
const WAIT_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct Prepared {
    pub(super) bytes: Arc<Vec<u8>>,
    pub(super) document: Arc<FesDocument>,
    pub(super) interpreter: FesInterpreter,
    cacheable: bool,
}

enum Failure {
    Read(RuntimeError),
    Script(ScriptError),
}

type PrepareResult = std::result::Result<Prepared, Failure>;
type Reply = Mutex<Option<PrepareResult>>;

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

#[derive(Default)]
pub(super) struct Cache(VecDeque<(ResourceStamp, Arc<Prepared>)>);

impl Cache {
    fn find(&mut self, version: &ResourceStamp) -> Option<Arc<Prepared>> {
        let slot = self.0.iter().position(|(stamp, _)| stamp == version)?;
        let entry = self.0.remove(slot)?;
        let result = entry.1.clone();
        self.0.push_back(entry);
        Some(result)
    }

    fn remember(&mut self, stamp: ResourceStamp, prepared: Arc<Prepared>) {
        if !prepared.cacheable {
            return;
        }
        self.0.retain(|(prior, _)| prior != &stamp);
        if self.0.len() == MAX_ENTRIES {
            self.0.pop_front();
        }
        self.0.push_back((stamp, prepared));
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
    Ok(Prepared {
        cacheable: bytes.len().saturating_add(document_cost) <= MAX_CACHED_SCRIPT,
        bytes: Arc::new(bytes),
        document: Arc::new(document),
        interpreter,
    })
}

fn run(job: Job) {
    if job.reply.strong_count() == 0 {
        return;
    }
    let result = read(&job.index, &job.candidate);
    if let Some(reply) = job.reply.upgrade() {
        *reply.lock().unwrap_or_else(|error| error.into_inner()) = Some(result);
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
        let fallback = |host: &mut LoggingHost<'_>| load_result(host, owner, read(host.resources, candidate)).map(Some);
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
            let result = pending.reply.lock().unwrap_or_else(|error| error.into_inner()).take();
            if let Some(result) = result {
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
            let prepared = load_result(host, owner, read(host.resources, candidate))?;
            host.data_services.tasks.fes.script_cache.remember(stamp, prepared.clone());
            return Ok(Some(prepared));
        }
        let reply = Arc::new(Mutex::new(None));
        let index = host.data_services.sound_async.resources
            .get_or_insert_with(|| Arc::new(host.resources.clone())).clone();
        let job = Job { index, candidate: candidate.clone(), reply: Arc::downgrade(&reply) };
        if resource_workers::submit(Priority::Demand, job, run).is_err() {
            return fallback(host);
        }
        self.script_load = Some(Pending { name: name.to_vec(), stamp, reply, started: Instant::now() });
        Ok(None)
    }
}

fn load_result(host: &mut LoggingHost<'_>, owner: u32, result: PrepareResult) -> Result<Arc<Prepared>> {
    match result {
        Ok(prepared) => Ok(Arc::new(prepared)),
        Err(Failure::Read(error)) => Err(host.fes_task_error(owner, error)),
        Err(Failure::Script(error)) => Err(error),
    }
}
