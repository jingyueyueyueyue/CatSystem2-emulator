//! Image material demand preparation. Jobs own immutable resource snapshots only;
//! the original invocation alone publishes handles, cache entries and layers.
use super::*;
use crate::resource_preload::{PreparedRead, WarmFrame};
use cs2_runtime::graph_serde::{Deserialize, Serialize};
use cs2_runtime::{ResourceIndex, ResourceLocation, ResourceStamp, resource_router::ResourceMode};
use std::{path::PathBuf, sync::{Mutex, Weak, atomic::{AtomicUsize, Ordering}}, time::{Duration, Instant}};

#[cfg(test)]
use std::sync::mpsc;

const MAX_PENDING: usize = 16;
const MAX_SOURCE: usize = 128 * 1024 * 1024;
const MAX_DECODED: usize = 256 * 1024 * 1024;
const MAX_JOB: usize = MAX_SOURCE + MAX_DECODED;
const MAX_POOL: usize = MAX_JOB * 2;
const TIMEOUT: Duration = Duration::from_secs(30);
static USED: AtomicUsize = AtomicUsize::new(0);
static POOL_BUDGET: AtomicUsize = AtomicUsize::new(MAX_POOL);

#[cfg(target_os = "android")]
pub(super) fn set_pool_budget(bytes: usize) {
    // A single demand job can hold previously decoded assets and still need
    // scratch for its next frame. Let that maximum-sized job make progress.
    POOL_BUDGET.store(bytes.clamp(MAX_JOB + MAX_DECODED, MAX_POOL), Ordering::Release);
}

struct Charge(usize);
impl Charge {
    fn reserve(bytes: usize) -> Option<Self> {
        USED.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |used| used.checked_add(bytes).filter(|&next| next <= POOL_BUDGET.load(Ordering::Acquire)))
            .ok().map(|_| Self(bytes))
    }
    fn keep(&mut self, mut stage: Charge, bytes: usize) {
        USED.fetch_sub(stage.0 - bytes, Ordering::AcqRel);
        stage.0 = 0;
        self.0 += bytes;
    }
}
impl Drop for Charge { fn drop(&mut self) { USED.fetch_sub(self.0, Ordering::AcqRel); } }

#[derive(Debug)]
enum PrepareError { Resource(cs2_script::ScriptError), Contended }
type PrepareResult<T> = std::result::Result<T, PrepareError>;
impl From<cs2_script::ScriptError> for PrepareError {
    fn from(error: cs2_script::ScriptError) -> Self { Self::Resource(error) }
}
#[cfg(test)]
impl From<PrepareError> for cs2_script::ScriptError {
    fn from(error: PrepareError) -> Self {
        match error { PrepareError::Resource(error) => error, PrepareError::Contended => native_state_error("test preparation budget unavailable") }
    }
}

#[derive(PartialEq, Eq)]
enum AssetState { Probed, Loaded, LivePreload }

struct Asset {
    name: String,
    source: Option<(ResourceCandidate, ResourceStamp)>,
    state: AssetState,
    bytes: Option<Arc<Vec<u8>>>,
    frames: BTreeMap<u32, Result<Option<RgbaFrame>>>,
    animated: Option<Arc<animation_frames::Source>>,
}
pub(super) struct Ready {
    pub(super) name: Option<(String, u32)>,
    pub(super) raw: Option<RawFrame>,
    pub(super) list: Option<ImageList>,
    pub(super) records: Option<ImageRecordDestination>,
    assets: Vec<Asset>,
    pub(super) aliases: Option<cs2_formats::animation_alias::AnimationAliases>,
    pub(super) configuration: Option<(bool, usize)>,
    setup: Option<(ResourceCandidate, Option<ResourceStamp>)>,
    pub(super) read_us: u128,
    pub(super) decode_us: u128,
    pub(super) wall_us: u128,
    pub(super) source_bytes: usize,
    pub(super) decoded_bytes: usize,
    pub(super) warm_hits: usize,
    _charge: Charge,
}
pub(super) struct RawFrame {
    pub(super) bytes: Arc<Vec<u8>>,
    pub(super) id: u32,
    pub(super) decoded: Result<Option<RgbaFrame>>,
}
impl Ready {
    pub(super) fn prefer_live_preloads(&mut self, contains: impl Fn(&str) -> bool) {
        // Route name and existence queries through the live cache. A frame
        // prepared from its exact allocation is still usable at commit.
        for asset in &mut self.assets {
            if contains(&asset.name) { asset.state = AssetState::LivePreload; }
        }
    }

