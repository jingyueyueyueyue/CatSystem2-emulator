//! Native710 demand preparation. Jobs own immutable resource snapshots only;
//! the original invocation alone publishes handles, cache entries and layers.
use super::*;
use cs2_runtime::{ResourceIndex, ResourceLocation, emote::EmoteArchiveVersion, resource_router::ResourceMode};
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

struct Charge(usize);
impl Charge {
    fn reserve() -> Option<Self> {
        USED.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |used| used.checked_add(MAX_JOB).filter(|&next| next <= MAX_POOL)).ok().map(|_| Self(MAX_JOB))
    }
    fn shrink(&mut self, bytes: usize) { USED.fetch_sub(self.0 - bytes, Ordering::AcqRel); self.0 = bytes; }
}
impl Drop for Charge { fn drop(&mut self) { USED.fetch_sub(self.0, Ordering::AcqRel); } }

struct Asset {
    name: String,
    source: Option<(ResourceCandidate, EmoteArchiveVersion)>,
    loaded: bool,
    bytes: Option<Arc<Vec<u8>>>,
    frames: BTreeMap<u32, Result<Option<RgbaFrame>>>,
}
pub(super) struct Ready {
    pub(super) name: Option<(String, u32)>,
    assets: Vec<Asset>,
    pub(super) aliases: Option<cs2_formats::animation_alias::AnimationAliases>,
    pub(super) configuration: Option<(bool, usize)>,
    setup: Option<(ResourceCandidate, Option<EmoteArchiveVersion>)>,
    pub(super) read_us: u128,
    pub(super) decode_us: u128,
    pub(super) wall_us: u128,
    pub(super) source_bytes: usize,
    pub(super) decoded_bytes: usize,
    pub(super) warm_hits: usize,
    _charge: Charge,
}
impl Ready {
    pub(super) fn asset(&self, name: &str, raw: bool) -> Option<Option<(String, Arc<Vec<u8>>)>> {
        self.assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(name)).map(|asset|
            asset.bytes.as_ref().filter(|bytes| raw || !bytes.is_empty()).map(|bytes|
                (asset.source.as_ref().map_or_else(|| name.to_owned(), |(source, _)| source.name.clone()), bytes.clone())))
    }
    pub(super) fn exists(&self, name: &str) -> Option<bool> {
        self.assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(name)).map(|asset| asset.source.is_some())
    }
    pub(super) fn frame(&self, bytes: &[u8], id: u32) -> Option<Result<Option<RgbaFrame>>> {
        // Ready::asset lends clones of these retained immutable allocations.
        // Exact slice identity proves the matching decode without rescanning
        // a potentially large encoded HG for every animation frame. A copied
        // slice safely falls back to the normal decoder instead of guessing.
        self.assets.iter().find(|asset| asset.bytes.as_ref().is_some_and(|source| std::ptr::eq(source.as_slice(), bytes)))?
            .frames.get(&id).cloned()
    }
    fn validate(&self, resources: &ResourceIndex) -> Result<()> {
        let mut versions = Versions::default();
        for asset in &self.assets {
            let current = resources.resolve_mode_candidate(&asset.name, ResourceMode::LooseFirst)
                .map_err(|_| native_state_error("image material source routing changed"))?;
            let current = current.map(|source| versions.observe(source).map(|stamp| (source.clone(), stamp))
                .ok_or_else(|| native_state_error("image material source version unavailable during publication"))).transpose()?;
            if current != asset.source { return Err(native_state_error("image material source changed during preparation")); }
        }
        if let Some((source, version)) = &self.setup
            && versions.observe(source) != *version {
            return Err(native_state_error("image material setup.xml changed during preparation"));
        }
        Ok(())
    }
}

