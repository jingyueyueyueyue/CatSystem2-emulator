//! Opportunistic decoding of script-declared HG-3 preloads.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use cs2_formats::{HgFile, hg::native_image_slices};
use cs2_renderer::{AnimationFrameSelection, RgbaFrame};

const MAX_ENTRIES: usize = 4;
const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
// 1920 * 1080 * 4 = 8_294_400 bytes already fits this bounded 8 MiB slot.
const MAX_FRAME_BYTES: u64 = 8 * 1024 * 1024;
const FULL_SLOT_BYTES: usize = MAX_SOURCE_BYTES + MAX_FRAME_BYTES as usize;
const MAX_INFLATED_BYTES: u64 = 16 * 1024 * 1024;

fn same_encoded(left: &[u8], right: &[u8]) -> bool {
    let len = left.len();
    if len != right.len() { return false; }
    // Large HG variants can share a long prefix. Samples only reject
    // mismatches; a hit still requires equality of the entire source.
    if len >= 64 * 1024 {
        let middle = len / 2;
        if left[middle..middle + 16] != right[middle..middle + 16]
            || left[len - 16..] != right[len - 16..] { return false; }
    }
    left == right
}

#[derive(Clone, Debug, Default)]
pub(super) struct ImagePredecode {
    entries: VecDeque<Arc<Entry>>,
    host_limit: Option<usize>,
    slot_bytes: Option<usize>,
}

#[derive(Debug)]
pub(crate) struct Entry {
    source: Arc<Vec<u8>>,
    frame_limit: u64,
    claimed: AtomicBool,
    decoded: OnceLock<Option<RgbaFrame>>,
}

impl Entry {
    fn new(source: Arc<Vec<u8>>, slot_bytes: usize) -> Self {
        let frame_limit = MAX_FRAME_BYTES.min(slot_bytes.saturating_sub(source.capacity()) as u64);
        Self { source, frame_limit, claimed: AtomicBool::new(false), decoded: OnceLock::new() }
    }

    // Called only on resource workers. Demand can claim queued work on a
    // single-worker host. OnceLock::get never waits for a running decode.
    fn prepare(&self) -> Option<(&RgbaFrame, bool)> {
        let already_claimed = self.claimed.swap(true, Ordering::AcqRel);
        if !already_claimed {
            let _ = self.decoded.set(decode(&self.source, self.frame_limit));
        }
        self.decoded.get()?.as_ref().map(|frame| (frame, already_claimed))
    }
}

pub(crate) enum WarmFrame {
    Ready { source: Arc<Vec<u8>>, frame: RgbaFrame },
    Pending(Weak<Entry>),
}