    pub(super) fn asset(&self, name: &str, raw: bool) -> Option<Option<(String, Arc<Vec<u8>>)>> {
        self.assets.iter().find(|asset| asset.state == AssetState::Loaded && asset.name.eq_ignore_ascii_case(name)).map(|asset|
            asset.bytes.as_ref().filter(|bytes| raw || !bytes.is_empty()).map(|bytes|
                (asset.source.as_ref().map_or_else(|| name.to_owned(), |(source, _)| source.name.clone()), bytes.clone())))
    }
    pub(super) fn exists(&self, name: &str) -> Option<bool> {
        self.assets.iter().find(|asset| asset.state != AssetState::LivePreload && asset.name.eq_ignore_ascii_case(name))
            .map(|asset| asset.source.is_some())
    }
    pub(super) fn frame(&self, bytes: &[u8], id: u32) -> Option<Result<Option<RgbaFrame>>> {
        // Ready::asset lends clones of these retained immutable allocations.
        // Exact slice identity proves the matching decode without rescanning
        // a potentially large encoded HG for every animation frame. A copied
        // slice safely falls back to the normal decoder instead of guessing.
        self.assets.iter().find_map(|asset| {
            let source = asset.bytes.as_ref()?;
            if !std::ptr::eq(source.as_slice(), bytes) { return None; }
            asset.frames.get(&id).cloned()
        })
    }
    pub(super) fn animated_source(&self, bytes: &[u8]) -> Option<Arc<animation_frames::Source>> {
        self.assets.iter().find_map(|asset| {
            let source = asset.bytes.as_ref()?;
            if !std::ptr::eq(source.as_slice(), bytes) { return None; }
            asset.animated.clone()
        })
    }
    fn validate(&self, resources: &ResourceIndex) -> Result<()> {
        for asset in &self.assets {
            let current = resources.with_open_resource(&asset.name, ResourceMode::LooseFirst, |source, metadata, _| {
                ResourceStamp::observe_metadata(source, metadata).map(|stamp| (source.clone(), stamp))
                    .ok_or_else(|| native_state_error("image material source version unavailable during publication"))
            }).map_err(|_| native_state_error("image material source routing changed"))?.transpose()?;
            if current != asset.source { return Err(native_state_error("image material source changed during preparation")); }
        }
        if let Some((source, version)) = &self.setup
            && ResourceStamp::observe(source) != *version {
            return Err(native_state_error("image material setup.xml changed during preparation"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(super) enum Operation { Resource, Wrapper, Preload, Raw, List, Records }

impl Operation {
    fn native(self) -> u32 {
        match self {
            Self::Resource => 710,
            Self::Wrapper => 460,
            Self::Preload => 681,
            Self::Raw => 364,
            Self::List => 111,
            Self::Records => 703,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(in crate) struct PendingSnapshot {
    operation: Operation,
    name: String,
    pc: usize,
    raw: Option<RawSnapshot>,
    list: Option<ImageList>,
    records: Option<ImageRecordDestination>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct RawSnapshot {
    handle: u32,
    id: u32,
    // The ordinary object snapshot already carries bytes for live handles.
    detached: Option<DetachedBytes>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct DetachedBytes(#[serde(with = "cs2_runtime::object_graph::wire_bytes")] Vec<u8>);

struct RawRequest { handle: u32, bytes: Arc<Vec<u8>>, id: u32 }

#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(super) struct ImageList {
    pub(super) names: Vec<(String, u32)>,
    pub(super) failure: Option<ListFailure>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(super) enum ListFailure { NameLength, Category }

impl ListFailure {
    pub(super) fn error(self) -> cs2_script::ScriptError {
        match self {
            Self::NameLength => native_state_error("native 111 image name exceeds 259 bytes"),
            Self::Category => native_state_error("native 111 image category resolution failed"),
        }
    }
}

pub(super) const MAX_LIST_PREPARATION: usize = 64;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(crate) struct ImageRecordDestination {
    pub(crate) base: u32,
    pub(crate) count: usize,
    pub(crate) portable: bool,
    pub(crate) narrow_compatibility: bool,
    pub(crate) wide_compatibility: bool,
    pub(crate) wide: bool,
}

struct Request {
    operation: Operation,
    name: String,
    raw: Option<RawRequest>,
    list: Option<ImageList>,
    records: Option<ImageRecordDestination>,
    projection_frame: Option<u32>,
    save_root: PathBuf,
    aliases: Option<cs2_formats::animation_alias::AnimationAliases>,
    initialized: bool,
    cached: std::collections::BTreeSet<String>,
    warm: Vec<WarmFrame>,
    ahead: Vec<PreparedRead>,
}
type Slot = Mutex<Option<Result<Option<Ready>>>>;
struct Pending { started: Instant, request: Arc<Request>, submitted: bool, slot: Arc<Slot> }
struct Job { resources: Arc<ResourceIndex>, request: Arc<Request>, slot: Weak<Slot>,
    #[cfg(test)] gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
}
#[derive(Default)]
pub(super) struct Loads {
    pending: BTreeMap<u32, Pending>,
    #[cfg(test)] pub(super) gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
}
impl Loads {
    #[cfg(test)]
    pub(super) fn result_ready(&self, owner: u32) -> bool {
        self.pending.get(&owner).is_some_and(|pending| pending.slot.try_lock().ok().is_some_and(|slot| slot.is_some()))
    }
    #[cfg(test)]
    pub(super) fn expire(&mut self, owner: u32) { self.pending.get_mut(&owner).unwrap().started = Instant::now() - TIMEOUT; }
    pub(super) fn owners(&self) -> impl Iterator<Item = u32> + '_ { self.pending.keys().copied() }
    pub(super) fn cancel(&mut self, owner: u32) { self.pending.remove(&owner); }
    pub(super) fn saved(&self, owner: u32, operation: Operation) -> bool {
        self.pending.get(&owner).is_some_and(|pending| pending.request.operation == operation)
    }
    pub(super) fn begin(&mut self, owner: u32, operation: Operation, name: String, save_root: PathBuf,
        aliases: Option<cs2_formats::animation_alias::AnimationAliases>, initialized: bool,
        cached: std::collections::BTreeSet<String>, warm: Vec<WarmFrame>, ahead: Vec<PreparedRead>) -> Result<()> {
        self.insert(owner, Request { operation, name, raw: None, list: None, records: None, projection_frame: None,
            save_root, aliases, initialized, cached, warm, ahead })
    }

    pub(super) fn begin_raw(&mut self, owner: u32, handle: u32, bytes: Arc<Vec<u8>>, id: u32, warm: Vec<WarmFrame>) -> Result<()> {
        self.insert(owner, Request { operation: Operation::Raw, name: String::new(), raw: Some(RawRequest { handle, bytes, id }),
            list: None, records: None, projection_frame: None, save_root: PathBuf::new(),
            aliases: None, initialized: true, cached: Default::default(), warm, ahead: vec![] })
    }

    pub(super) fn begin_list(&mut self, owner: u32, list: ImageList, cached: std::collections::BTreeSet<String>,
        warm: Vec<WarmFrame>, ahead: Vec<PreparedRead>) -> Result<()> {
        self.insert(owner, Request { operation: Operation::List, name: String::new(), raw: None, list: Some(list), records: None, projection_frame: None,
            save_root: PathBuf::new(), aliases: None, initialized: true, cached, warm, ahead })
    }

    pub(super) fn begin_records(&mut self, owner: u32, name: String, records: ImageRecordDestination,
        aliases: Option<cs2_formats::animation_alias::AnimationAliases>, cached: std::collections::BTreeSet<String>,
        warm: Vec<WarmFrame>, ahead: Vec<PreparedRead>) -> Result<()> {
        self.insert(owner, Request { operation: Operation::Records, name, raw: None, list: None, records: Some(records), projection_frame: None,
            save_root: PathBuf::new(), aliases, initialized: true, cached, warm, ahead })
    }

    pub(super) fn begin_projection(&mut self, owner: u32, name: String, frame: u32,
        warm: Vec<WarmFrame>, ahead: Vec<PreparedRead>) -> Result<()> {
        self.insert(owner, Request { operation: Operation::Wrapper, name, raw: None, list: None, records: None,
            projection_frame: Some(frame), save_root: PathBuf::new(), aliases: None, initialized: true,
            cached: Default::default(), warm, ahead })
    }

    pub(super) fn snapshots(&self, programs: &BTreeMap<u32, &Vm>, ordinary: &crate::ordinary_native::OrdinaryNativeServices)
        -> anyhow::Result<BTreeMap<u32, PendingSnapshot>>
    {
        self.pending.iter().map(|(&owner, pending)| {
            let request = &pending.request;
            let pc = programs.get(&owner).and_then(|vm| vm.retry_native_position(request.operation.native()))
                .ok_or_else(|| anyhow::anyhow!("pending image material has no suspended native invocation for task {owner}"))?;
            let raw = request.raw.as_ref().map(|raw| {
                let retained = ordinary.shared_raw_image(raw.handle).is_ok_and(|bytes| Arc::ptr_eq(&bytes, &raw.bytes));
                RawSnapshot { handle: raw.handle, id: raw.id,
                    detached: (!retained).then(|| DetachedBytes(raw.bytes.as_ref().clone())) }
            });
            Ok((owner, PendingSnapshot { operation: request.operation, name: request.name.clone(), pc, raw,
                list: request.list.clone(), records: request.records }))
        }).collect()
    }

    pub(super) fn prepare_snapshots(saved: BTreeMap<u32, PendingSnapshot>, program_matches: impl Fn(u32, u32, usize) -> bool,
        lookup_raw: impl Fn(u32) -> Option<Arc<Vec<u8>>>, save_root: &std::path::Path,
        aliases: Option<cs2_formats::animation_alias::AnimationAliases>, initialized: bool,
        cached: &std::collections::BTreeSet<String>,
    ) -> anyhow::Result<Self> {
        if saved.len() > MAX_PENDING { anyhow::bail!("saved image material queue exceeds its item limit"); }
        let mut restored = Self::default();
        let mut detached_bytes: usize = 0;
        for (owner, pending) in saved {
            if !program_matches(owner, pending.operation.native(), pending.pc) {
                anyhow::bail!("saved image material does not match its suspended native invocation for task {owner}");
            }
            if let Some(raw) = pending.raw {
                if pending.operation != Operation::Raw || raw.handle == 0 || !pending.name.is_empty()
                    || pending.list.is_some() || pending.records.is_some() {
                    anyhow::bail!("saved raw image material has inconsistent native arguments");
                }
                let bytes = if let Some(DetachedBytes(bytes)) = raw.detached {
                    detached_bytes = detached_bytes.saturating_add(bytes.len());
                    if detached_bytes > MAX_SOURCE { anyhow::bail!("saved raw image data exceeds its retained byte limit"); }
                    Arc::new(bytes)
                } else {
                    lookup_raw(raw.handle).ok_or_else(|| anyhow::anyhow!("saved raw image material source is absent"))?
                };
                if bytes.len() > MAX_FILE { anyhow::bail!("saved raw image material source exceeds its size limit"); }
                restored.begin_raw(owner, raw.handle, bytes, raw.id, vec![])?;
            } else if let Some(list) = pending.list {
                if pending.operation != Operation::List || !pending.name.is_empty() || pending.records.is_some() || list.names.len() > MAX_LIST_PREPARATION
                    || list.names.iter().any(|(name, _)| name.len() > 4096 || name.contains('\0')) {
                    anyhow::bail!("saved image list has invalid native arguments");
                }
                restored.begin_list(owner, list, cached.clone(), vec![], vec![])?;
            } else if let Some(records) = pending.records {
                let stride = if records.wide { 0x88 } else { 0x48 };
                if pending.operation != Operation::Records || records.count == 0 || records.count > MAX_FILE / stride
                    || (records.narrow_compatibility && records.wide_compatibility)
                    || pending.name.len() > 4096 || pending.name.contains('\0') {
                    anyhow::bail!("saved image records have invalid native arguments");
                }
                restored.begin_records(owner, pending.name, records, aliases.clone(), cached.clone(), vec![], vec![])?;
            } else {
                if matches!(pending.operation, Operation::Raw | Operation::List | Operation::Records)
                    || pending.name.len() > 4096 || pending.name.contains('\0') {
                    anyhow::bail!("saved image material has invalid native arguments");
                }
                restored.begin(owner, pending.operation, pending.name, save_root.to_owned(), aliases.clone(),
                    initialized, cached.clone(), vec![], vec![])?;
            }
        }
        Ok(restored)
    }

    fn insert(&mut self, owner: u32, request: Request) -> Result<()> {
        if self.pending.len() >= MAX_PENDING { return Err(native_state_error("too many pending image materials")); }
        if self.pending.contains_key(&owner) { return Err(native_state_error("another image invocation is already pending")); }
        self.pending.insert(owner, Pending { started: Instant::now(), slot: Arc::new(Mutex::new(None)),
            submitted: false, request: Arc::new(request) });
        Ok(())
    }
    pub(super) fn poll(&mut self, owner: u32, resources: Arc<ResourceIndex>) -> Result<Option<Ready>> {
        let pending = self.pending.get_mut(&owner).expect("retained image invocation");
        let result = pending.slot.try_lock().ok().and_then(|mut slot| slot.take());
        match result {
            Some(Ok(Some(mut ready))) => {
                self.pending.remove(&owner);
                if let Err(error) = ready.validate(&resources) {
                    if ready.list.is_none() && ready.records.is_none() { return Err(error); }
                    ready.assets.clear();
                }
                return Ok(Some(ready));
            }
            Some(Err(error)) => {
                self.pending.remove(&owner);
                return Err(error);
            }
            Some(Ok(None)) => pending.submitted = false,
            None => {}
        }
        if pending.started.elapsed() >= TIMEOUT {
            self.pending.remove(&owner);
            return Err(native_state_error("image material preparation timed out"));
        }
        if pending.submitted { return Ok(None); }
        let job = Job { resources, request: Arc::clone(&pending.request), slot: Arc::downgrade(&pending.slot),
            #[cfg(test)] gate: self.gate.clone(),
        };
        pending.submitted = crate::resource_workers::submit(crate::resource_workers::Priority::Demand, job, run_job).is_ok();
        Ok(None)
    }
}

fn run_job(job: Job) {
    if job.slot.strong_count() == 0 { return; }
    #[cfg(test)] if let Some(gate) = &job.gate { let _ = gate.lock().unwrap().recv(); }
    if job.slot.strong_count() == 0 { return; }
    let result = match prepare(&job.resources, &job.request, &job.slot) {
        Ok(ready) => Ok(Some(ready)),
        Err(PrepareError::Resource(error)) => Err(error),
        // Drop all staged allocations and retry from the immutable request.
        // Waiting on capacity inside the worker could stall both producers.
        Err(PrepareError::Contended) => Ok(None),
    };
    if let Some(slot) = job.slot.upgrade() && let Ok(mut slot) = slot.lock() { *slot = Some(result); }
}

type CheckedHg<'a> = (&'a HgFile, std::result::Result<&'a HgInspection, &'a RendererError>);

struct Builder<'a> { resources: &'a ResourceIndex, ready: Ready, owner: &'a Weak<Slot>, warm: &'a [WarmFrame], ahead: &'a [PreparedRead] }
impl Builder<'_> {
    fn prepare_records(&mut self, request: &Request, destination: ImageRecordDestination) -> PrepareResult<()> {
        let (parts, extension) = image_plan_components(&request.name);
        let Some(prefix) = parts.first() else { return Ok(()); };
        if parts.len() == 1 {
            if self.animation(&request.name)?.is_some() { self.decode_record_source(&request.name)?; }
            else if !request.cached.contains(&ImageManager::key(&request.name, 0)) { self.decode(&request.name, 0)?; }
            return Ok(());
        }
        if parts.len() > 65 || (!destination.portable && !destination.narrow_compatibility) { return Ok(()); }
        let mut pending = (*prefix).to_owned();
        let mut previous_animation = false;
        for (index, part) in parts[1..].iter().enumerate() {
            let first = part.as_bytes()[0];
            if first == b'0' { continue; }
            if !first.is_ascii() { break; }
            let physical = format!("{prefix}_{}{}.{extension}", "0".repeat(index), char::from(first));
            let animated = self.animation(&physical)?.is_some();
            if destination.portable {
                if animated { self.decode_record_source(&physical)?; }
                else if !request.cached.contains(&ImageManager::key(&physical, 0)) { self.decode(&physical, 0)?; }
            } else if animated {
                self.decode_record_source(&format!("{physical}.{extension}"))?;
                pending = format!("{prefix}{}", ",0".repeat(index));
                previous_animation = true;
            } else if previous_animation {
                let names = managed_plan_frame_names(&format!("{pending}.{extension}"), 0)?;
                for (name, id) in names {
                    if !request.cached.contains(&ImageManager::key(&name, id)) { self.decode(&name, id)?; }
                }
                pending = format!("{prefix}{}", ",0".repeat(index));
                previous_animation = false;
            } else {
                pending.push(',');
                pending.push(char::from(first));
            }
        }
        Ok(())
    }

    fn decode_record_source(&mut self, name: &str) -> PrepareResult<()> {
        let Some(bytes) = self.read(name, false)? else { return Ok(()); };
        if !bytes.starts_with(b"HG-3") { self.decode(name, 0)?; return Ok(()); }
        let (directory, inspection) = {
            let _timing = crate::measure_host_phase(crate::HostPhase::Decode);
            let Ok(directory) = HgFile::parse(&bytes) else { return Ok(()); };
            let inspection = HgInspection::from_parsed(&bytes, &directory);
            (directory, inspection)
        };
        for frame in &directory.frames {
            self.decode_asset(name, &bytes, frame.id, Some((&directory, inspection.as_ref())))?;
        }
        Ok(())
    }

    // Existence queries must not open the companion payload: the original
    // returns a missing image before trying to read or parse its ANM file.
    fn probe(&mut self, name: &str) -> Result<bool> {
        if let Some(asset) = self.ready.assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(name)) { return Ok(asset.source.is_some()); }
        let source = self.resources.with_open_resource(name, ResourceMode::LooseFirst, |candidate, metadata, _| {
            ResourceStamp::observe_metadata(candidate, metadata).map(|stamp| (candidate.clone(), stamp))
                .ok_or_else(|| native_state_error("image material source version unavailable"))
        }).map_err(|_| native_state_error("image animation resource routing failed"))?.transpose()?;
        let exists = source.is_some();
        self.ready.assets.push(Asset { name: name.to_owned(), source, state: AssetState::Probed, bytes: None,
            frames: BTreeMap::new(), animated: None });
        Ok(exists)
    }
    fn read(&mut self, name: &str, cst: bool) -> PrepareResult<Option<Arc<Vec<u8>>>> {
        if let Some(asset) = self.ready.assets.iter().find(|asset| asset.state == AssetState::Loaded && asset.name.eq_ignore_ascii_case(name)) { return Ok(asset.bytes.clone()); }
        if self.owner.strong_count() == 0 { return Err(native_state_error("image material cancelled").into()); }
        if name.encode_utf16().count() >= 260 { return Err(native_state_error("image manager name exceeds 259 UTF-16 units").into()); }
        let started = Instant::now();
        let mut asset = Asset { name: name.to_owned(), source: None, state: AssetState::Loaded, bytes: None,
            frames: BTreeMap::new(), animated: None };
        let staged = self.resources.with_open_resource(name, ResourceMode::LooseFirst, |candidate, metadata, read| -> PrepareResult<_> {
            if candidate.size > MAX_FILE as u64 { return Err(native_state_error(if cst { "CST resource exceeds 64 MiB" } else { "image manager resource exceeds 64 MiB" }).into()); }
            let version = ResourceStamp::observe_metadata(candidate, metadata)
                .ok_or_else(|| native_state_error("image material source version unavailable"))?;
            let remaining = MAX_SOURCE.saturating_sub(self.ready.source_bytes).min(MAX_FILE);
            let read_limit = usize::try_from(version.payload_size()).ok().filter(|&size| size <= remaining)
                .ok_or_else(|| native_state_error("image material source bytes exceed bounded preparation pool"))?;
            let charge = Charge::reserve(read_limit).ok_or(PrepareError::Contended)?;
            // A list may address one routed payload under several names.
            // Keep per-name validation and charging while sharing its bytes.
            let cached = self.ready.assets.iter().find_map(|asset| {
                let (source, stamp) = asset.source.as_ref()?;
                if source != candidate || stamp != &version { return None; }
                asset.bytes.clone()
            }).or_else(|| self.ahead.iter().find_map(|prepared| prepared.current_bytes(candidate, &version)));
            let bytes = if let Some(bytes) = cached {
                if bytes.len() > read_limit { return Err(native_state_error("image material source changed during preparation").into()); }
                Some(bytes)
            } else {
                match read(read_limit) {
                    Ok(Some(bytes)) => Some(Arc::new(bytes)),
                    Ok(None) => return Err(native_state_error("image material source changed during preparation").into()),
                    Err(RuntimeError::ResourceNotFound(_)) if !cst => None,
                    Err(RuntimeError::Io { source, .. }) if !cst && (source.kind() == std::io::ErrorKind::NotFound || source.kind() == std::io::ErrorKind::PermissionDenied) => None,
                    Err(_) => return Err(native_state_error(if cst { "CST resource read failed" } else { "image manager resource read failed" }).into()),
                }
            };
            Ok(((candidate.clone(), version), bytes, charge, read_limit))
        }).map_err(|_| native_state_error(if cst { "CST resource routing failed" } else { "image resource routing failed" }))?.transpose()?;
        if let Some((source, bytes, charge, read_limit)) = staged {
            if let Some(bytes) = bytes {
                self.ready._charge.keep(charge, bytes.capacity().min(read_limit));
                self.ready.source_bytes += bytes.len();
                asset.bytes = Some(bytes);
            }
            asset.source = Some(source);
        }
        self.ready.read_us += started.elapsed().as_micros();
        let bytes = asset.bytes.clone();
        if let Some(previous) = self.ready.assets.iter_mut().find(|previous| previous.name.eq_ignore_ascii_case(name)) { *previous = asset; }
        else { self.ready.assets.push(asset); }
        Ok(bytes)
    }
    fn aliases(&mut self) -> PrepareResult<&cs2_formats::animation_alias::AnimationAliases> {
        if self.ready.aliases.is_none() {
            let names = self.resources.category_names(b"image", "anmtable.csv").map_err(|_| native_state_error("CST resource category resolution failed"))?;
            let mut aliases = Default::default();
            for name in names {
                if let Some(bytes) = self.read(&name, true)? {
                    aliases = cs2_formats::animation_alias::AnimationAliases::parse(&bytes)
                        .map_err(|_| native_state_error("image manager anmtable.csv is malformed or oversized"))?; break;
                }
            }
            self.ready.aliases = Some(aliases);
        }
        Ok(self.ready.aliases.as_ref().unwrap())
    }
    fn animation(&mut self, name: &str) -> PrepareResult<Option<String>> {
        let anm = with_extension(name, Some("anm"));
        if self.probe(&anm)? { return Ok(Some(anm)); }
        let start = name.rfind(['/', '\\']).filter(|&at| at > 0).map_or(0, |at| at + 1);
        let key = with_extension(&name[start..], None);
        let (key, _, invalid) = encoding_rs::SHIFT_JIS.encode(&key);
        if invalid || key.len() >= 256 { return Err(native_state_error("image animation alias key exceeds CP932 capacity").into()); }
        let alias = self.aliases()?.resolve(&key).map(<[u8]>::to_vec);
        let Some(alias) = alias else { return Ok(None); };
        let alias = crate::ScriptTextEncoding::Cp932.decode(&alias);
        let names = self.resources.category_names(b"image", &alias).map_err(|_| native_state_error("image animation alias category resolution failed"))?;
        for name in names { let anm = with_extension(&name, Some("anm")); if self.probe(&anm)? { return Ok(Some(anm)); } }
        Ok(None)
    }
    fn decode(&mut self, name: &str, id: u32) -> PrepareResult<bool> {
        let Some(bytes) = self.read(name, false)? else { return Ok(false); };
        self.decode_asset(name, &bytes, id, None)
    }

    fn decode_asset(&mut self, name: &str, bytes: &Arc<Vec<u8>>, id: u32, hg: Option<CheckedHg<'_>>) -> PrepareResult<bool> {
        if let Some(result) = self.ready.frame(bytes, id) {
            return Ok(matches!(result, Ok(Some(_))));
        }
        if bytes.is_empty() { return Ok(false); }
        let result = self.decode_bytes(bytes, id, hg)?;
        let has_frame = matches!(&result, Ok(Some(_)));
        let asset = self.ready.assets.iter_mut().find(|asset| asset.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| native_state_error("image preparation lost its encoded frame source"))?;
        asset.frames.insert(id, result);
        Ok(has_frame)
    }

    fn decode_bytes(&mut self, bytes: &Arc<Vec<u8>>, id: u32, hg: Option<CheckedHg<'_>>) -> PrepareResult<Result<Option<RgbaFrame>>> {
        if self.owner.strong_count() == 0 { return Err(native_state_error("image material cancelled").into()); }
        let started = Instant::now();
        let warm = if id == 0 { WarmFrame::lookup(self.warm, bytes) } else { None };
        let remaining = MAX_DECODED - self.ready.decoded_bytes;
        let parsed = (warm.is_none() && hg.is_none() && bytes.starts_with(b"HG-"))
            .then(|| {
                let _timing = crate::measure_host_phase(crate::HostPhase::Decode);
                HgFile::parse(bytes)
            });
        let directory = hg.as_ref().map(|(file, _)| *file)
            .or_else(|| parsed.as_ref().and_then(|file| file.as_ref().ok()));
        let (estimated, scratch) = if let Some((frame, _)) = &warm { (frame.pixels().len(), 0) }
            else { estimate_decode_bytes(bytes, directory, id, remaining)? };
        let charge = Charge::reserve(estimated + scratch).ok_or(PrepareError::Contended)?;
        let result = if let Some((frame, reused)) = warm {
            self.ready.warm_hits += usize::from(reused);
            Ok(Some(frame))
        } else if let Some((file, inspection)) = hg {
            let _timing = crate::measure_host_phase(crate::HostPhase::Decode);
            decode_parsed_image_frame(bytes, file, id, Some(inspection))
        } else if let Some(file) = parsed {
            let _timing = crate::measure_host_phase(crate::HostPhase::Decode);
            file.map_err(hg_header_parse_error).and_then(|file| decode_parsed_image_frame(bytes, &file, id, None))
        } else {
            decode_image_frame(bytes, id)
        };
        if let Ok(Some(frame)) = &result {
            let actual = frame.pixels().len();
            if actual > estimated || actual > remaining {
                return Err(native_state_error("image material decoded frame exceeds its bounded size").into());
            }
            self.ready._charge.keep(charge, actual);
            self.ready.decoded_bytes += actual;
        }
        self.ready.decode_us += started.elapsed().as_micros();
        Ok(result)
    }

    fn decode_animation_initial(&mut self, name: &str) -> PrepareResult<bool> {
        let Some(bytes) = self.read(name, false)?.filter(|bytes| !bytes.is_empty()) else { return Ok(false); };
        if !bytes.starts_with(b"HG-3") { return self.decode(name, 0); }
        let asset = self.ready.assets.iter_mut().find(|asset| asset.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| native_state_error("image preparation lost its encoded animation source"))?;
        let path = asset.source.as_ref().map_or_else(|| name.to_owned(), |(source, _)| source.name.clone());
        let source = Arc::new(animation_frames::Source::parse(path, Arc::clone(&bytes))?);
        let Some(first) = source.ids().next() else { return Ok(false); };
        asset.animated = Some(Arc::clone(&source));
        let (file, inspection) = source.directory();
        self.decode_asset(name, &bytes, first, Some((file, Ok(inspection))))
    }
    fn configuration(&mut self, save_root: &std::path::Path) -> PrepareResult<()> {
        self.aliases()?;
        let mut megabytes = self.resources.startup_configuration_ref().map_err(|_| native_state_error("image cache startup XML read/parse failed"))?
            .map_or(32, |startup| startup.integer(&[b"document", b"APP", b"imgcache"], 32) as u32);
        let path = save_root.join("setup.xml");
        let source = ResourceCandidate { name: "setup.xml".into(), location: ResourceLocation::File { path: path.clone() }, size: 0, priority: 0 };
        self.ready.setup = Some((source.clone(), ResourceStamp::observe(&source)));
        match std::fs::File::open(path) {
            Ok(file) => {
                use std::io::Read;
                let size = file.metadata().map_err(|_| native_state_error("image cache private setup.xml metadata unavailable"))?.len();
                if size > MAX_FILE as u64 { return Err(native_state_error("image cache private setup.xml exceeds 64 MiB").into()); }
                let _temporary = Charge::reserve(size as usize + 1).ok_or(PrepareError::Contended)?;
                let mut bytes = Vec::with_capacity(size as usize + 1);
                file.take(size + 1).read_to_end(&mut bytes).map_err(|_| native_state_error("image cache private setup.xml read failed"))?;
                if bytes.len() as u64 > size { return Err(native_state_error("image material setup.xml changed during preparation").into()); }
                let user = ConfigXml::parse_runtime(&bytes).map_err(|_| native_state_error("image cache private setup.xml is malformed"))?;
                megabytes = user.integer(&[b"document", b"ETC", b"imgcache"], megabytes as i32) as u32;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(_) => return Err(native_state_error("image cache private setup.xml read failed").into()),
        }
        let capacity = megabytes.wrapping_shl(20) as usize;
        if capacity > MAX_CACHE { return Err(native_state_error("configured image cache exceeds portable 256 MiB limit").into()); }
        self.ready.configuration = Some((megabytes != 0, capacity)); Ok(())
    }
}

fn prepare(resources: &ResourceIndex, request: &Request, owner: &Weak<Slot>) -> PrepareResult<Ready> {
    let started = Instant::now();
    let mut builder = Builder { resources, owner, warm: &request.warm, ahead: &request.ahead,
        ready: Ready { name: None, raw: None, list: None, records: None, assets: vec![], aliases: request.aliases.clone(), configuration: None, setup: None,
            read_us: 0, decode_us: 0, wall_us: 0, source_bytes: 0, decoded_bytes: 0, warm_hits: 0, _charge: Charge(0) } };
    if let Some(RawRequest { bytes, id, .. }) = &request.raw {
        let charge = Charge::reserve(bytes.len()).ok_or(PrepareError::Contended)?;
        builder.ready._charge.keep(charge, bytes.len());
        builder.ready.source_bytes = bytes.len();
        let decoded = builder.decode_bytes(bytes, *id, None)?;
        builder.ready.raw = Some(RawFrame { bytes: Arc::clone(bytes), id: *id, decoded });
    } else if let Some(list) = &request.list {
        for (name, id) in &list.names {
            if request.cached.contains(&ImageManager::key(name, *id)) { continue; }
            match builder.decode(name, *id) {
                Ok(_) => {}
                // Let publication take the original error path, preserving
                // completed cache insertions and exact diagnostics in order.
                Err(PrepareError::Resource(_)) => break,
                Err(PrepareError::Contended) => return Err(PrepareError::Contended),
            }
        }
        builder.ready.list = Some(list.clone());
    } else if let Some(records) = request.records {
        if let Err(PrepareError::Contended) = builder.prepare_records(request, records) {
            return Err(PrepareError::Contended);
        }
        builder.ready.name = Some((request.name.clone(), 0));
        builder.ready.records = Some(records);
    } else if let Some(frame) = request.projection_frame {
        builder.decode(&request.name, frame)?;
        builder.ready.name = Some((request.name.clone(), frame));
    } else if request.operation != Operation::Resource {
        for (name, id) in managed_plan_frame_names(&request.name, 0)? {
            if !request.cached.contains(&ImageManager::key(&name, id)) { builder.decode(&name, id)?; }
        }
        builder.ready.name = Some((request.name.clone(), 0));
    } else if let Some(name) = resources.category_names(b"image", &request.name)
        .map_err(|_| native_state_error("native 710 image category resolution failed"))?.first() {
        let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(name);
        if invalid { return Err(native_state_error("native 710 completed name is not CP932").into()); }
        let (name, id) = crate::image_pixels::image_reference(&encoded)?;
        let name = crate::sound_native::decode_name(crate::ScriptTextEncoding::Cp932, &name)?;
        let (parts, extension) = image_plan_components(&name);
        if parts.len() > 65 { return Err(native_state_error("native 710 exceeds 64 layer selectors").into()); }
        let mut physical = Vec::new();
        if parts.len() <= 1 { physical.push((name.clone(), id)); }
        else {
            for (index, selector) in parts[1..].iter().enumerate() {
                let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(selector);
                let first = encoded[0];
                if invalid || !first.is_ascii() { return Err(native_state_error("native 710 layer selector is not an ASCII first byte").into()); }
                if first != b'0' { physical.push((format!("{}_{}{}.{}", parts[0], "0".repeat(index), char::from(first), extension), 0)); }
            }
        }
        for (physical, id) in physical {
            let animation = builder.animation(&physical)?;
            let animated = animation.is_some();
            if !animated && !request.initialized && builder.ready.configuration.is_none() { builder.configuration(&request.save_root)?; }
            if animated || !request.cached.contains(&ImageManager::key(&physical, id)) {
                let has_frame = if animated { builder.decode_animation_initial(&physical)? } else { builder.decode(&physical, id)? };
                if has_frame && let Some(animation) = animation { builder.read(&animation, false)?; }
            }
        }
        builder.ready.name = Some((name, id));
    }
    if builder.ready.list.is_none() && builder.ready.records.is_none() { builder.ready.validate(resources)?; }
    builder.ready.wall_us = started.elapsed().as_micros();
    Ok(builder.ready)
}

fn estimate_decode_bytes(bytes: &[u8], directory: Option<&HgFile>, id: u32, remaining: usize) -> Result<(usize, usize)> {
    let pixel_bytes = |width: u32, height: u32| u64::from(width).checked_mul(u64::from(height)).and_then(|size| size.checked_mul(4)).unwrap_or(u64::MAX);
    let mut estimate = None;
    let mut scratch = 0;
    if bytes.starts_with(b"HG-") {
        if let Some(file) = directory {
            let selected = hg_frame_index(file, id).and_then(|index| file.frames.get(index));
            if let Some(frame) = selected {
                estimate = Some(pixel_bytes(frame.width, frame.height));
                let inflated = match &frame.encoded_image {
                    Some(image) => u64::from(image.alpha_decompressed_length.unwrap_or(0)),
                    None => cs2_formats::hg::native_image_slices(frame, bytes).ok().map(|slices| slices.iter().map(|slice|
                        u64::from(slice.image.decompressed_data_length) + u64::from(slice.image.decompressed_command_length)).sum()).unwrap_or(0),
                };
                if inflated > MAX_DECODED as u64 { return Err(native_state_error("image material decode exceeds bounded preparation pool")); }
                scratch = inflated as usize;
            } else { estimate = Some(0); }
        }
    } else if bytes.starts_with(b"BM") {
        estimate = bytes.get(18..26).and_then(|v| {
            let width = u32::from_le_bytes(v[..4].try_into().ok()?);
            let height = u32::from_le_bytes(v[4..].try_into().ok()?);
            if width > i32::MAX as u32 || height > i32::MAX as u32 { return None; }
            Some(pixel_bytes(width, height))
        });
    } else if let Ok(image) = cs2_formats::jpeg::JpegMetadata::parse(bytes) {
        estimate = Some(pixel_bytes(image.width, image.height));
    }
    // For unreadable metadata the real dispatcher still owns the format
    // error. Reserve the available bound until it returns that result.
    if estimate.is_some_and(|bytes| bytes > remaining as u64) {
        return Err(native_state_error("image material decode exceeds bounded preparation pool"));
    }
    Ok((estimate.unwrap_or(MAX_PIXELS as u64).min(remaining as u64) as usize, scratch))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn hg3_frame() -> Vec<u8> {
        let mut bytes = b"HG-3".to_vec();
        bytes.extend([12u32, 0x300, 0, 0].into_iter().flat_map(u32::to_le_bytes));
        bytes.extend_from_slice(b"stdinfo\0");
        bytes.extend([56u32, 40, 1, 1, 32, 0, 0, 1, 1, 1, 0, 0]
            .into_iter().flat_map(u32::to_le_bytes));
        bytes.extend_from_slice(b"img_al\0\0");
        bytes.extend([0u32, 17, 9, 1].into_iter().flat_map(u32::to_le_bytes));
        bytes.extend([120, 156, 83, 5, 0, 0, 38, 0, 38]);
        bytes
    }

    fn hg3_animation() -> Vec<u8> {
        let ids = [0u32, 7, 3];
        let mut bytes = b"HG-3".to_vec();
        bytes.extend([12u32, 0x300].into_iter().flat_map(u32::to_le_bytes));
        for (index, id) in ids.into_iter().enumerate() {
            let mut frame = hg3_frame().split_off(12);
            let next = if index + 1 == ids.len() { 0 } else { frame.len() as u32 };
            frame[..4].copy_from_slice(&next.to_le_bytes());
            frame[4..8].copy_from_slice(&id.to_le_bytes());
            bytes.extend(frame);
        }
        bytes
    }

    #[test]
    fn static_image_natives_publish_completed_layers_and_preserve_wrapper_ownership() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        let image = scratch.0.join("image");
        std::fs::create_dir(&image)?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")?;
        for name in ["layers_1.hg3", "layers_02.hg3"] {
            std::fs::write(image.join(name), hg3_frame())?;
        }
        let mut data = vec![0; 64];
        let name = b"layers,1,2.hg3\0";
        data[..name.len()].copy_from_slice(name);
        let mut vm = Vm::from_program(cs2_script::KcsProgram::from_code(&[0x3b], data, 64)?)?;
        let args = 0u32.to_le_bytes();
        let mut offline = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("offline"))?;
        offline.data_services.image_manager.force_cache = 0;
        let expected = offline.with_host(|host| {
            let NativeReturn::Value(handle) = host.image_manager_native(460, &args, &vm)? else {
                anyhow::bail!("offline 460 did not complete synchronously");
            };
            Ok(host.scene.image_handles[&handle].clone())
        })?;

        let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("async"))?;
        player.enable_host_async_images();
        player.data_services.image_manager.force_cache = 0;
        let owner = player.current_task_id;
        let (release, gate) = mpsc::channel();
        player.data_services.image_manager.image_loads.gate = Some(Arc::new(Mutex::new(gate)));

        for native in [460, 681] {
            player.with_host(|host| {
                assert!(matches!(host.image_manager_native(native, &args, &vm)?, NativeReturn::Retry));
                assert_eq!(host.scene.image_handles.len(), usize::from(native == 681));
                assert!(host.data_services.image_manager.frames.is_empty());
                Ok(())
            })?;
            // A retained invocation commits its original category-resolved
            // plan even if KCS memory now contains a different image name.
            vm.write(0, b"missing.hg3\0")?;
            release.send(())?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !player.data_services.image_manager.image_loads.result_ready(owner) {
                assert!(Instant::now() < deadline, "static image worker did not complete");
                std::thread::yield_now();
            }
            player.with_host(|host| {
                let completed = host.image_manager_native(native, &args, &vm)?;
                if native == 460 {
                    let NativeReturn::Value(handle) = completed else { anyhow::bail!("native 460 produced no wrapper"); };
                    assert_eq!(host.scene.image_handles[&handle], expected);
                    assert!(!host.data_services.image_wrapper_owners.contains_key(&handle));
                    assert!(host.data_services.image_manager.frames.is_empty());
                } else {
                    assert!(matches!(completed, NativeReturn::Continue));
                    assert_eq!(host.scene.image_handles.len(), 1);
                    assert_eq!(host.data_services.image_manager.frames.len(), 2);
                }
                Ok(())
            })?;
            vm.write(0, name)?;
        }
        // A cache hit reuses the retained frames on the original invocation.
        player.with_host(|host| {
            assert!(matches!(host.image_manager_native(460, &args, &vm)?, NativeReturn::Value(handle) if handle != 0));
            Ok(())
        })
    }

    #[test]
    fn raw_image_native_retains_the_selected_allocation_and_frame() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        let image = scratch.0.join("image");
        std::fs::create_dir(&image)?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")?;
        std::fs::write(image.join("sample.hg3"), hg3_animation())?;
        let mut data = vec![0; 64];
        data[..11].copy_from_slice(b"sample.hg3\0");
        let mut vm = Vm::from_program(cs2_script::KcsProgram::from_code(&[0x3b], data, 64)?)?;
        let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("saves"))?;
        player.enable_host_async_images();
        let owner = player.current_task_id;
        let (release, gate) = mpsc::channel();
        player.data_services.image_manager.image_loads.gate = Some(Arc::new(Mutex::new(gate)));
        let expected = player.with_host(|host| {
            let NativeReturn::Value(raw) = host.data_services.ordinary.call(365, &0u32.to_le_bytes(), &mut vm,
                host.resources, host.storage.css_handles, host.storage.next_xml_handle)? else {
                anyhow::bail!("native 365 produced no raw image");
            };
            let bytes = host.data_services.ordinary.shared_raw_image(raw)?;
            let mut args = raw.to_le_bytes().to_vec();
            args.extend(7u32.to_le_bytes());
            assert!(matches!(host.image_wrapper_native(364, &args, &mut vm)?, NativeReturn::Retry));
            assert!(host.scene.image_handles.is_empty());
            host.data_services.ordinary.call(366, &raw.to_le_bytes(), &mut vm, host.resources,
                host.storage.css_handles, host.storage.next_xml_handle)?;
            Ok(decode_image_frame(&bytes, 7)?.expect("test frame 7"))
        })?;
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !player.data_services.image_manager.image_loads.result_ready(owner) {
            assert!(Instant::now() < deadline, "raw image worker did not complete");
            std::thread::yield_now();
        }
        player.with_host(|host| {
            let NativeReturn::Value(handle) = host.image_wrapper_native(364, &0u32.to_le_bytes(), &mut vm)? else {
                anyhow::bail!("native 364 produced no wrapper");
            };
            assert_eq!(host.scene.image_handles[&handle], expected);
            assert_eq!(host.data_services.image_wrapper_owners[&handle], owner);
            assert!(matches!(host.image_wrapper_native(364, &0u32.to_le_bytes(), &mut vm)?, NativeReturn::Value(0)));
            Ok(())
        })
    }

    #[test]
    fn image_list_native_retains_items_and_applies_cache_before_later_errors() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        let image = scratch.0.join("image");
        std::fs::create_dir(&image)?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")?;
        std::fs::write(image.join("sample.hg3"), hg3_animation())?;
        let mut data = b"sample:7.hg3 ".to_vec();
        data.extend([b'x'; 260]);
        data.push(0);
        let mut vm = Vm::from_program(cs2_script::KcsProgram::from_code(&[0x3b], data, 64)?)?;
        let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("saves"))?;
        player.enable_host_async_images();
        let owner = player.current_task_id;
        let (release, gate) = mpsc::channel();
        player.data_services.image_manager.image_loads.gate = Some(Arc::new(Mutex::new(gate)));
        let args = 0u32.to_le_bytes();
        player.with_host(|host| {
            assert!(matches!(host.image_pixels_native(111, &args, &mut vm)?, NativeReturn::Retry));
            assert!(host.data_services.image_manager.frames.is_empty());
            Ok(())
        })?;
        vm.write(0, b"missing.hg3\0")?;
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !player.data_services.image_manager.image_loads.result_ready(owner) {
            assert!(Instant::now() < deadline, "ordered image list worker did not complete");
            std::thread::yield_now();
        }
        player.with_host(|host| {
            let result = host.image_pixels_native(111, &args, &mut vm);
            assert!(result.unwrap_err().to_string().contains("exceeds 259 bytes"));
            assert!(host.scene.image_handles.is_empty());
            assert!(host.data_services.image_manager.geometry("image.int/sample.hg3", 7).is_some());
            Ok(())
        })
    }

    #[test]
    fn image_record_native_uses_retained_filename_and_output_array() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        let image = scratch.0.join("image");
        std::fs::create_dir(&image)?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")?;
        std::fs::write(image.join("sample.hg3"), hg3_frame())?;
        let mut vm = Vm::from_program(cs2_script::KcsProgram::from_code(&[0x3b], vec![0x77; 0x90], 64)?)?;
        let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("saves"))?;
        player.enable_host_async_images();
        let owner = player.current_task_id;
        let (release, gate) = mpsc::channel();
        player.data_services.image_manager.image_loads.gate = Some(Arc::new(Mutex::new(gate)));
        let destination = ImageRecordDestination { base: 0, count: 2, portable: false, wide: false,
            narrow_compatibility: true, wide_compatibility: false };
        player.with_host(|host| {
            assert_eq!(host.queue_image_records("image.int/sample.hg3".into(), destination)?, NativeReturn::Retry);
            assert_eq!(vm.read(0, 0x90)?, [0x77; 0x90]);
            assert!(host.scene.image_handles.is_empty());
            Ok(())
        })?;
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !player.data_services.image_manager.image_loads.result_ready(owner) {
            assert!(Instant::now() < deadline, "image record worker did not complete");
            std::thread::yield_now();
        }
        player.with_host(|host| {
            assert_eq!(host.image_records_native(703, &[], &mut vm)?, NativeReturn::Value(1));
            assert_eq!(vm.read(0, 4)?, 1u32.to_le_bytes());
            assert_eq!(vm.read(8, 0x40)?, [0x77; 0x40]);
            assert_eq!(vm.read(0x48, 8)?, [0; 8]);
            assert_eq!(vm.read(0x50, 0x40)?, [0x77; 0x40]);
            assert_eq!(host.scene.image_handles.len(), 1);
            Ok(())
        })
    }

