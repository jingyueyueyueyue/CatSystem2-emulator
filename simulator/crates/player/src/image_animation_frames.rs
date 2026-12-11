//! Encoded HG3 sources and retained decode jobs for native image resources.
use super::*;
use std::sync::{Mutex, Weak, atomic::{AtomicBool, AtomicUsize, Ordering}};
use std::time::{Duration, Instant};

const MAX_RESIDENT: usize = 64 * 1024 * 1024;
const MAX_DEMAND_BYTES: usize = 384 * 1024 * 1024;
const MAX_SPECULATIVE_BYTES: usize = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
static DEMAND_BYTES: AtomicUsize = AtomicUsize::new(0);
static SPECULATIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct Charge { bytes: usize, counter: &'static AtomicUsize }

impl Charge {
    fn reserve(bytes: usize, demand: bool) -> Option<Self> {
        let (counter, limit) = if demand { (&DEMAND_BYTES, MAX_DEMAND_BYTES) }
            else { (&SPECULATIVE_BYTES, MAX_SPECULATIVE_BYTES) };
        counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used|
            used.checked_add(bytes).filter(|&next| next <= limit)).ok().map(|_| Self { bytes, counter })
    }
}

impl Drop for Charge {
    fn drop(&mut self) { self.counter.fetch_sub(self.bytes, Ordering::AcqRel); }
}

#[derive(Debug)]
pub(super) struct Source {
    path: String,
    bytes: Arc<Vec<u8>>,
    file: HgFile,
    inspection: cs2_renderer::HgInspection,
    indices: BTreeMap<u32, usize>,
}

impl Source {
    pub(super) fn parse(path: String, bytes: Arc<Vec<u8>>) -> Result<Self> {
        let file = HgFile::parse(&bytes).map_err(|_| native_state_error("native 710 animated HG directory is malformed"))?;
        let inspection = HgInspection::from_parsed(&bytes, &file)
            .map_err(|_| native_state_error("image manager HG frame decode failed"))?;
        let mut indices = BTreeMap::new();
        for (index, frame) in file.frames.iter().enumerate() { indices.entry(frame.id).or_insert(index); }
        Ok(Self { path, bytes, file, inspection, indices })
    }

    pub(super) fn ids(&self) -> impl DoubleEndedIterator<Item = u32> + '_ { self.indices.keys().copied() }

    pub(super) fn directory(&self) -> (&HgFile, &HgInspection) {
        (&self.file, &self.inspection)
    }

    fn info(&self, id: u32) -> Result<&cs2_renderer::HgFrameInfo> {
        self.indices.get(&id).and_then(|&at| self.inspection.frames.get(at))
            .ok_or_else(|| native_state_error("resource HG3 frame is absent from its checked directory"))
    }

    fn cost(&self, id: u32) -> Result<usize> {
        let info = self.info(id)?;
        (info.width as usize).checked_mul(info.height as usize).and_then(|n| n.checked_mul(4))
            .filter(|&n| n <= MAX_PIXELS).ok_or_else(|| native_state_error("image manager decoded pixels exceed 128 MiB"))
    }

    fn decode_budget(&self, id: u32) -> Result<usize> {
        let index = *self.indices.get(&id).ok_or_else(|| native_state_error("resource HG3 frame ID is absent"))?;
        let frame = &self.file.frames[index];
        let scratch = match &frame.encoded_image {
            Some(image) => u64::from(image.alpha_decompressed_length.unwrap_or(0)),
            None => cs2_formats::hg::native_image_slices(frame, &self.bytes).ok().map(|slices| slices.iter().map(|slice|
                u64::from(slice.image.decompressed_data_length) + u64::from(slice.image.decompressed_command_length)).sum()).unwrap_or(0),
        };
        if scratch > 256 * 1024 * 1024 { return Err(native_state_error("image material decode exceeds bounded preparation pool")); }
        Ok(self.cost(id)? + scratch as usize)
    }

    pub(super) fn include_geometry(&self, geometry: &mut PlanGeometry) -> Result<usize> {
        let mut bytes = 0usize;
        for id in self.ids() {
            let info = self.info(id)?;
            let metadata = FrameMetadata::from_hg_frame(self.inspection.container, info);
            let [width, height] = [info.width, info.height];
            let [raw_w, raw_h] = metadata.canvas_size;
            geometry.include([metadata.offset[0] as u32, metadata.offset[1] as u32, width, height,
                if raw_w == 0 { width } else { raw_w }, if raw_h == 0 { height } else { raw_h },
                u32::from(metadata.bit_depth) / 8, metadata.base[0] as u32, metadata.base[1] as u32])?;
            bytes = bytes.checked_add(self.cost(id)?).ok_or_else(|| native_state_error("retained image layers exceed 256 MiB"))?;
        }
        Ok(bytes)
    }