impl WarmFrame {
    pub(crate) fn lookup(entries: &[Self], bytes: &Arc<Vec<u8>>) -> Option<(RgbaFrame, bool)> {
        // Prefer the original allocation. Independently loaded sources must
        // match every encoded byte before a frame can be shared.
        for exact in [true, false] {
            let matches = |source: &Arc<Vec<u8>>| {
                if exact { Arc::ptr_eq(source, bytes) } else { same_encoded(source, bytes) }
            };
            for entry in entries {
                match entry {
                    Self::Ready { source, frame } if matches(source) => return Some((frame.clone(), true)),
                    Self::Pending(weak) => {
                        if let Some(entry) = weak.upgrade() && matches(&entry.source) {
                            let (frame, reused) = entry.prepare()?;
                            return Some((frame.clone(), reused));
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

impl ImagePredecode {
    pub(super) fn set_host_budget(&mut self, bytes: usize) {
        // Each queued item can retain both its source and one decoded frame.
        // Keep one slot once the host grants at least 4 MiB so baseline and
        // light-pressure sessions do not truncate predecode to zero.
        let limit = if bytes < MAX_SOURCE_BYTES {
            0
        } else {
            (bytes / FULL_SLOT_BYTES).clamp(1, MAX_ENTRIES)
        };
        // Pending workers were admitted under the old ceiling. Revoke them
        // when shrinking a slot, even if the number of slots is unchanged.
        let slot_bytes = bytes.min(FULL_SLOT_BYTES);
        if slot_bytes < self.slot_bytes.unwrap_or(FULL_SLOT_BYTES) {
            self.entries.clear();
        }
        self.slot_bytes = Some(slot_bytes);
        self.host_limit = Some(limit);
        while self.entries.len() > limit {
            self.entries.pop_front();
        }
    }

    pub(super) fn snapshot(&self) -> Vec<WarmFrame> {
        self.entries.iter().filter_map(|entry| {
            if let Some(frame) = entry.decoded.get() {
                return frame.as_ref().map(|frame| WarmFrame::Ready {
                    source: entry.source.clone(), frame: frame.clone(),
                });
            }
            Some(WarmFrame::Pending(Arc::downgrade(entry)))
        }).collect()
    }
    fn source_index(&self, bytes: &[u8]) -> Option<usize> {
        self.entries.iter().position(|entry| std::ptr::eq(entry.source.as_slice(), bytes))
            .or_else(|| self.entries.iter().position(|entry| same_encoded(&entry.source, bytes)))
    }

    pub(super) fn submit(&mut self, bytes: &[u8]) {
        if self.host_limit == Some(0)
            || bytes.len() > MAX_SOURCE_BYTES
            || !bytes.starts_with(b"HG-3")
        {
            return;
        }
        if self.source_index(bytes).is_some() { return; }
        self.enqueue(Arc::new(bytes.to_vec()));
    }

    pub(super) fn submit_shared(&mut self, source: &Arc<Vec<u8>>) {
        if self.host_limit == Some(0) || source.capacity() > MAX_SOURCE_BYTES || !source.starts_with(b"HG-3") { return; }
        if self.source_index(source).is_some() { return; }
        self.enqueue(Arc::clone(source));
    }

    fn enqueue(&mut self, source: Arc<Vec<u8>>) {
        let limit = self.host_limit.unwrap_or(MAX_ENTRIES);
        if limit == 0 { return; }
        let entry = Arc::new(Entry::new(source, self.slot_bytes.unwrap_or(FULL_SLOT_BYTES)));
        if entry.frame_limit < 4 { return; }
        if crate::resource_workers::submit(crate::resource_workers::Priority::Prefetch,
            Arc::downgrade(&entry), run_job).is_ok() {
            if self.entries.len() >= limit { self.entries.pop_front(); }
            self.entries.push_back(entry);
        }
    }

    pub(super) fn take(&mut self, bytes: &[u8], id: u32) -> Option<RgbaFrame> {
        if self.entries.is_empty() || id != 0 || !bytes.starts_with(b"HG-3") {
            return None;
        }
        let index = self.source_index(bytes)?;
        let entry = self.entries.remove(index)?;
        entry.decoded.get()?.clone()
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

fn run_job(job: Weak<Entry>) {
    if let Some(entry) = job.upgrade() { let _ = entry.prepare(); }
}

fn decode(bytes: &[u8], frame_limit: u64) -> Option<RgbaFrame> {
    let file = HgFile::parse(bytes).ok()?;
    let (index, frame) = file
        .frames
        .iter()
        .enumerate()
        .find(|(_, frame)| frame.id == 0)?;
    let pixel_bytes = u64::from(frame.width)
        .checked_mul(u64::from(frame.height))?
        .checked_mul(4)?;
    if pixel_bytes > frame_limit {
        return None;
    }
    let inflated = match frame.encoded_image.as_ref() {
        Some(image) => u64::from(image.alpha_decompressed_length.unwrap_or(0)),
        None => native_image_slices(frame, bytes)
            .ok()?
            .iter()
            .map(|slice| {
                u64::from(slice.image.decompressed_data_length)
                    + u64::from(slice.image.decompressed_command_length)
            })
            .sum(),
    };
    if inflated > MAX_INFLATED_BYTES {
        return None;
    }
    RgbaFrame::decode_parsed_hg(bytes, &file, AnimationFrameSelection::Index(index)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn hg_frame(compressed: [u8; 9]) -> Vec<u8> {
        let mut bytes = b"HG-3".to_vec();
        bytes.extend([12u32, 0x300, 0, 0].into_iter().flat_map(u32::to_le_bytes));
        bytes.extend_from_slice(b"stdinfo\0");
        bytes.extend(
            [56u32, 40, 1, 1, 32, 0, 0, 1, 1, 1, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes),
        );
        bytes.extend_from_slice(b"img_al\0\0");
        bytes.extend([0u32, 17, 9, 1].into_iter().flat_map(u32::to_le_bytes));
        bytes.extend(compressed);
        bytes
    }

    #[test]
    fn large_source_samples_only_reject_and_shared_storage_wins() {
        let source = Arc::new(vec![0x41; 64 * 1024]);
        let mut copy = source.as_ref().clone();
        for offset in [123, copy.len() / 2, copy.len() - 1] {
            copy[offset] ^= 1;
            assert!(!same_encoded(&source, &copy));
            copy[offset] ^= 1;
        }
        assert!(same_encoded(&source, &copy));
        let mut cache = ImagePredecode::default();
        cache.entries.push_back(Arc::new(Entry::new(Arc::new(copy), FULL_SLOT_BYTES)));
        cache.entries.push_back(Arc::new(Entry::new(source.clone(), FULL_SLOT_BYTES)));
        assert_eq!(cache.source_index(&source), Some(1));
    }

    #[test]
    fn worker_result_matches_the_normal_decoder_and_current_bytes() {
        let asset = hg_frame([120, 156, 83, 5, 0, 0, 38, 0, 38]);
        let changed = hg_frame([120, 156, 83, 3, 0, 0, 39, 0, 39]);
        let expected = crate::image_manager::decode_image_frame(&asset, 0)
            .unwrap()
            .unwrap();
        let mut predecode = ImagePredecode::default();
        predecode.submit(&asset);
        predecode.submit(&asset);
        assert_eq!(predecode.entries.len(), 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        while predecode.entries[0].decoded.get().is_none() {
            assert!(
                Instant::now() < deadline,
                "image predecode worker did not complete"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(predecode.take(&changed, 0).is_none());
        assert!(predecode.take(&asset, 1).is_none());
        let actual = predecode.take(&asset, 0).unwrap();
        assert_eq!(actual.pixels(), expected.pixels());
        assert_eq!(actual.metadata(), expected.metadata());
        assert_eq!(actual.hg_attributes(), expected.hg_attributes());
        assert!(predecode.take(&asset, 0).is_none());
    }

    #[test]
    fn queued_decode_is_claimed_once_and_late_results_are_shared() {
        let source = Arc::new(hg_frame([120, 156, 83, 5, 0, 0, 38, 0, 38]));
        let changed = Arc::new(hg_frame([120, 156, 83, 3, 0, 0, 39, 0, 39]));
        let mut predecode = ImagePredecode::default();
        predecode.entries.push_back(Arc::new(Entry::new(source.clone(), FULL_SLOT_BYTES)));
        let snapshot = predecode.snapshot();
        assert!(WarmFrame::lookup(&snapshot, &changed).is_none());
        let (first, reused) = WarmFrame::lookup(&snapshot, &source).unwrap();
        assert!(!reused, "demand claimed the queued job");
        run_job(Arc::downgrade(&predecode.entries[0]));
        let copied = Arc::new(source.as_ref().clone());
        let (second, reused) = WarmFrame::lookup(&snapshot, &copied).unwrap();
        assert!(reused);
        assert!(first.pixel_identity().matches(&second));
        let ordinary = predecode.take(&source, 0).unwrap();
        assert!(first.pixel_identity().matches(&ordinary));
        assert!(WarmFrame::lookup(&snapshot, &source).is_none());
    }

    #[test]
    fn pending_snapshot_never_waits_for_an_active_or_revoked_job() {
        let source = Arc::new(hg_frame([120, 156, 83, 5, 0, 0, 38, 0, 38]));
        let mut predecode = ImagePredecode::default();
        predecode.entries.push_back(Arc::new(Entry::new(source.clone(), FULL_SLOT_BYTES)));
        let snapshot = predecode.snapshot();
        let entry = &predecode.entries[0];
        entry.claimed.store(true, Ordering::Release);
        assert!(WarmFrame::lookup(&snapshot, &source).is_none());
        let completed = decode(&source, MAX_FRAME_BYTES).unwrap();
        assert!(entry.decoded.set(Some(completed.clone())).is_ok());
        let (late, reused) = WarmFrame::lookup(&snapshot, &source).unwrap();
        assert!(reused && completed.pixel_identity().matches(&late));
        predecode.set_host_budget(0);
        assert!(WarmFrame::lookup(&snapshot, &source).is_none());
    }

    #[test]
    fn pending_predecode_can_fall_back_and_reset() {
        let asset = hg_frame([120, 156, 83, 5, 0, 0, 38, 0, 38]);
        let mut predecode = ImagePredecode::default();
        let pending = Arc::new(Entry::new(Arc::new(asset.clone()), FULL_SLOT_BYTES));
        predecode.entries.push_back(pending.clone());
        assert!(predecode.take(&asset, 0).is_none());
        assert!(predecode.entries.is_empty());
        predecode.entries.push_back(pending);
        predecode.clear();
        assert!(predecode.entries.is_empty());
    }

    #[test]
    fn small_slot_reserves_source_and_revokes_larger_jobs() {
        let source = Arc::new(hg_frame([120, 156, 83, 5, 0, 0, 38, 0, 38]));
        let slot = source.capacity();
        assert!(Entry::new(source.clone(), slot + 3).prepare().is_none());
        assert!(Entry::new(source.clone(), slot + 4).prepare().is_some());
        let mut predecode = ImagePredecode::default();
        predecode.set_host_budget(FULL_SLOT_BYTES);
        predecode.entries.push_back(Arc::new(Entry::new(source, FULL_SLOT_BYTES)));
        predecode.set_host_budget(MAX_SOURCE_BYTES);
        assert!(predecode.entries.is_empty());
    }

    #[test]
    fn host_budget_keeps_one_slot_from_four_mib_and_clears_below() {
        let mut predecode = ImagePredecode::default();
        predecode.set_host_budget(0);
        assert_eq!(predecode.host_limit, Some(0));
        predecode.set_host_budget(MAX_SOURCE_BYTES - 1);
        assert_eq!(predecode.host_limit, Some(0));
        predecode.set_host_budget(MAX_SOURCE_BYTES);
        assert_eq!(predecode.host_limit, Some(1));
        predecode.set_host_budget(24 * 1024 * 1024);
        assert_eq!(predecode.host_limit, Some(2));
        predecode.set_host_budget(64 * 1024 * 1024);
        assert_eq!(predecode.host_limit, Some(MAX_ENTRIES));
    }
}
