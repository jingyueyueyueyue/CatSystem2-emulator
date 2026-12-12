//! Bounded cancellable background resource reads. Dropping a window revokes
//! queued jobs/results; an already-started read may finish within its byte cap.
use super::*;
use crate::resource_workers::{self, Priority};
use std::time::{Duration, Instant};

pub(super) const MAX_AHEAD: usize = 20;
const MAX_RESOURCE: usize = 32 * 1024 * 1024;
const MAX_AHEAD_BYTES: usize = 128 * 1024 * 1024;
const MAX_CONFIG: usize = 4 * 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AheadRequest { Named(String), M2Spec(Vec<u8>) }
impl AheadRequest {
    fn matches(&self, other: &Self) -> bool {
        match (self,other) { (Self::Named(a),Self::Named(b)) => a.eq_ignore_ascii_case(b),
            _ => self == other }
    }
}
#[derive(Debug)]
enum ReadResult { Pending, Done(Option<PreparedResource>) }
#[derive(Debug, Clone)]
struct Entry {
    request: AheadRequest,
    stamp: Option<ResourceStamp>,
    reserved: usize,
    result: Arc<Mutex<ReadResult>>,
    ready: Option<PreparedResource>,
    submitted: bool,
    finished: bool,
    warmed: bool,
}
#[derive(Debug)]
struct Job {
    reader: Arc<PreloadReader>,
    request: AheadRequest,
    result: Weak<Mutex<ReadResult>>,
    limit: usize,
}
#[derive(Debug, Clone, Default)]
pub(super) struct ReadAhead {
    entries: Vec<Entry>,
    host_budget: Option<usize>,
    window: Vec<AheadRequest>,
    refreshed: Option<Instant>,
    diagnostics: Vec<&'static str>,
    notes: Vec<&'static str>,
}
impl ReadAhead {
    pub(super) fn set_host_budget(&mut self, bytes: usize) {
        let limit = bytes.min(MAX_AHEAD_BYTES);
        self.host_budget = Some(limit);
        self.refreshed = None;
        if limit == 0 {
            self.entries.clear();
            self.window.clear();
            return;
        }
        let mut left = limit;
        self.entries.retain(|entry| {
            let Some(remaining) = left.checked_sub(entry.reserved) else { return false; };
            left = remaining;
            true
        });
    }

    #[cfg(test)]
    pub(super) fn update(&mut self, resources: &ResourceIndex, names: &[String]) {
        self.update_requests(resources, &names.iter().cloned().map(AheadRequest::Named).collect::<Vec<_>>(), &mut None);
    }
    pub(super) fn update_requests(&mut self, resources: &ResourceIndex, requests: &[AheadRequest],
        reader: &mut Option<Arc<PreloadReader>>) {
        if self.host_budget == Some(0) { return; }
        let requested = &requests[..requests.len().min(MAX_AHEAD)];
        let changed = requested != self.window;
        if !changed && requested.is_empty() { return; }
        let now = Instant::now();
        if changed || (!requested.is_empty() && self.refreshed.is_none_or(|then| now.duration_since(then) >= REFRESH_INTERVAL)) {
            if changed { requested.clone_into(&mut self.window); }
            self.refresh(resources, requested);
            self.refreshed = Some(now);
        }
        if self.entries.is_empty() { return; }
        let mut queue_full = false;
        let mut ready = 0;
        let mut failed = 0;
        for entry in &mut self.entries {
            if !entry.finished {
                if let Ok(mut slot) = entry.result.try_lock()
                    && let ReadResult::Done(result) = &mut *slot {
                    entry.ready = result.take().filter(|resource| resource.is_current()
                        && entry.stamp.as_ref().is_none_or(|stamp| stamp == &resource.stamp));
                    entry.finished = true;
                    ready += usize::from(entry.ready.is_some());
                    failed += usize::from(entry.ready.is_none());
                }
            }
            if entry.submitted || queue_full { continue; }
            let job = Job { reader: PreloadReader::shared(reader, resources), request: entry.request.clone(),
                result: Arc::downgrade(&entry.result), limit: entry.reserved };
            entry.submitted = resource_workers::submit(Priority::Ahead, job, run_read).is_ok();
            queue_full = !entry.submitted;
        }
        if ready != 0 { self.note("read-ready (images/audio/model consumers enabled)"); }
        if failed != 0 { self.note("read-miss/routing/budget"); }
    }