    pub(super) fn retained(&self, frame: RgbaFrame, id: u32) -> RgbaFrame {
        name_image_frame(frame, &self.path, id)
    }

    pub(super) fn decode(&self, id: u32) -> Result<RgbaFrame> {
        let _timing = crate::measure_host_phase(crate::HostPhase::Decode);
        let index = *self.indices.get(&id).ok_or_else(|| native_state_error("resource HG3 frame ID is absent"))?;
        let decoder = HgFrameDecoder::with_inspection(&self.bytes, &self.file, &self.inspection);
        checked_hg_frame(decoder.decode(index)).map(|frame| self.retained(frame, id))
    }
}

#[derive(Debug, Default)]
struct Slot {
    decoding: AtomicBool,
    result: Mutex<Option<Result<RgbaFrame>>>,
}

#[derive(Debug, Clone)]
struct PendingFrame { id: u32, slot: Arc<Slot>, charge: Arc<Charge>, demanded: bool, started: Instant }

#[derive(Debug)]
struct FrameJob { id: u32, source: Arc<Source>, result: Weak<Slot>, _charge: Arc<Charge> }

fn decode_frame(job: FrameJob) {
    let Some(slot) = job.result.upgrade() else { return; };
    if slot.decoding.swap(true, Ordering::AcqRel) { return; }
    drop(slot);
    let frame = job.source.decode(job.id);
    if let Some(slot) = job.result.upgrade() && let Ok(mut result) = slot.result.lock() { *result = Some(frame); }
}

#[derive(Debug, Clone)]
pub(super) struct LazyFrames {
    pub(super) source: Arc<Source>,
    pending: Vec<PendingFrame>,
    recency: VecDeque<u32>,
}

impl LazyFrames {
    pub(super) fn new(source: Arc<Source>, first: u32) -> Self {
        Self { source, pending: Vec::new(), recency: VecDeque::from([first]) }
    }

    pub(super) fn contains(&self, id: u32) -> bool { self.source.indices.contains_key(&id) }

    pub(super) fn prepare(&mut self, id: u32, frames: &mut BTreeMap<u32, RgbaFrame>) -> Result<bool> {
        if frames.contains_key(&id) {
            self.recency.retain(|&cached| cached != id);
            self.recency.push_back(id);
            return Ok(true);
        }
        if let Some(index) = self.pending.iter().position(|pending| pending.id == id) {
            let pending = &mut self.pending[index];
            let result = pending.slot.result.try_lock().ok().and_then(|mut slot| slot.take());
            let Some(result) = result else {
                if pending.started.elapsed() >= TIMEOUT { return Err(native_state_error("native 710 animation frame preparation timed out")); }
                if !pending.demanded { pending.demanded = Self::submit(&self.source, pending, true); }
                return Ok(false);
            };
            self.pending.swap_remove(index);
            let frame = result?;
            let mut combined = frames.values().map(|f| f.pixels().len()).sum::<usize>() + frame.pixels().len();
            while frames.len() >= 3 || combined > MAX_RESIDENT {
                let Some(old) = self.recency.pop_front() else { break; };
                if let Some(frame) = frames.remove(&old) { combined -= frame.pixels().len(); }
            }
            frames.insert(id, frame);
            self.recency.push_back(id);
            return Ok(true);
        }
        self.queue(id, true)?;
        Ok(false)
    }

    pub(super) fn prefetch(&mut self, ids: [Option<u32>; 2], frames: &BTreeMap<u32, RgbaFrame>) {
        self.pending.retain(|pending| pending.demanded || ids.contains(&Some(pending.id)));
        for id in ids.into_iter().flatten() {
            if self.contains(id) && !frames.contains_key(&id) && !self.pending.iter().any(|pending| pending.id == id) {
                let _ = self.queue(id, false);
            }
        }
    }

    fn queue(&mut self, id: u32, demand: bool) -> Result<()> {
        let cost = self.source.decode_budget(id)?;
        let Some(charge) = Charge::reserve(cost, demand).map(Arc::new) else { return Ok(()); };
        let pending = PendingFrame { id, slot: Arc::default(), charge, demanded: demand, started: Instant::now() };
        if Self::submit(&self.source, &pending, demand) { self.pending.push(pending); }
        Ok(())
    }

    fn submit(source: &Arc<Source>, pending: &PendingFrame, demand: bool) -> bool {
        use crate::resource_workers::{Priority, submit};
        let job = FrameJob { id: pending.id, source: Arc::clone(source), result: Arc::downgrade(&pending.slot), _charge: Arc::clone(&pending.charge) };
        submit(if demand { Priority::Demand } else { Priority::Prefetch }, job, decode_frame).is_ok()
    }
}