    fn decode_animated_hg3(id: u32, warm: bool) -> Result<(Ready, bool)> {
        let scratch = Scratch(std::env::temp_dir().join(format!("cs2-image-demand-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())));
        let image = scratch.0.join("image");
        std::fs::create_dir_all(&image).map_err(|_| native_state_error("test directory"))?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")
            .map_err(|_| native_state_error("test startup fixture"))?;
        let bytes = hg3_animation();
        std::fs::write(image.join("sample.hg3"), &bytes).map_err(|_| native_state_error("test HG3 fixture"))?;
        let mut anm = vec![0; 32];
        anm[..4].copy_from_slice(b"ANM\0");
        std::fs::write(image.join("sample.anm"), anm).map_err(|_| native_state_error("test ANM fixture"))?;
        let resources = ResourceIndex::scan(&scratch.0).map_err(|_| native_state_error("test resource scan"))?;
        let owner: Arc<Slot> = Default::default();
        let warm = if warm {
            let source = Arc::new(bytes.clone());
            let frame = RgbaFrame::from_rgba8(1, 1, vec![90, 80, 70, 255])
                .map_err(|_| native_state_error("test warm frame"))?;
            vec![WarmFrame::Ready { source, frame }]
        } else { vec![] };
        let mut builder = Builder { resources: &resources,
            owner: &Arc::downgrade(&owner), warm: &warm, ahead: &[], ready: Ready { name: None, raw: None, list: None, records: None, assets: vec![], aliases: Some(Default::default()),
                configuration: None, setup: None, read_us: 0, decode_us: 0, wall_us: 0, source_bytes: 0,
                decoded_bytes: 0, warm_hits: 0, _charge: Charge(0) } };
        let animation = builder.animation("image.int/sample.hg3")?.expect("test companion ANM");
        let has_frame = builder.decode("image.int/sample.hg3", id)?;
        if has_frame { builder.read(&animation, false)?; }
        builder.ready.validate(&resources)?;
        Ok((builder.ready, has_frame))
    }

    #[test]
    fn animated_hg3_decodes_only_the_requested_frame() -> Result<()> {
        let (ready, has_frame) = decode_animated_hg3(7, false)?;
        assert!(has_frame);
        let asset = ready.assets.iter().find(|asset| asset.name == "image.int/sample.hg3").unwrap();
        assert_eq!(asset.frames.keys().copied().collect::<Vec<_>>(), [7]);
        let bytes = asset.bytes.clone().unwrap();
        let actual = ready.frame(&bytes, 7).expect("requested frame result")?.expect("requested frame");
        let expected = decode_image_frame(&bytes, 7)?.expect("normal requested frame");
        assert_eq!(actual.pixels(), expected.pixels());
        assert_eq!(actual.metadata(), expected.metadata());
        assert_eq!(actual.hg_attributes(), expected.hg_attributes());
        assert_eq!(ready.decoded_bytes, actual.pixels().len());
        assert!(ready.frame(&bytes, 0).is_none());
        assert!(ready.frame(&bytes, 3).is_none());
        assert!(decode_image_frame(&bytes, 0)?.is_some());
        assert!(ready.asset("image.int/sample.anm", false).flatten().is_some());
        Ok(())
    }

    #[test]
    fn animated_hg3_missing_id_retains_the_normal_empty_result() -> Result<()> {
        let (ready, has_frame) = decode_animated_hg3(99, false)?;
        assert!(!has_frame);
        let asset = ready.assets.iter().find(|asset| asset.name == "image.int/sample.hg3").unwrap();
        assert_eq!(asset.frames.keys().copied().collect::<Vec<_>>(), [99]);
        let bytes = asset.bytes.clone().unwrap();
        assert!(ready.frame(&bytes, 99).expect("missing id result")?.is_none());
        assert!(ready.frame(&bytes, 0).is_none());
        assert!(decode_image_frame(&bytes, 99)?.is_none());
        assert_eq!(ready.decoded_bytes, 0);
        Ok(())
    }

    #[test]
    fn animated_hg3_requested_zero_still_uses_its_warm_frame() -> Result<()> {
        let (ready, has_frame) = decode_animated_hg3(0, true)?;
        assert!(has_frame);
        assert_eq!(ready.warm_hits, 1);
        let asset = ready.assets.iter().find(|asset| asset.name == "image.int/sample.hg3").unwrap();
        assert_eq!(asset.frames.keys().copied().collect::<Vec<_>>(), [0]);
        let bytes = asset.bytes.clone().unwrap();
        let actual = ready.frame(&bytes, 0).expect("warm frame result")?.expect("warm frame");
        assert_eq!(actual.pixels(), [90, 80, 70, 255]);
        assert_eq!(ready.decoded_bytes, actual.pixels().len());
        assert!(ready.frame(&bytes, 7).is_none());
        Ok(())
    }

    #[test]
    fn interactive_animation_retains_exact_selection_across_cold_frame_and_checkpoint() -> anyhow::Result<()> {
        let scratch = crate::tests::TempDir::new();
        let image = scratch.0.join("image");
        std::fs::create_dir(&image)?;
        std::fs::write(scratch.0.join("startup.xml"), b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><document><INT><int00><name>image</name><int>image.int</int><ext>hg3</ext><dir>image</dir></int00></INT></document>")?;
        std::fs::write(image.join("sample.hg3"), hg3_animation())?;
        let mut anm = vec![0; 32];
        anm[..4].copy_from_slice(b"ANM\0");
        anm[8..12].copy_from_slice(&2u32.to_le_bytes());
        for id in [7u32, 3] {
            let mut instruction = [0u8; 68];
            instruction[8..12].copy_from_slice(&id.to_le_bytes());
            instruction[16..20].copy_from_slice(&5u32.to_le_bytes());
            instruction[24..28].copy_from_slice(&5u32.to_le_bytes());
            anm.extend(instruction);
        }
        std::fs::write(image.join("sample.anm"), anm)?;
        let mut player = crate::HeadlessPlayer::open_with_save_root(&scratch.0, scratch.0.join("saves"))?;
        player.enable_host_async_images();
        let handle = player.with_host(|host| {
            let NativeReturn::Value(handle) = host.commit_image_resource710("image.int/sample.hg3", 7)? else {
                anyhow::bail!("native 710 did not create an image handle");
            };
            host.set_image_resource_animation(handle, 1, 0);
            let layers = &host.data_services.image_manager.resource_layers[&handle];
            assert!(layers.layers[0].lazy.is_some());
            assert_eq!(layers.layers[0].frames.keys().copied().collect::<Vec<_>>(), [0]);
            assert!(!host.update_image_resource_animation(handle, 0, 16)?);
            let layers = &host.data_services.image_manager.resource_layers[&handle];
            assert_eq!(layers.layers[0].selected, 0);
            assert_eq!(layers.layers[0].animation.pending_frame_change(), Some(7));
            let saved = host.data_services.image_manager.resource_layers_snapshot(handle)?.expect("saved animated layers");
            assert_eq!(saved.layers[0].frames.keys().copied().collect::<Vec<_>>(), [0, 3, 7]);
            assert_eq!(saved.layers[0].animation.frame_change, Some(7));
            Ok(handle)
        })?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while !player.with_host(|host| Ok(host.update_image_resource_animation(handle, 0, 16)?))? {
            assert!(Instant::now() < deadline, "selected ANM frame did not finish decoding");
            std::thread::yield_now();
        }
        let layer = &player.data_services.image_manager.resource_layers[&handle].layers[0];
        assert_eq!(layer.selected, 7);
        assert_eq!(layer.frames.keys().copied().collect::<Vec<_>>(), [0, 7]);
        assert_eq!(layer.animation.pending_frame_change(), None);
        Ok(())
    }

    #[test]
    fn image_list_aliases_share_one_read_and_each_distinct_frame() -> anyhow::Result<()> {
        use cs2_runtime::resource_router::{ResourceRouter, ResourceSlot};
        let scratch = crate::tests::TempDir::new();
        std::fs::create_dir(scratch.0.join("image"))?;
        let path = scratch.0.join("image/bg.hg3");
        let encoded = hg3_animation();
        std::fs::write(&path, &encoded)?;
        let mut resources = ResourceIndex::scan(&scratch.0)?;
        let mut router = ResourceRouter::default();
        for (slot, prefix) in router.slots.iter_mut().zip(["a", "b"]) {
            *slot = ResourceSlot { prefix: prefix.encode_utf16().collect(),
                loose_directory: "image".encode_utf16().collect(), loose_enabled: true, archive: None };
        }
        resources.set_resource_router(router)?;
        let list = ImageList { names: vec![
            ("a/bg.hg3".into(), 0), ("b/bg.hg3".into(), 0), ("b/bg.hg3".into(), 7),
        ], failure: None };
        let mut loads = Loads::default();
        loads.begin_list(1, list, Default::default(), vec![], vec![])?;
        let pending = &loads.pending[&1];
        let ready = prepare(&resources, &pending.request, &Arc::downgrade(&pending.slot))
            .map_err(cs2_script::ScriptError::from)?;
        let (_, first) = ready.asset("a/bg.hg3", false).flatten().unwrap();
        let (_, second) = ready.asset("b/bg.hg3", false).flatten().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(ready.source_bytes, 2 * encoded.len());
        assert_eq!(ready.decoded_bytes, 8);
        for id in [0, 7] {
            let actual = ready.frame(&first, id).unwrap()?.unwrap();
            let expected = decode_image_frame(&encoded, id)?.unwrap();
            assert_eq!(actual.pixels(), expected.pixels());
        }
        ready.validate(&resources)?;
        std::fs::write(path, b"changed")?;
        assert!(ready.validate(&resources).is_err());
        Ok(())
    }

    #[test]
    fn prepared_frames_accept_only_the_retained_immutable_allocation() -> Result<()> {
        let bytes = Arc::new(vec![1, 2, 3, 4]);
        let frame = RgbaFrame::from_rgba8(1, 1, vec![10, 20, 30, 255])
            .map_err(|_| native_state_error("test frame"))?;
        let mut ready = Ready { name: None, raw: None, list: None, records: None, aliases: None, configuration: None, setup: None,
            assets: vec![Asset { name: "sample.hg3".into(), source: None, state: AssetState::Loaded,
                bytes: Some(bytes.clone()), frames: BTreeMap::from([(0, Ok(Some(frame.clone())))]), animated: None }],
            read_us: 0, decode_us: 0, wall_us: 0, source_bytes: 0, decoded_bytes: 0,
            warm_hits: 0, _charge: Charge(0) };
        let shared = bytes.clone();
        let actual = ready.frame(shared.as_slice(), 0).unwrap()?.unwrap();
        assert!(actual.pixel_identity().matches(&frame));
        assert!(ready.frame(shared.as_slice(), 1).is_none());
        assert!(ready.frame(&bytes[..3], 0).is_none());
        let copied = bytes.as_ref().clone();
        assert!(ready.frame(&copied, 0).is_none());
        assert!(ready.asset("sample.hg3", false).is_some());
        ready.prefer_live_preloads(|name| name == "sample.hg3");
        assert!(ready.asset("sample.hg3", false).is_none());
        assert!(ready.exists("sample.hg3").is_none());
        let reused = ready.frame(shared.as_slice(), 0).unwrap()?.unwrap();
        assert!(reused.pixel_identity().matches(&frame));
        assert!(ready.frame(&copied, 0).is_none());
        Ok(())
    }

    #[test]
    fn second_demand_finishes_while_the_first_worker_is_blocked() -> Result<()> {
        if std::thread::available_parallelism().map_or(true, |cores| cores.get() < 3) {
            return Ok(());
        }
        struct Scratch(PathBuf);
        impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let scratch = Scratch(std::env::temp_dir().join(format!("cs2-image-pool-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())));
        std::fs::create_dir(&scratch.0).map_err(|_| native_state_error("test directory"))?;
        let resources = Arc::new(ResourceIndex::scan(&scratch.0)
            .map_err(|_| native_state_error("test resource scan"))?);
        let first: Arc<Slot> = Default::default();
        let second: Arc<Slot> = Default::default();
        let (release, gate) = mpsc::channel();
        let gate = Arc::new(Mutex::new(gate));
        // An explicit category directory is valid without a startup INT table;
        // the empty fixture deliberately has no category configuration.
        let request = || Arc::new(Request { operation: Operation::Resource, name: "image/absent.hg3".into(), raw: None, list: None, records: None, projection_frame: None, save_root: scratch.0.clone(),
            aliases: Some(Default::default()), initialized: true, cached: Default::default(), warm: vec![], ahead: vec![] });
        crate::resource_workers::submit(crate::resource_workers::Priority::Demand, Job { resources: resources.clone(), request: request(),
            slot: Arc::downgrade(&first), gate: Some(gate.clone()) }, run_job)
            .map_err(|_| native_state_error("test first job"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while gate.try_lock().is_ok() {
            assert!(Instant::now() < deadline, "first worker did not enter its gate");
            std::thread::yield_now();
        }
        crate::resource_workers::submit(crate::resource_workers::Priority::Demand, Job { resources, request: request(), slot: Arc::downgrade(&second),
            gate: None }, run_job)
            .map_err(|_| native_state_error("test second job"))?;
        while second.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "second demand stayed behind the blocked worker");
            std::thread::yield_now();
        }
        assert!(first.lock().unwrap().is_none());
        release.send(()).map_err(|_| native_state_error("test release worker"))?;
        while first.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "released first worker did not finish");
            std::thread::yield_now();
        }
        assert!(first.lock().unwrap().as_ref().unwrap().is_ok(), "first material preparation failed");
        assert!(second.lock().unwrap().as_ref().unwrap().is_ok(), "second material preparation failed");
        Ok(())
    }
}