    fn refresh(&mut self, resources: &ResourceIndex, requests: &[AheadRequest]) {
        let budget = self.host_budget.unwrap_or(MAX_AHEAD_BYTES);
        let previous_count = self.entries.len();
        self.entries.retain(|entry| requests.iter().any(|request| entry.request.matches(request)));
        if self.entries.len() < previous_count { self.note("window-cancelled"); }
        let mut reserved = self.entries.iter().map(|entry| entry.reserved).sum::<usize>();
        for (position, request) in requests.iter().enumerate() {
            if requests[..position].iter().any(|other| other.matches(request)) { continue; }
            let stamp = match request {
                AheadRequest::Named(name) => resources.with_open_resource(name, ResourceMode::LooseFirst,
                    |candidate, metadata, _| ResourceStamp::observe_metadata(candidate, metadata))
                    .ok().flatten().flatten(),
                AheadRequest::M2Spec(_) => None,
            };
            if let Some(index) = self.entries.iter().position(|entry| entry.request.matches(request)) {
                let old = &self.entries[index];
                let changed_spec = matches!(request, AheadRequest::M2Spec(_))
                    && old.ready.as_ref().is_some_and(|resource| !resource.is_current());
                // A transient read error can leave the same file stamp.
                // An unresolved model spec has no file to retry here.
                let missed = stamp.is_some() && old.finished && old.ready.is_none();
                if old.stamp == stamp && !changed_spec && !missed { continue; }
                reserved -= self.entries.remove(index).reserved;
            }
            let bytes = match request {
                AheadRequest::Named(_) => match stamp.as_ref().and_then(|s| usize::try_from(s.payload_size()).ok()) {
                    Some(size) => size, None => continue,
                },
                AheadRequest::M2Spec(_) => MAX_RESOURCE,
            };
            if bytes > MAX_RESOURCE || reserved.saturating_add(bytes) > budget {
                self.note("byte-budget"); continue;
            }
            reserved += bytes;
            self.entries.push(Entry { request: request.clone(), stamp, reserved: bytes,
                result: Arc::new(Mutex::new(ReadResult::Pending)), ready: None, submitted: false, finished: false, warmed: false });
        }
    }
    fn note(&mut self, reason: &'static str) {
        if self.diagnostics.len() < 16 && !self.diagnostics.contains(&reason) {
            self.diagnostics.push(reason); self.notes.push(reason);
        }
    }
    pub(super) fn drain_notes(&mut self) -> Vec<&'static str> { std::mem::take(&mut self.notes) }
    pub(super) fn stats(&self) -> (usize, usize, usize) {
        (self.entries.len(),self.resources().count(),self.entries.iter().map(|entry|entry.reserved).sum())
    }
    pub(super) fn newly_ready(&mut self) -> impl Iterator<Item=&PreparedResource> {
        self.entries.iter_mut().filter_map(|entry| {
            if entry.warmed { return None; }
            let resource = entry.ready.as_ref()?;
            entry.warmed = true;
            Some(resource)
        })
    }
    pub(super) fn cached(&self, name: &str) -> Option<&PreparedResource> {
        self.resources().find(|resource| resource.name.eq_ignore_ascii_case(name) && resource.is_current())
    }
    pub(super) fn resources(&self) -> impl Iterator<Item=&PreparedResource> {
        self.entries.iter().filter_map(|entry| entry.ready.as_ref())
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize { self.entries.len() }
}
fn run_read(job: Job) {
    if job.result.strong_count() == 0 { return; }
    let name = match &job.request {
        AheadRequest::Named(name) => Some(name.clone()),
        AheadRequest::M2Spec(spec) => resolve_m2_name(&job.reader.resources, spec),
    };
    if job.result.strong_count() == 0 { return; }
    let resource = name.and_then(|name| job.reader.read(&name, job.limit).ok().flatten());
    let audio = resource.as_ref().filter(|resource| {
        resource.bytes.starts_with(b"OggS") || resource.bytes.starts_with(b"RIFF")
    }).map(|resource| (Arc::downgrade(&resource.bytes), resource.name.clone()));
    if let Some(result) = job.result.upgrade() && let Ok(mut slot) = result.lock() {
        *slot = ReadResult::Done(resource);
    }
    if let Some((bytes, name)) = audio {
        // Publish the read result immediately. Audio warming is opportunistic
        // decode work below ahead reads and demand work in the shared queue.
        let _ = resource_workers::submit(Priority::Prefetch, (bytes, name, job.result), |(bytes, name, owner)| {
            if owner.strong_count() != 0 && let Some(bytes) = bytes.upgrade() {
                let _ = crate::audio_decode::prepare_named_audio(bytes, &name);
            }
        });
    }
}

/// Resolve only the immutable profile selection required to name the PSZ.
/// Controller construction, random seeds and difference files are demand work.
fn resolve_m2_name(resources: &ResourceIndex, spec: &[u8]) -> Option<String> {
    use cs2_runtime::emote::{CpuM2Config, CpuM2LoadSpec};
    let read = |category: &[u8], name: &[u8]| -> Option<Vec<u8>> {
        let name=String::from_utf8(crate::cp932_to_utf8(name)).ok()?;
        for name in resources.category_names(category,&name).ok()? {
            let Some(bytes) = resources.read_mode_bounded(&name, ResourceMode::LooseFirst, MAX_CONFIG).ok()?
                else { continue; };
            return bytes.ok()?;
        }
        None
    };
    let single = |config: &CpuM2Config, section: &[u8]| -> Option<Vec<u8>> {
        let rows=config.records(section);
        (rows.len()==1 && rows[0].len()==1).then(||rows[0][0].clone())
    };
    let view=CpuM2Config::parse_cp932(&read(b"m2config",b"m2view.cnf")?).ok()?;
    let profile_category=single(&view,b"profilepath")?;
    let data_category=single(&view,b"datapath")?;
    let extension=single(&view,b"dataext")?;
    let spec=CpuM2LoadSpec::parse_unquoted(spec).ok()?;
    let filename=view.profile_file(&spec.profile_alias_cp932).ok()?;
    let profile=CpuM2Config::parse_cp932(&read(&profile_category,filename)?).ok()?;
    let selection=profile.select_profile(spec.chara_id,spec.motion_id).ok()?;
    let mut name=selection.resource_stem_cp932;
    name.push(b'.'); name.extend_from_slice(&extension);
    let name=String::from_utf8(crate::cp932_to_utf8(&name)).ok()?;
    let category=if data_category.eq_ignore_ascii_case(b"psz")
        && resources.optional_category_names(b"m2psb","probe").ok()?.is_some() { b"m2psb".as_slice() } else { &data_category };
    resources.category_names(category,&name).ok()?.into_iter().find(|name|
        resources.resolve_mode_candidate(name,ResourceMode::LooseFirst).ok().flatten().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (std::path::PathBuf, ResourceIndex) {
        let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!("cs2-ahead-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("pic.hg3"),b"prepared image").unwrap();
        std::fs::write(root.join("voice.ogg"),b"prepared audio").unwrap();
        let resources=ResourceIndex::scan(&root).unwrap();
        (root,resources)
    }
    #[test]
    fn read_ahead_deduplicates_cancels_and_exposes_real_cached_bytes() {
        let (root,resources)=fixture();
        let names=vec!["pic.hg3".to_owned(),"PIC.HG3".to_owned(),"voice.ogg".to_owned()];
        let mut cache=ReadAhead::default();
        cache.update(&resources,&names);
        assert_eq!(cache.len(),2);
        for _ in 0..200 {
            cache.update(&resources,&names);
            if cache.cached("voice.ogg").is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(cache.cached("pic.hg3").unwrap().bytes.as_slice(), b"prepared image");
        assert_eq!(cache.cached("voice.ogg").unwrap().bytes.as_slice(), b"prepared audio");
        cache.update(&resources,&[]);
        assert_eq!(cache.len(),0);
        assert!(cache.cached("voice.ogg").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn read_ahead_emits_one_warm_event_per_source_version() {
        let (root,resources) = fixture();
        let names = vec!["pic.hg3".to_owned()];
        let mut cache = ReadAhead::default();
        for _ in 0..200 {
            cache.update(&resources,&names);
            if cache.cached("pic.hg3").is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(cache.newly_ready().count(),1);
        for _ in 0..20 {
            cache.update(&resources,&names);
            assert_eq!(cache.newly_ready().count(),0,"a frame tick must not resubmit HG3 decode");
        }
        std::fs::write(root.join("pic.hg3"),b"new resource version").unwrap();
        for _ in 0..200 {
            cache.update(&resources,&names);
            if cache.cached("pic.hg3").is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(cache.newly_ready().count(),1);
        cache.update(&resources,&[]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_ahead_retries_a_transient_miss_at_refresh() {
        let (root, resources) = fixture();
        let window = [AheadRequest::Named("pic.hg3".into())];
        let mut cache = ReadAhead::default();
        cache.refresh(&resources, &window);
        let entry = &mut cache.entries[0];
        entry.submitted = true;
        entry.finished = true;
        let previous = Arc::downgrade(&entry.result);
        cache.refresh(&resources, &window);
        assert!(previous.upgrade().is_none());
        assert_eq!(cache.len(), 1);
        assert!(!cache.entries[0].submitted);
        assert!(!cache.entries[0].finished);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_ahead_rejects_oversized_files_before_submitting_io() {
        let (root,_) = fixture();
        std::fs::File::create(root.join("huge.bin")).unwrap().set_len((MAX_RESOURCE+1) as u64).unwrap();
        let resources = ResourceIndex::scan(&root).unwrap();
        let mut cache = ReadAhead::default();
        let mut reader = None;
        cache.update_requests(&resources, &[AheadRequest::Named("huge.bin".into())], &mut reader);
        assert_eq!(cache.len(),0);
        assert!(reader.is_none());
        assert!(cache.drain_notes().contains(&"byte-budget"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_ahead_rejects_stale_sources_and_limits_candidate_count() {
        let (root,resources)=fixture();
        let names=vec!["pic.hg3".to_owned()];
        let mut cache=ReadAhead::default();
        for _ in 0..200 {
            cache.update(&resources,&names);
            if cache.cached("pic.hg3").is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(cache.cached("pic.hg3").is_some());
        std::fs::write(root.join("pic.hg3"),b"changed file identity").unwrap();
        assert!(cache.cached("pic.hg3").is_none());
        cache.update(&resources,&(0..100).map(|i|format!("resource{i}")).collect::<Vec<_>>());
        assert!(cache.len() <= 20);
        cache.update(&resources,&[]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