struct Request {
    name: String,
    save_root: PathBuf,
    aliases: Option<cs2_formats::animation_alias::AnimationAliases>,
    initialized: bool,
    cached: std::collections::BTreeSet<String>,
    warm: Vec<(Arc<[u8]>, RgbaFrame)>,
}
type Slot = Mutex<Option<Result<Ready>>>;
struct Pending { started: Instant, request: Option<Request>, slot: Arc<Slot> }
struct Job { resources: Arc<ResourceIndex>, request: Request, slot: Weak<Slot>, charge: Charge,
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
    pub(super) fn has_pending(&self) -> bool { !self.pending.is_empty() }
    pub(super) fn cancel(&mut self, owner: u32) { self.pending.remove(&owner); }
    pub(super) fn saved(&self, owner: u32) -> bool { self.pending.contains_key(&owner) }
    pub(super) fn begin(&mut self, owner: u32, name: String, save_root: PathBuf,
        aliases: Option<cs2_formats::animation_alias::AnimationAliases>, initialized: bool,
        cached: std::collections::BTreeSet<String>, warm: Vec<(Arc<[u8]>, RgbaFrame)>) -> Result<()> {
        if self.pending.len() >= MAX_PENDING { return Err(native_state_error("too many pending image materials")); }
        self.pending.insert(owner, Pending { started: Instant::now(), slot: Arc::new(Mutex::new(None)),
            request: Some(Request { name, save_root, aliases, initialized, cached, warm }) });
        Ok(())
    }
    pub(super) fn poll(&mut self, owner: u32, resources: Arc<ResourceIndex>) -> Result<Option<Ready>> {
        let pending = self.pending.get_mut(&owner).expect("retained image invocation");
        let result = pending.slot.try_lock().ok().and_then(|mut slot| slot.take());
        if let Some(result) = result {
            self.pending.remove(&owner);
            let ready = result?;
            ready.validate(&resources)?;
            return Ok(Some(ready));
        }
        if pending.started.elapsed() >= TIMEOUT {
            self.pending.remove(&owner);
            return Err(native_state_error("image material preparation timed out"));
        }
        if pending.request.is_none() { return Ok(None); }
        let Some(charge) = Charge::reserve() else { return Ok(None); };
        let job = Job { resources, request: pending.request.take().unwrap(), slot: Arc::downgrade(&pending.slot), charge,
            #[cfg(test)] gate: self.gate.clone(),
        };
        if let Err(job) = crate::resource_workers::submit(crate::resource_workers::Priority::Demand, job, run_job) {
            pending.request = Some(job.request);
        }
        Ok(None)
    }
}

fn run_job(job: Job) {
    if job.slot.strong_count() == 0 { return; }
    #[cfg(test)] if let Some(gate) = &job.gate { let _ = gate.lock().unwrap().recv(); }
    if job.slot.strong_count() == 0 { return; }
    let result = prepare(&job.resources, job.request, job.charge, &job.slot);
    if let Some(slot) = job.slot.upgrade() && let Ok(mut slot) = slot.lock() { *slot = Some(result); }
}

/// Each transaction observes one physical file once, including archives that
/// contain many companion assets. Publication creates a fresh transaction.
#[derive(Default)]
struct Versions(BTreeMap<PathBuf, Option<std::fs::Metadata>>);
impl Versions {
    fn observe(&mut self, candidate: &ResourceCandidate) -> Option<EmoteArchiveVersion> {
        let path = match &candidate.location {
            ResourceLocation::Archive { path, .. } | ResourceLocation::File { path } => path,
        };
        let metadata = self.0.entry(path.clone()).or_insert_with(|| std::fs::metadata(path).ok());
        EmoteArchiveVersion::observe_metadata(candidate, metadata.as_ref()?)
    }
}

