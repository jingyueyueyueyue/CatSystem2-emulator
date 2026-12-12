//! Immutable source leases and bounded FES frame reuse. A fresh route/version
//! observation guards each lease; equal-length reloads use exact byte comparison.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicUsize, Ordering}};
use anyhow::{Context, Result};
use cs2_formats::HgFile;
use cs2_renderer::RgbaFrame;
use cs2_runtime::{ResourceIndex, ResourceCandidate, ResourceStamp};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_SOURCES: usize = 16;
const MAX_FRAMES_PER_SOURCE: usize = 128;
type Decoded = (RgbaFrame, [i32; 2], [i32; 2]);
static PREFETCH_BYTES: AtomicUsize = AtomicUsize::new(0);
struct PrefetchCharge(usize);
impl PrefetchCharge {
    fn reserve(bytes: usize, budget: usize) -> Option<Self> {
        PREFETCH_BYTES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used|
            used.checked_add(bytes).filter(|&next| next <= budget)).ok().map(|_| Self(bytes))
    }
}
impl Drop for PrefetchCharge { fn drop(&mut self) { PREFETCH_BYTES.fetch_sub(self.0, Ordering::AcqRel); } }
struct Prefetched { id: u32, finished: bool, decoded: Option<Decoded>, charge: Arc<PrefetchCharge> }
type Ahead = Mutex<Vec<Prefetched>>;
struct PrefetchJob { bytes: Arc<Vec<u8>>, frame: cs2_formats::HgFrame, slot: Weak<Ahead>, charge: Arc<PrefetchCharge> }
fn run_prefetch(job: PrefetchJob) {
    // The queued job and its pending entry share one reservation. Demand
    // or a budget trim can remove the entry before the worker starts.
    if Arc::strong_count(&job.charge) == 1 { return; }
    let decoded = job.frame.decode_pixels_rgba8(&job.bytes).ok().and_then(|pixels|
        RgbaFrame::from_rgba8(job.frame.width, job.frame.height, pixels).ok())
        .map(|image| (image, job.frame.offset, job.frame.base));
    if let Some(slot) = job.slot.upgrade() && let Ok(mut slot) = slot.lock()
        && let Some(entry) = slot.iter_mut().find(|entry| Arc::ptr_eq(&entry.charge, &job.charge)) {
        entry.decoded = decoded; entry.finished = true;
    }
}