struct WarmFrame { source: Arc<[u8]>, digest: String, frame: RgbaFrame }
struct Builder<'a> { versions: Versions, resources: &'a ResourceIndex, ready: Ready, owner: &'a Weak<Slot>, warm: Vec<WarmFrame> }
impl Builder<'_> {
    // Existence queries must not open the companion payload: the original
    // returns a missing image before trying to read or parse its ANM file.
    fn probe(&mut self, name: &str) -> Result<bool> {
        if let Some(asset) = self.ready.assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(name)) { return Ok(asset.source.is_some()); }
        let candidate = self.resources.resolve_mode_candidate(name, ResourceMode::LooseFirst)
            .map_err(|_| native_state_error("image animation resource routing failed"))?;
        let source = candidate.map(|candidate| self.versions.observe(candidate)
            .map(|stamp| (candidate.clone(), stamp)).ok_or_else(|| native_state_error("image material source version unavailable"))).transpose()?;
        let exists = source.is_some();
        self.ready.assets.push(Asset { name: name.to_owned(), source, loaded: false, bytes: None, frames: BTreeMap::new() });
        Ok(exists)
    }
    fn read(&mut self, name: &str, cst: bool) -> Result<Option<Arc<Vec<u8>>>> {
        if let Some(asset) = self.ready.assets.iter().find(|asset| asset.loaded && asset.name.eq_ignore_ascii_case(name)) { return Ok(asset.bytes.clone()); }
        if self.owner.strong_count() == 0 { return Err(native_state_error("image material cancelled")); }
        if name.encode_utf16().count() >= 260 { return Err(native_state_error("image manager name exceeds 259 UTF-16 units")); }
        let started = Instant::now();
        let candidate = self.resources.resolve_mode_candidate(name, ResourceMode::LooseFirst)
            .map_err(|_| native_state_error(if cst { "CST resource routing failed" } else { "image resource routing failed" }))?.cloned();
        let mut asset = Asset { name: name.to_owned(), source: None, loaded: true, bytes: None, frames: BTreeMap::new() };
        if let Some(candidate) = candidate {
            if candidate.size > MAX_FILE as u64 { return Err(native_state_error(if cst { "CST resource exceeds 64 MiB" } else { "image manager resource exceeds 64 MiB" })); }
            let version = self.versions.observe(&candidate).ok_or_else(|| native_state_error("image material source version unavailable"))?;
            asset.source = Some((candidate.clone(), version));
            let remaining = MAX_SOURCE.saturating_sub(self.ready.source_bytes).min(MAX_FILE);
            let bytes = match self.resources.read_candidate_bounded(&candidate, remaining) {
                Ok(Some(bytes)) => Some(bytes),
                Ok(None) => return Err(native_state_error("image material source bytes exceed bounded preparation pool")),
                Err(RuntimeError::ResourceNotFound(_)) if !cst => None,
                Err(RuntimeError::Io { source, .. }) if !cst && (source.kind() == std::io::ErrorKind::NotFound || source.kind() == std::io::ErrorKind::PermissionDenied) => None,
                Err(_) => return Err(native_state_error(if cst { "CST resource read failed" } else { "image manager resource read failed" })),
            };
            if let Some(bytes) = bytes { self.ready.source_bytes += bytes.len(); asset.bytes = Some(Arc::new(bytes)); }
        }
        self.ready.read_us += started.elapsed().as_micros();
        let bytes = asset.bytes.clone();
        if let Some(previous) = self.ready.assets.iter_mut().find(|previous| previous.name.eq_ignore_ascii_case(name)) { *previous = asset; }
        else { self.ready.assets.push(asset); }
        Ok(bytes)
    }
    fn aliases(&mut self) -> Result<&cs2_formats::animation_alias::AnimationAliases> {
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
    fn animation(&mut self, name: &str) -> Result<Option<String>> {
        let anm = with_extension(name, Some("anm"));
        if self.probe(&anm)? { return Ok(Some(anm)); }
        let start = name.rfind(['/', '\\']).filter(|&at| at > 0).map_or(0, |at| at + 1);
        let key = with_extension(&name[start..], None);
        let (key, _, invalid) = encoding_rs::SHIFT_JIS.encode(&key);
        if invalid || key.len() >= 256 { return Err(native_state_error("image animation alias key exceeds CP932 capacity")); }
        let alias = self.aliases()?.resolve(&key).map(<[u8]>::to_vec);
        let Some(alias) = alias else { return Ok(None); };
        let alias = crate::ScriptTextEncoding::Cp932.decode(&alias);
        let names = self.resources.category_names(b"image", &alias).map_err(|_| native_state_error("image animation alias category resolution failed"))?;
        for name in names { let anm = with_extension(&name, Some("anm")); if self.probe(&anm)? { return Ok(Some(anm)); } }
        Ok(None)
    }
    fn decode(&mut self, name: &str, id: u32) -> Result<bool> {
        let Some(bytes) = self.read(name, false)? else { return Ok(false); };
        if bytes.is_empty() { return Ok(false); }
        // Resolve a predecoded source once per encoded asset. Each warm entry
        // carries an immutable lease and a fixed-size digest; no multi-megabyte
        // equality per frame.
        let warm = if id == 0 && self.warm.iter().any(|entry| entry.source.len() == bytes.len()) {
            self.warm.iter().find(|entry| std::ptr::eq(entry.source.as_ref(), bytes.as_slice()))
                .or_else(|| {
                    let digest = cs2_script::sha256(&bytes);
                    self.warm.iter().find(|entry| entry.source.len() == bytes.len() && entry.digest == digest)
                }).map(|entry| entry.frame.clone())
        } else { None };
        if self.owner.strong_count() == 0 { return Err(native_state_error("image material cancelled")); }
        let started = Instant::now();
        let result = if let Some(frame) = warm { self.ready.warm_hits += 1; Ok(Some(frame)) }
            else { check_decode_budget(&bytes, id, MAX_DECODED.saturating_sub(self.ready.decoded_bytes))?; decode_image_frame(&bytes, id) };
        let has_frame = matches!(&result, Ok(Some(_)));
        if let Ok(Some(frame)) = &result {
            self.ready.decoded_bytes = self.ready.decoded_bytes.checked_add(frame.pixels().len()).filter(|&bytes| bytes <= MAX_DECODED)
                .ok_or_else(|| native_state_error("image material decoded frames exceed 256 MiB"))?;
        }
        self.ready.decode_us += started.elapsed().as_micros();
        self.ready.assets.iter_mut().find(|asset| asset.name.eq_ignore_ascii_case(name)).unwrap().frames.insert(id, result);
        Ok(has_frame)
    }
    fn configuration(&mut self, save_root: &std::path::Path) -> Result<()> {
        self.aliases()?;
        let mut megabytes = self.resources.startup_configuration().map_err(|_| native_state_error("image cache startup XML read/parse failed"))?
            .map_or(32, |startup| startup.integer(&[b"document", b"APP", b"imgcache"], 32) as u32);
        let path = save_root.join("setup.xml");
        let source = ResourceCandidate { name: "setup.xml".into(), location: ResourceLocation::File { path: path.clone() }, size: 0, priority: 0 };
        self.ready.setup = Some((source.clone(), EmoteArchiveVersion::observe(&source)));
        match std::fs::File::open(path) {
            Ok(file) => {
                use std::io::Read;
                let mut bytes = Vec::new(); file.take((MAX_FILE + 1) as u64).read_to_end(&mut bytes).map_err(|_| native_state_error("image cache private setup.xml read failed"))?;
                if bytes.len() > MAX_FILE { return Err(native_state_error("image cache private setup.xml exceeds 64 MiB")); }
                let user = ConfigXml::parse_runtime(&bytes).map_err(|_| native_state_error("image cache private setup.xml is malformed"))?;
                megabytes = user.integer(&[b"document", b"ETC", b"imgcache"], megabytes as i32) as u32;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(_) => return Err(native_state_error("image cache private setup.xml read failed")),
        }
        let capacity = megabytes.wrapping_shl(20) as usize;
        if capacity > MAX_CACHE { return Err(native_state_error("configured image cache exceeds portable 256 MiB limit")); }
        self.ready.configuration = Some((megabytes != 0, capacity)); Ok(())
    }
}

fn prepare(resources: &ResourceIndex, request: Request, charge: Charge, owner: &Weak<Slot>) -> Result<Ready> {
    let started = Instant::now();
    let names = resources.category_names(b"image", &request.name).map_err(|_| native_state_error("native 710 image category resolution failed"))?;
    let warm = request.warm.into_iter().map(|(source, frame)| WarmFrame {
        digest: cs2_script::sha256(&source), source, frame,
    }).collect();
    let mut builder = Builder { versions: Versions::default(), resources, owner, warm, ready: Ready { name: None, assets: vec![], aliases: request.aliases,
        configuration: None, setup: None, read_us: 0, decode_us: 0, wall_us: 0, source_bytes: 0, decoded_bytes: 0, warm_hits: 0, _charge: charge } };
    if let Some(name) = names.first() {
        let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(name);
        if invalid { return Err(native_state_error("native 710 completed name is not CP932")); }
        let (name, id) = crate::image_pixels::image_reference(&encoded)?;
        let name = crate::sound_native::decode_name(crate::ScriptTextEncoding::Cp932, &name)?;
        let (parts, extension) = image_plan_components(&name);
        if parts.len() > 65 { return Err(native_state_error("native 710 exceeds 64 layer selectors")); }
        let mut physical = Vec::new();
        if parts.len() <= 1 { physical.push((name.clone(), id)); }
        else {
            for (index, selector) in parts[1..].iter().enumerate() {
                let (encoded, _, invalid) = encoding_rs::SHIFT_JIS.encode(selector);
                let first = encoded[0];
                if invalid || !first.is_ascii() { return Err(native_state_error("native 710 layer selector is not an ASCII first byte")); }
                if first != b'0' { physical.push((format!("{}_{}{}.{}", parts[0], "0".repeat(index), char::from(first), extension), 0)); }
            }
        }
        for (physical, id) in physical {
            let animation = builder.animation(&physical)?;
            let animated = animation.is_some();
            if !animated && !request.initialized && builder.ready.configuration.is_none() { builder.configuration(&request.save_root)?; }
            if animated || !request.cached.contains(&ImageManager::key(&physical, id)) {
                let has_frame = builder.decode(&physical, id)?;
                if has_frame && let Some(animation) = animation { builder.read(&animation, false)?; }
            }
        }
        builder.ready.name = Some((name, id));
    }
    builder.ready.validate(resources)?;
    builder.ready.wall_us = started.elapsed().as_micros();
    builder.ready._charge.shrink(builder.ready.source_bytes + builder.ready.decoded_bytes);
    Ok(builder.ready)
}

fn check_decode_budget(bytes: &[u8], id: u32, remaining: usize) -> Result<()> {
    if bytes.starts_with(b"HG-") {
        if let Ok(file) = HgFile::parse(bytes) {
            let selected = file.frames.iter().find(|frame| frame.id == id).or_else(|| file.frames.first());
            if let Some(frame) = selected {
                let size = u64::from(frame.width).checked_mul(u64::from(frame.height)).and_then(|size| size.checked_mul(4)).unwrap_or(u64::MAX);
                let inflated = match &frame.encoded_image {
                    Some(image) => u64::from(image.alpha_decompressed_length.unwrap_or(0)),
                    None => cs2_formats::hg::native_image_slices(frame, bytes).ok().map(|slices| slices.iter().map(|slice|
                        u64::from(slice.image.decompressed_data_length) + u64::from(slice.image.decompressed_command_length)).sum()).unwrap_or(0),
                };
                if size > remaining as u64 || inflated > MAX_DECODED as u64 { return Err(native_state_error("image material decode exceeds bounded preparation pool")); }
            }
        }
    } else if remaining < MAX_PIXELS {
        let pixel_bytes = |width: u32, height: u32| u64::from(width).checked_mul(u64::from(height)).and_then(|size| size.checked_mul(4)).unwrap_or(u64::MAX);
        let size = if bytes.starts_with(b"BM") { bytes.get(18..26).map(|v| pixel_bytes(u32::from_le_bytes(v[..4].try_into().unwrap()), u32::from_le_bytes(v[4..].try_into().unwrap()))) }
            else { cs2_formats::jpeg::JpegMetadata::parse(bytes).ok().map(|m| pixel_bytes(m.width, m.height)) };
        if size.is_some_and(|size| size > remaining as u64) { return Err(native_state_error("image material decode exceeds bounded preparation pool")); }
    }
    Ok(())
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
            let source: Arc<[u8]> = Arc::from(bytes.as_slice());
            let frame = RgbaFrame::from_rgba8(1, 1, vec![90, 80, 70, 255])
                .map_err(|_| native_state_error("test warm frame"))?;
            vec![WarmFrame { digest: cs2_script::sha256(&source), source, frame }]
        } else { vec![] };
        let mut builder = Builder { versions: Versions::default(), resources: &resources,
            owner: &Arc::downgrade(&owner), warm, ready: Ready { name: None, assets: vec![], aliases: Some(Default::default()),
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
    fn prepared_frames_accept_only_the_retained_immutable_allocation() -> Result<()> {
        let bytes = Arc::new(vec![1, 2, 3, 4]);
        let frame = RgbaFrame::from_rgba8(1, 1, vec![10, 20, 30, 255])
            .map_err(|_| native_state_error("test frame"))?;
        let ready = Ready { name: None, aliases: None, configuration: None, setup: None,
            assets: vec![Asset { name: "sample.hg3".into(), source: None, loaded: true,
                bytes: Some(bytes.clone()), frames: BTreeMap::from([(0, Ok(Some(frame.clone())))]) }],
            read_us: 0, decode_us: 0, wall_us: 0, source_bytes: 0, decoded_bytes: 0,
            warm_hits: 0, _charge: Charge(0) };
        let shared = bytes.clone();
        let actual = ready.frame(shared.as_slice(), 0).unwrap()?.unwrap();
        assert!(actual.pixel_identity().matches(&frame));
        assert!(ready.frame(shared.as_slice(), 1).is_none());
        assert!(ready.frame(&bytes[..3], 0).is_none());
        let copied = bytes.as_ref().clone();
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
        let request = || Request { name: "image/absent.hg3".into(), save_root: scratch.0.clone(),
            aliases: Some(Default::default()), initialized: true, cached: Default::default(), warm: vec![] };
        crate::resource_workers::submit(crate::resource_workers::Priority::Demand, Job { resources: resources.clone(), request: request(),
            slot: Arc::downgrade(&first), charge: Charge(0), gate: Some(gate.clone()) }, run_job)
            .map_err(|_| native_state_error("test first job"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while gate.try_lock().is_ok() {
            assert!(Instant::now() < deadline, "first worker did not enter its gate");
            std::thread::yield_now();
        }
        crate::resource_workers::submit(crate::resource_workers::Priority::Demand, Job { resources, request: request(), slot: Arc::downgrade(&second),
            charge: Charge(0), gate: None }, run_job)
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