struct Source {
    bytes: Arc<Vec<u8>>, directory: HgFile, directory_bytes: usize,
    frames: VecDeque<(u32, Decoded)>, retained_bytes: usize, ahead: Arc<Ahead>,
}
struct Lease { candidate: ResourceCandidate, version: ResourceStamp, bytes: Weak<Vec<u8>> }
pub(super) struct HgFrameCache {
    sources: VecDeque<Source>, leases: VecDeque<Lease>, retained_bytes: usize, budget: usize,
}
impl Default for HgFrameCache { fn default() -> Self { Self::with_budget(MAX_BYTES) } }
impl HgFrameCache {
    fn with_budget(budget: usize) -> Self {
        Self { sources: VecDeque::new(), leases: VecDeque::new(), retained_bytes: 0, budget }
    }
    fn set_budget(&mut self, budget: usize) {
        let budget = budget.min(MAX_BYTES);
        if budget < self.budget {
            for source in &mut self.sources {
                // These entries are speculative only. Active frames have their
                // own shared pixels, independent of the reusable source cache.
                source.ahead.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
            while self.retained_bytes > budget {
                let Some(oldest) = self.sources.pop_front() else { break; };
                self.retained_bytes -= oldest.retained_bytes;
            }
        }
        self.budget = budget;
    }
    fn read(&mut self, resources: &ResourceIndex, candidate: &ResourceCandidate) -> Result<Arc<Vec<u8>>> {
        let before = ResourceStamp::observe(candidate).context("FES source version unavailable")?;
        if let Some(lease) = self.leases.iter().find(|lease| lease.candidate == *candidate && lease.version == before)
            && let Some(bytes) = lease.bytes.upgrade() { return Ok(bytes); }
        let bytes = Arc::new(resources.read_candidate(candidate)?);
        anyhow::ensure!(ResourceStamp::observe(candidate).as_ref() == Some(&before), "FES source changed during read");
        self.leases.retain(|lease| lease.bytes.strong_count() != 0 && lease.candidate != *candidate);
        while self.leases.len() >= MAX_SOURCES { self.leases.pop_front(); }
        self.leases.push_back(Lease { candidate: candidate.clone(), version: before, bytes: Arc::downgrade(&bytes) });
        Ok(bytes)
    }
    #[cfg(test)]
    pub(super) fn decode(&mut self, bytes: Vec<u8>, frame_id: u32) -> Result<Decoded> { self.decode_shared(Arc::new(bytes), frame_id) }
    fn decode_shared(&mut self, bytes: Arc<Vec<u8>>, frame_id: u32) -> Result<Decoded> {
        // Check every lease before touching file contents. The bounded LRU
        // only reads encoded data for candidates with the same file length.
        let identity = self.sources.iter().rposition(|source| Arc::ptr_eq(&source.bytes, &bytes));
        let index = identity.or_else(|| self.sources.iter().rposition(|source| {
            source.bytes.len() == bytes.len() && source.bytes.as_slice() == bytes.as_slice()
        }));
        let mut source = if let Some(index) = index {
            let mut source = self.sources.remove(index).context("missing HG cache source")?;
            self.retained_bytes -= source.retained_bytes;
            if identity.is_none() {
                source.retained_bytes = source.retained_bytes - source.bytes.capacity() + bytes.capacity();
                source.bytes = bytes;
            }
            source
        } else {
            let directory = HgFile::parse(&bytes).context("parse FES HG image")?;
            let directory_bytes = directory_bytes(&directory);
            let retained_bytes = bytes.capacity() + directory_bytes + 4 * size_of::<Source>();
            Source { bytes, directory, directory_bytes, frames: VecDeque::new(), retained_bytes, ahead: Arc::default() }
        };
        // Both the foreground decode and lookahead start at the first record
        // for this ID, even when the HG directory contains duplicates.
        let at = source.directory.frames.iter().position(|frame| frame.id == frame_id)
            .with_context(|| format!("FES HG image has no frame with ID {frame_id}"))?;
        if source.directory.frames.len() > 1 {
            let mut ahead = source.ahead.lock().unwrap_or_else(|e| e.into_inner());
            let mut completed = Vec::new();
            let mut pending = 0;
            while pending < ahead.len() {
                if ahead[pending].finished {
                    completed.push(ahead.swap_remove(pending));
                } else if ahead[pending].id == frame_id {
                    // The foreground will decode now without waiting on a worker.
                    ahead.swap_remove(pending);
                } else {
                    pending += 1;
                }
            }
            drop(ahead);
            for entry in completed {
                if let Some(decoded) = entry.decoded { Self::cache_frame(&mut source, entry.id, decoded, self.budget); }
            }
        }
        let decoded = if let Some(index) = source.frames.iter().position(|(id, _)| *id == frame_id) {
            let cached = source.frames.remove(index).context("missing decoded HG frame")?;
            let decoded = cached.1.clone();
            source.frames.push_back(cached);
            decoded
        } else {
            let frame = &source.directory.frames[at];
            let pixels = frame.decode_pixels_rgba8(&source.bytes)?;
            let image = RgbaFrame::from_rgba8(frame.width, frame.height, pixels)?;
            let decoded = (image, frame.offset, frame.base);
            Self::cache_frame(&mut source, frame_id, decoded.clone(), self.budget); decoded
        };
        if at + 1 < source.directory.frames.len() && source.retained_bytes <= self.budget {
            Self::prefetch(&source, at, self.budget);
        }
        self.retain(source); Ok(decoded)
    }
    fn cache_frame(source: &mut Source, id: u32, decoded: Decoded, budget: usize) {
        if source.frames.iter().any(|(cached, _)| *cached == id) { return; }
        let cost = decoded_bytes(&decoded);
        let base = source.bytes.capacity() + source.directory_bytes + 4 * size_of::<Source>();
        if base.saturating_add(cost) > budget { return; }
        while source.frames.len() >= MAX_FRAMES_PER_SOURCE || source.retained_bytes.saturating_add(cost) > budget {
            let Some((_, oldest)) = source.frames.pop_front() else { break; }; source.retained_bytes -= decoded_bytes(&oldest);
        }
        source.retained_bytes += cost; source.frames.push_back((id, decoded));
    }
    fn prefetch(source: &Source, at: usize, budget: usize) {
        let mut ahead = source.ahead.lock().unwrap_or_else(|e| e.into_inner());
        let frames = &source.directory.frames;
        for (index, frame) in frames.iter().enumerate().skip(at + 1).take(2) {
            if ahead.len() >= 2 { break; }
            if source.frames.iter().any(|(id, _)| *id == frame.id) || ahead.iter().any(|entry| entry.id == frame.id)
                || frames[..index].iter().any(|entry| entry.id == frame.id) { continue; }
            let Some(cost) = (frame.width as usize).checked_mul(frame.height as usize).and_then(|n| n.checked_mul(4)) else { continue; };
            let Some(reserve) = source.bytes.capacity().checked_add(cost).and_then(|n| n.checked_add(source.directory_bytes)) else { continue; };
            if reserve > budget { continue; }
            let Some(charge) = PrefetchCharge::reserve(reserve, budget).map(Arc::new) else { continue; };
            ahead.push(Prefetched { id: frame.id, finished: false, decoded: None, charge: charge.clone() });
            let job = PrefetchJob { bytes: source.bytes.clone(), frame: frame.clone(), slot: Arc::downgrade(&source.ahead), charge };
            if super::resource_workers::submit(super::resource_workers::Priority::Prefetch, job, run_prefetch).is_err() { ahead.pop(); }
        }
    }
    fn retain(&mut self, source: Source) {
        if source.retained_bytes > self.budget { return; }
        while self.sources.len() >= MAX_SOURCES || self.retained_bytes.saturating_add(source.retained_bytes) > self.budget {
            let Some(oldest) = self.sources.pop_front() else { break; }; self.retained_bytes -= oldest.retained_bytes;
        }
        self.retained_bytes += source.retained_bytes; self.sources.push_back(source);
    }
}
fn decoded_bytes(decoded: &Decoded) -> usize { decoded.0.pixel_capacity_bytes() + 4 * size_of::<(u32, Decoded)>() }
fn directory_bytes(file: &HgFile) -> usize {
    size_of::<HgFile>() + file.frames.capacity() * size_of::<cs2_formats::HgFrame>() + file.frames.iter().map(|frame|
        frame.tags.capacity() * size_of::<cs2_formats::hg::HgTag>()
        + frame.attributes.capacity() * size_of::<cs2_formats::hg::HgAttribute>()).sum::<usize>()
}
thread_local! { static CACHE: RefCell<HgFrameCache> = RefCell::default(); }

pub(super) fn set_cache_budget(bytes: usize) {
    CACHE.with(|cache| cache.borrow_mut().set_budget(bytes));
}

/// Resolve the same FES media and fallback order as the uncached loader. Route
/// lookup and physical-file observation occur on every call; only immutable
/// bytes and decoded frames are leased across calls.
pub(super) fn load(resources: &ResourceIndex, resource: &str, frame_id: u32) -> Result<Decoded> {
    let resource = resource.replace('\\', "/");
    let names = if resource.to_ascii_lowercase().ends_with(".hg3") { vec![resource.clone()] }
        else { vec![format!("system/image/{resource}.hg3"), format!("image/{resource}.hg3"), format!("{resource}.hg3"), format!("{resource}.hg2")] };
    let mut errors = Vec::new();
    for name in names {
        let read = CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            let mounted = name.split_once('/').is_some_and(|(prefix, _)| resources.resource_router().is_some_and(|router|
                router.slots.iter().any(|slot| String::from_utf16_lossy(&slot.prefix).eq_ignore_ascii_case(prefix))
                || router.groups.iter().any(|group| String::from_utf16_lossy(&group.prefix).eq_ignore_ascii_case(prefix))));
            let mut choices = vec![name.clone()];
            if !mounted {
                if !name.starts_with("system/") { choices.push(format!("system/{name}")); }
                let fallback = name.rsplit('/').next().unwrap_or(&name);
                if fallback != name { choices.extend([fallback.to_owned(), format!("system/{fallback}"), format!("system/config/{fallback}")]); }
                if name.split('/').next().is_some_and(|prefix| prefix.to_ascii_lowercase().ends_with(".int")) { choices.push(fallback.to_owned()); }
            }
            for choice in choices {
                let Some(candidate) = resources.resolve(&choice)? else { continue; };
                match cache.read(resources, candidate) {
                    Ok(bytes) => return Ok(bytes),
                    Err(error) if error.downcast_ref::<cs2_runtime::RuntimeError>().is_some_and(|error| matches!(error, cs2_runtime::RuntimeError::ResourceNotFound(_))) => continue,
                    Err(error) => return Err(error),
                }
            }
            anyhow::bail!("FES source unavailable")
        });
        match read {
            Ok(bytes) => return CACHE.with(|cache| cache.borrow_mut().decode_shared(bytes, frame_id)),
            Err(error) => errors.push(format!("{name}: {error}")),
        }
    }
    anyhow::bail!("FES image resource was not found ({})", errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    pub(super) fn hg_alpha(value: u8) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&[value]).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut bytes = b"HG-3".to_vec();
        bytes.extend([12u32, 0x300, 0, 0].into_iter().flat_map(u32::to_le_bytes));
        bytes.extend_from_slice(b"stdinfo\0");
        bytes.extend([56u32, 40, 1, 1, 32, 2, 3, 8, 8, 1, 4, 5]
            .into_iter().flat_map(u32::to_le_bytes));
        bytes.extend_from_slice(b"img_al\0\0");
        bytes.extend([0u32, 8 + compressed.len() as u32, compressed.len() as u32, 1]
            .into_iter().flat_map(u32::to_le_bytes));
        bytes.extend(compressed);
        bytes
    }

    #[test]
    fn shared_source_prefetches_two_directory_frames_and_reuses_their_pixels() -> Result<()> {
        let mut bytes = b"HG-3".to_vec(); bytes.extend([12u32, 0x300].into_iter().flat_map(u32::to_le_bytes));
        for (index, id) in [0u32, 7, 3, 7].into_iter().enumerate() {
            let mut frame = hg_alpha(20 + index as u8).split_off(12);
            let next = if index == 3 { 0 } else { frame.len() as u32 };
            frame[..4].copy_from_slice(&next.to_le_bytes()); frame[4..8].copy_from_slice(&id.to_le_bytes()); bytes.extend(frame);
        }
        let bytes = Arc::new(bytes); let mut cache = HgFrameCache::default();
        cache.decode_shared(bytes.clone(), 0)?;
        let ahead = cache.sources[0].ahead.clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let pending = ahead.lock().unwrap();
            if pending.len() == 2 && pending.iter().all(|entry| entry.finished) { break; }
            drop(pending); assert!(std::time::Instant::now() < deadline, "FES prefetch did not complete"); std::thread::yield_now();
        }
        let prefetched = ahead.lock().unwrap().iter().find(|entry| entry.id == 7).unwrap().decoded.as_ref().unwrap().0.clone();
        let actual = cache.decode_shared(bytes.clone(), 7)?;
        assert!(actual.0.pixel_identity().matches(&prefetched));
        assert_eq!(actual.0.pixels(), &[234, 234, 234, 255], "first record wins for duplicate ID 7");
        assert!(Arc::ptr_eq(&cache.sources[0].bytes, &bytes));
        // Standalone img_al is inverted grayscale with opaque alpha, rather
        // than a JPEG/WebP alpha plane. Match its actual decoded pixel contract.
        assert_eq!(cache.decode_shared(bytes, 3)?.0.pixels(), &[233, 233, 233, 255]);
        assert!(cache.retained_bytes <= MAX_BYTES);
        Ok(())
    }

    #[test]
    fn retired_prefetch_cannot_publish_into_a_new_reservation_for_the_same_id() -> Result<()> {
        let bytes = Arc::new(hg_alpha(37));
        let frame = HgFile::parse(&bytes)?.frames.remove(0);
        let old = Arc::new(PrefetchCharge(0));
        let slot = Arc::new(Mutex::new(vec![Prefetched {
            id: frame.id, finished: false, decoded: None, charge: Arc::new(PrefetchCharge(0)),
        }]));
        run_prefetch(PrefetchJob { bytes, frame, slot: Arc::downgrade(&slot), charge: old.clone() });
        let pending = slot.lock().map_err(|_| anyhow::anyhow!("prefetch slot poisoned"))?;
        assert!(!pending[0].finished && pending[0].decoded.is_none());
        Ok(())
    }

    #[test]
    fn source_lease_revalidates_replaced_file_and_keeps_old_pixels_alive() -> Result<()> {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let root = Scratch(std::env::temp_dir().join(format!("cs2-fes-lease-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())));
        std::fs::create_dir(&root.0)?;
        let path = root.0.join("image.hg3"); std::fs::write(&path, hg_alpha(37))?;
        let resources = ResourceIndex::scan(&root.0)?;
        let candidate = resources.resolve("image.hg3")?.unwrap();
        let mut cache = HgFrameCache::default(); let original = cache.read(&resources, candidate)?;
        let frame = cache.decode_shared(original.clone(), 0)?.0;
        assert!(Arc::ptr_eq(&cache.read(&resources, candidate)?, &original));
        let mut replacement = hg_alpha(38);
        // Change the physical length with a valid unknown HG tag. Appending
        // unframed bytes would make this replacement invalid HG input.
        let alpha_tag = 12 + 8 + 16 + 40;
        let next = (replacement.len() - alpha_tag) as u32;
        replacement[alpha_tag + 8..alpha_tag + 12].copy_from_slice(&next.to_le_bytes());
        replacement.extend_from_slice(b"testpad\0");
        replacement.extend([0u32, 8, 0, 0].into_iter().flat_map(u32::to_le_bytes));
        HgFile::parse(&replacement)?;
        std::fs::write(&path, replacement)?;
        let changed = cache.read(&resources, candidate)?;
        assert!(!Arc::ptr_eq(&original, &changed));
        assert_eq!(cache.decode_shared(changed, 0)?.0.pixels(), &[217, 217, 217, 255]);
        assert_eq!(frame.pixels(), &[218, 218, 218, 255]);
        Ok(())
    }

    #[test]
    fn repeated_decode_reuses_pixels_and_preserves_fes_offsets() -> Result<()> {
        let bytes = hg_alpha(37);
        let mut cache = HgFrameCache::default();
        let first = cache.decode(bytes.clone(), 0)?;
        let second = cache.decode(bytes.clone(), 0)?;
        assert!(first.0.pixel_identity().matches(&second.0));
        assert_eq!(first.1, [2, 3]);
        assert_eq!(first.2, [4, 5]);
        let parsed = HgFile::parse(&bytes)?;
        assert_eq!(first.0.pixels(), parsed.frames[0].decode_pixels_rgba8(&bytes)?);
        Ok(())
    }

    #[test]
    fn changed_bytes_and_equal_length_collisions_do_not_reuse_stale_frames() -> Result<()> {
        let mut cache = HgFrameCache::default();
        let bytes = hg_alpha(37);
        let first = cache.decode(bytes.clone(), 0)?;
        // Keep the file length, signature and compressed pixels identical.
        // Only the stdinfo X offset changes.
        let mut moved = bytes.clone();
        moved[48..52].copy_from_slice(&11i32.to_le_bytes());
        let moved = cache.decode(moved, 0)?;
        assert_eq!(moved.1, [11, 3]);
        assert!(!first.0.pixel_identity().matches(&moved.0));
        assert!(first.0.pixel_identity().matches(&cache.decode(bytes, 0)?.0));
        let second = cache.decode(hg_alpha(38), 0)?;
        assert!(!first.0.pixel_identity().matches(&second.0));
        assert_ne!(first.0.pixels(), second.0.pixels());
        assert!(cache.decode(hg_alpha(37), 99).is_err());
        assert!(cache.decode(b"bad HG".to_vec(), 0).is_err());
        Ok(())
    }

    #[test]
    fn equal_source_replacement_rebills_capacity_and_keeps_decoded_pixels() -> Result<()> {
        let original = Arc::new(hg_alpha(29));
        let mut larger = Vec::with_capacity(original.capacity() + 4096);
        larger.extend_from_slice(original.as_slice());
        let larger = Arc::new(larger);
        let mut cache = HgFrameCache::default();
        let first = cache.decode_shared(original.clone(), 0)?.0;
        let initial = cache.retained_bytes;
        let next = cache.decode_shared(larger.clone(), 0)?.0;
        assert!(first.pixel_identity().matches(&next));
        assert!(Arc::ptr_eq(&cache.sources[0].bytes, &larger));
        assert_eq!(cache.retained_bytes, initial - original.capacity() + larger.capacity());
        assert_eq!(cache.sources[0].retained_bytes, cache.retained_bytes);
        cache.decode_shared(original, 0)?;
        assert_eq!(cache.retained_bytes, initial);
        cache.set_budget(initial);
        let uncached = cache.decode_shared(larger, 0)?.0;
        assert!(first.pixel_identity().matches(&uncached));
        assert!(cache.sources.is_empty());
        assert_eq!(cache.retained_bytes, 0);
        Ok(())
    }

    #[test]
    fn retained_sources_and_frames_obey_the_byte_budget() -> Result<()> {
        let sample = hg_alpha(1);
        let mut cache = HgFrameCache::default();
        cache.decode(sample.clone(), 0)?;
        let one = cache.retained_bytes;
        let mut bounded = HgFrameCache::with_budget(one + 1);
        for value in 0..32 {
            bounded.decode(hg_alpha(value), 0)?;
            assert!(bounded.retained_bytes <= one + 1);
            assert!(bounded.sources.len() <= 1);
        }
        let mut disabled = HgFrameCache::with_budget(0);
        disabled.decode(sample, 0)?;
        assert!(disabled.sources.is_empty());
        assert_eq!(disabled.retained_bytes, 0);
        Ok(())
    }
}
