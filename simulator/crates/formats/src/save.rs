use crate::util::{MAX_BUFFER, MAX_ITEMS, u32_at};
use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use std::io::Write;
use std::sync::Arc;
use thiserror::Error;

const CSS_HEADER_SIZE: usize = 16;
const CSS_BLOCK_SIZE: usize = 0x80000;
pub const HOST_GRAPH_MAGIC: &[u8] = b"CS2HOSTGRPH4";
// One full 512 MiB image allocation plus the remaining host state.
pub const MAX_HOST_GRAPH_BYTES: usize = 768 * 1024 * 1024;
// Room for record framing, allocation rounding and zlib expansion.
pub const MAX_HOST_GRAPH_CSS_BYTES: usize = MAX_HOST_GRAPH_BYTES + 2 * 1024 * 1024;
const PORTABLE_CSS: &[u8; 4] = b"CSG\0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CssRecord {
    pub id: u32,
    pub data: Vec<u8>,
}

/// The original loader does not use zlib's result as its success condition.
/// Preserve that known contract while making damaged/partial input visible.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CssInflationStatus {
    pub input_consumed: u32,
    pub output_written: u32,
    pub stream_end: bool,
    pub output_truncated: bool,
    pub limit_reached: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CssFile {
    /// Raw declared DWORD. Removal may wrap this independently of storage.
    pub used_length: u32,
    pub tag: u32,
    /// Compatibility view of complete records in logical capacity, excluding
    /// an all-zero allocation tail. Modify through append/remove/clear.
    /// The owned storage, rather than this view, is the container's source.
    pub records: Vec<CssRecord>,
    logical_capacity: u32,
    storage: Arc<Vec<u8>>,
    inflation: Option<CssInflationStatus>,
    deferred_records: Option<CheckedRecords>,
    // A record boundary followed by zero-filled unused capacity. Keep this
    // separate from the public used-length DWORD, which can be out of range.
    append_cursor: Option<u32>,
}

/// Validated CSS storage for readers that only need borrowed records.
#[derive(Debug, Clone)]
pub struct CssReadView {
    tag: u32,
    used_length: u32,
    logical_capacity: u32,
    zero_tail: usize,
    storage: Arc<Vec<u8>>,
    inflation: Option<CssInflationStatus>,
}

impl CssReadView {
    pub fn from_css(data: &[u8]) -> Result<Option<Self>, CssError> {
        if !matches!(data.get(..4), Some(b"CSS\0" | b"CSG\0")) { return Ok(None); }
        Self::parse(data).map(Some)
    }

    pub fn parse(data: &[u8]) -> Result<Self, CssError> {
        let InflatedCss { tag, used_length, storage, inflation, portable } = inflate_css(data)?;
        let capacity = storage.len() as u32;
        let mut view = Self::validated(tag, capacity, used_length, storage, portable, CssError::InvalidRecord)?;
        view.inflation = Some(inflation);
        Ok(view)
    }

    pub fn from_storage_state(tag: u32, logical_capacity: u32, used_length: u32, storage: Vec<u8>) -> Result<Self, CssError> {
        if storage.len() > MAX_HOST_GRAPH_CSS_BYTES { return Err(CssError::TooLarge); }
        Self::validated(tag, logical_capacity, used_length, storage,
            false, CssError::TooLarge)
    }

    fn validated(tag: u32, logical_capacity: u32, used_length: u32, storage: Vec<u8>,
        portable: bool, missing_graph: CssError) -> Result<Self, CssError> {
        let checked = CheckedRecords::scan(&storage, logical_capacity as usize, used_length)?;
        if (portable || storage.len() > MAX_BUFFER) && !checked.graph { return Err(missing_graph); }
        Ok(Self { tag, used_length, logical_capacity, zero_tail: checked.zero_tail, storage: Arc::new(storage), inflation: None })
    }

    pub fn tag(&self) -> u32 { self.tag }
    pub fn capacity(&self) -> u32 { self.logical_capacity }
    pub fn used_len(&self) -> u32 { self.used_length }
    pub fn storage(&self) -> &[u8] { &self.storage }
    pub fn inflation_status(&self) -> Option<&CssInflationStatus> { self.inflation.as_ref() }

    pub fn try_record(&self, id: u32) -> Result<Option<&[u8]>, CssError> {
        Ok(find_record_with_tail(&self.storage, self.logical_capacity as usize, id, Some(self.zero_tail))?
            .map(|(_, body, end)| &self.storage[body..end]))
    }
}

#[derive(Debug, Clone, Copy)]
struct CheckedRecords {
    zero_tail: usize,
    append_cursor: Option<u32>,
    graph: bool,
}

impl CheckedRecords {
    fn scan(storage: &[u8], capacity: usize, used_length: u32) -> Result<Self, CssError> {
        let zero_tail = zero_tail_start(storage.get(..capacity).ok_or(CssError::Truncated)?);
        let mut graph = false;
        let end = scan_records(storage, capacity, zero_tail, |_, body| {
            graph |= body.starts_with(HOST_GRAPH_MAGIC);
        })?;
        let append_cursor = (storage.len() == capacity && end == used_length as usize
            && end >= zero_tail && capacity > end).then_some(used_length);
        Ok(Self { zero_tail, append_cursor, graph })
    }
}

/// Immutable CSS encoding input retained while an interactive save writes on
/// a worker. Later container edits use copy-on-write storage.
pub struct CssEncoding {
    storage: Arc<Vec<u8>>,
    used_length: u32,
    tag: u32,
    graph: bool,
}

impl PartialEq for CssFile {
    fn eq(&self, other: &Self) -> bool {
        // Inflation provenance is diagnostic, not container state.
        self.used_length == other.used_length && self.tag == other.tag
            && self.logical_capacity == other.logical_capacity && self.storage == other.storage
    }
}

impl Eq for CssFile {}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CssError {
    #[error("invalid CSS signature")]
    InvalidSignature,
    #[error("CSS file is truncated")]
    Truncated,
    #[error("CSS declared size exceeds the format reader limit")]
    TooLarge,
    #[error("CSS zlib stream is invalid")]
    InvalidCompression,
    #[error("CSS record is malformed")]
    InvalidRecord,
    #[error("CSS allocation failed")]
    AllocationFailed,
    #[error("CSS declared used length exceeds its allocated storage")]
    UsedOutOfBounds,
}

impl CssFile {
    pub fn new(tag: u32) -> Self {
        Self {
            used_length: 0,
            tag,
            records: Vec::new(),
            logical_capacity: CSS_BLOCK_SIZE as u32,
            storage: Arc::new(vec![0; CSS_BLOCK_SIZE]),
            inflation: None,
            deferred_records: None,
            append_cursor: Some(0),
        }
    }

    /// Signature-only optional recognition, matching the container loader.
    pub fn from_css(data: &[u8]) -> Result<Option<Self>, CssError> {
        if !matches!(data.get(..4), Some(b"CSS\0" | b"CSG\0")) { return Ok(None); }
        Self::parse(data).map(Some)
    }

    /// Load an engine handle that reads records through `try_record`.
    /// The compatibility `records` vector is built only when a write needs it.
    pub fn from_css_deferred(data: &[u8]) -> Result<Option<Self>, CssError> {
        if !matches!(data.get(..4), Some(b"CSS\0" | b"CSG\0")) { return Ok(None); }
        let InflatedCss { tag, used_length, storage, inflation, portable } = inflate_css(data)?;
        let capacity = storage.len();
        let checked = CheckedRecords::scan(&storage, capacity, used_length)?;
        if portable && !checked.graph { return Err(CssError::InvalidRecord); }
        Ok(Some(Self {
            used_length,
            tag,
            records: Vec::new(),
            logical_capacity: capacity as u32,
            storage: Arc::new(storage),
            inflation: Some(inflation),
            deferred_records: Some(checked),
            append_cursor: checked.append_cursor,
        }))
    }

    pub fn file_size_limit(signature: &[u8]) -> usize {
        if signature == PORTABLE_CSS { MAX_HOST_GRAPH_CSS_BYTES } else { MAX_BUFFER }
    }

    pub fn parse(data: &[u8]) -> Result<Self, CssError> {
        let InflatedCss { tag, used_length, storage, inflation, portable } = inflate_css(data)?;
        let capacity = storage.len();
        let (records, append_cursor) = record_view_with_cursor(&storage, capacity, used_length)?;
        if portable && !contains_host_graph(&records) { return Err(CssError::InvalidRecord); }
        Ok(Self {
            used_length,
            tag,
            records,
            logical_capacity: capacity as u32,
            storage: Arc::new(storage),
            inflation: Some(inflation),
            deferred_records: None,
            append_cursor,
        })
    }

    pub fn capacity(&self) -> u32 { self.logical_capacity }

    pub fn used_len(&self) -> u32 { self.used_length }

    pub fn tag(&self) -> u32 { self.tag }

    /// Complete retained allocation. Removal shrinks logical capacity but
    /// leaves this allocation and its inaccessible tail intact.
    pub fn storage(&self) -> &[u8] { &self.storage }

    pub fn used_bytes(&self) -> Result<&[u8], CssError> {
        self.storage.get(..self.used_length as usize).ok_or(CssError::UsedOutOfBounds)
    }

    pub fn inflation_status(&self) -> Option<&CssInflationStatus> { self.inflation.as_ref() }

    /// Restore an application's complete object save, preserving the backing
    /// allocation separately from logical capacity and raw declared usage.
    /// This is deliberately distinct from native nested-container snapshots,
    /// whose unwritten capacity tail is reconstructed as zero.
    ///
    /// `used_length` may be greater than capacity/allocation after native
    /// wrapping removal. Preserve that state: used-byte/file operations must
    /// keep returning their original checked diagnostic until clear/reset.
    pub fn from_storage_state(
        tag: u32, logical_capacity: u32, used_length: u32, storage: Vec<u8>,
    ) -> Result<Self, CssError> {
        if storage.len() > MAX_HOST_GRAPH_CSS_BYTES {
            return Err(CssError::TooLarge);
        }
        if logical_capacity as usize > storage.len() {
            return Err(CssError::Truncated);
        }
        let (records, append_cursor) = record_view_with_cursor(&storage, logical_capacity as usize, used_length)?;
        if storage.len() > MAX_BUFFER && !contains_host_graph(&records) {
            return Err(CssError::TooLarge);
        }
        Ok(Self { used_length, tag, records, logical_capacity, storage: Arc::new(storage), inflation: None, deferred_records: None, append_cursor })
    }

    /// Native 390 allocates and copies logical capacity only. `Clone` instead
    /// preserves the complete backing allocation for internal transactions.
    pub fn try_clone_container(&self) -> Result<Self, CssError> {
        let capacity = self.logical_capacity as usize;
        let mut storage = zero_storage(capacity)?;
        storage.copy_from_slice(self.storage.get(..capacity).ok_or(CssError::InvalidRecord)?);
        let (records, append_cursor) = record_view_with_cursor(&storage, capacity, self.used_length)?;
        Ok(Self {
            used_length: self.used_length,
            tag: self.tag,
            records,
            logical_capacity: self.logical_capacity,
            storage: Arc::new(storage),
            inflation: None,
            deferred_records: None,
            append_cursor,
        })
    }

    pub fn clear(&mut self) {
        self.storage = Arc::new(vec![0; CSS_BLOCK_SIZE]);
        self.logical_capacity = CSS_BLOCK_SIZE as u32;
        self.used_length = 0;
        self.records.clear();
        self.inflation = None;
        self.deferred_records = None;
        self.append_cursor = Some(0);
    }

    pub fn record(&self, id: u32) -> Option<&[u8]> {
        // All constructors and mutations validate the private scan range.
        // Public compatibility fields cannot mutate that private storage.
        self.try_record(id).expect("CSS private storage was validated")
    }

    pub fn try_record(&self, id: u32) -> Result<Option<&[u8]>, CssError> {
        Ok(find_record_with_tail(&self.storage, self.logical_capacity as usize, id,
            self.deferred_records.map(|records| records.zero_tail))?
            .map(|(_, body, end)| &self.storage[body..end]))
    }

    pub fn append(&mut self, id: u32, data: &[u8]) -> Result<(), CssError> {
        if data.len() > MAX_BUFFER { return Err(CssError::TooLarge); }
        self.append_with_limit(id, data, self.storage_limit())
    }

    pub fn append_host_graph(&mut self, id: u32, data: &[u8]) -> Result<(), CssError> {
        if data.len() > MAX_HOST_GRAPH_BYTES { return Err(CssError::TooLarge); }
        if !data.starts_with(HOST_GRAPH_MAGIC) { return Err(CssError::InvalidRecord); }
        self.append_with_limit(id, data, MAX_HOST_GRAPH_BYTES + CSS_BLOCK_SIZE)
    }

    fn append_with_limit(&mut self, id: u32, data: &[u8], limit: usize) -> Result<(), CssError> {
        if let Some(checked) = self.deferred_records {
            let mut records = Vec::new();
            scan_records(&self.storage, self.logical_capacity as usize, checked.zero_tail, |id, body| {
                records.push(CssRecord { id, data: body.to_vec() });
            })?;
            self.records = records;
            self.deferred_records = None;
        }
        let length = u32::try_from(data.len()).map_err(|_| CssError::TooLarge)?;
        let mut header = [0; 8];
        header[..4].copy_from_slice(&id.to_le_bytes());
        header[4..].copy_from_slice(&length.to_le_bytes());
        let start = self.used_length as usize;
        let end = start.checked_add(header.len() + data.len());
        if self.append_cursor == Some(self.used_length)
            && self.logical_capacity as usize % CSS_BLOCK_SIZE == 0
            && (id != 0 || !data.is_empty())
        {
            let end = end.filter(|&end| end <= limit).ok_or(CssError::TooLarge)?;
            let crossed = end / CSS_BLOCK_SIZE - start / CSS_BLOCK_SIZE;
            let capacity = (self.logical_capacity as usize).checked_add(crossed * CSS_BLOCK_SIZE)
                .filter(|&capacity| capacity <= limit).ok_or(CssError::TooLarge)?;
            // The legacy scan checks MAX_ITEMS before recognizing a following
            // zero tail. Match that behavior even at the item-count boundary.
            if self.records.len() >= MAX_ITEMS
                || (self.records.len() + 1 == MAX_ITEMS && capacity.saturating_sub(end) >= 8)
            {
                return Err(CssError::TooLarge);
            }
            self.records.try_reserve(1).map_err(|_| CssError::AllocationFailed)?;
            let storage = Arc::make_mut(&mut self.storage);
            if crossed != 0 {
                // Canonical containers have no retained allocation to discard.
                // Vec growth may extend the allocation without copying records.
                storage.try_reserve(capacity - storage.len())
                    .map_err(|_| CssError::AllocationFailed)?;
                storage.resize(capacity, 0);
                self.logical_capacity = capacity as u32;
            }
            storage[start..start + header.len()].copy_from_slice(&header);
            storage[start + header.len()..end].copy_from_slice(data);
            self.records.push(CssRecord { id, data: data.to_vec() });
            self.used_length = end as u32;
            self.append_cursor = Some(self.used_length);
            self.inflation = None;
            return Ok(());
        }
        if let Some(end) = end
            && end <= self.logical_capacity as usize
            && end / CSS_BLOCK_SIZE == start / CSS_BLOCK_SIZE
        {
            let storage = Arc::make_mut(&mut self.storage);
            let saved = &storage[start..end];
            // Common appends only touch a zero-filled tail. Retain any overwritten
            // bytes in loaded or previously removed containers for error rollback.
            let overwritten = (zero_tail_start(saved) != 0).then(|| saved.to_vec());
            let (header_slot, data_slot) = storage[start..end].split_at_mut(header.len());
            header_slot.copy_from_slice(&header);
            data_slot.copy_from_slice(data);
            match record_view_with_cursor(storage, self.logical_capacity as usize, end as u32) {
                Ok((records, append_cursor)) => {
                    self.records = records;
                    self.used_length = end as u32;
                    self.inflation = None;
                    self.append_cursor = append_cursor;
                    return Ok(());
                }
                Err(error) => {
                    let slot = &mut storage[start..end];
                    if let Some(saved) = overwritten {
                        slot.copy_from_slice(&saved);
                    } else {
                        slot.fill(0);
                    }
                    return Err(error);
                }
            }
        }
        let mut candidate = self.clone_storage();
        // 0x6eac10 invokes the grow/write helper twice. Its block arithmetic
        // depends on used-length transitions, not round_up(new used).
        candidate.append_bytes(&header, limit)?;
        candidate.append_bytes(data, limit)?;
        (candidate.records, candidate.append_cursor) = record_view_with_cursor(
            &candidate.storage, candidate.logical_capacity as usize, candidate.used_length)?;
        *self = candidate;
        Ok(())
    }

    pub fn remove(&mut self, id: u32) -> bool {
        self.try_remove(id).expect("CSS private storage was validated")
    }

    pub fn try_remove(&mut self, id: u32) -> Result<bool, CssError> {
        let capacity = self.logical_capacity as usize;
        let Some((start, _, end)) = find_record(&self.storage, capacity, id)? else { return Ok(false); };
        if end >= capacity { return Ok(false); }
        let length = end - start;
        let mut candidate = self.clone_storage();
        Arc::make_mut(&mut candidate.storage).copy_within(end..capacity, start);
        candidate.logical_capacity -= length as u32;
        candidate.used_length = candidate.used_length.wrapping_sub(length as u32);
        candidate.records = record_view(&candidate.storage, candidate.logical_capacity as usize)?;
        if candidate.storage.len() > MAX_BUFFER && !contains_host_graph(&candidate.records) {
            if candidate.logical_capacity as usize > MAX_BUFFER { return Err(CssError::TooLarge); }
            Arc::make_mut(&mut candidate.storage).truncate(MAX_BUFFER);
        }
        *self = candidate;
        Ok(true)
    }

    pub fn to_css(&self) -> Result<Vec<u8>, CssError> {
        self.encoding()?.to_css()
    }

    pub fn encoding(&self) -> Result<CssEncoding, CssError> {
        if self.used_length > self.logical_capacity { return Err(CssError::UsedOutOfBounds); }
        self.used_bytes()?;
        Ok(CssEncoding {
            storage: Arc::clone(&self.storage),
            used_length: self.used_length,
            tag: self.tag,
            graph: self.has_host_graph(),
        })
    }

    pub fn snapshot(&self) -> Result<Vec<u8>, CssError> {
        if self.used_length > self.logical_capacity { return Err(CssError::UsedOutOfBounds); }
        let body = self.used_bytes()?;
        let portable = self.logical_capacity as usize > MAX_BUFFER || CSS_HEADER_SIZE + body.len() > MAX_BUFFER;
        if portable && !self.has_host_graph() {
            return Err(CssError::TooLarge);
        }
        let mut output = Vec::with_capacity(16 + body.len());
        output.extend_from_slice(if portable { PORTABLE_CSS } else { &[0; 4] });
        output.extend_from_slice(&self.logical_capacity.to_le_bytes());
        output.extend_from_slice(&self.used_length.to_le_bytes());
        output.extend_from_slice(&self.tag.to_le_bytes());
        output.extend_from_slice(body);
        Ok(output)
    }

    pub fn from_snapshot(data: &[u8]) -> Result<Self, CssError> {
        if data.len() < 16 {
            return Err(CssError::Truncated);
        }
        let capacity = u32_at(data, 4).ok_or(CssError::Truncated)? as usize;
        let used_length = u32_at(data, 8).ok_or(CssError::Truncated)?;
        let tag = u32_at(data, 12).ok_or(CssError::Truncated)?;
        let used = used_length as usize;
        let portable = data.get(..4) == Some(PORTABLE_CSS) && capacity > MAX_BUFFER;
        let limit = if portable { MAX_HOST_GRAPH_CSS_BYTES } else { MAX_BUFFER };
        if capacity > limit { return Err(CssError::TooLarge); }
        if used > capacity { return Err(CssError::UsedOutOfBounds); }
        let end = CSS_HEADER_SIZE.checked_add(used).ok_or(CssError::TooLarge)?;
        if data.len() < end { return Err(CssError::Truncated); }
        let mut storage = zero_storage(capacity)?;
        // The original restore copies exactly used bytes, ignoring any
        // containing-record suffix as well as the old pointer DWORD.
        storage[..used].copy_from_slice(&data[CSS_HEADER_SIZE..end]);
        let (records, append_cursor) = record_view_with_cursor(&storage, capacity, used_length)?;
        if portable && !contains_host_graph(&records) { return Err(CssError::InvalidRecord); }
        Ok(Self {
            used_length,
            tag,
            records,
            logical_capacity: capacity as u32,
            storage: Arc::new(storage),
            inflation: None,
            deferred_records: None,
            append_cursor,
        })
    }

    fn clone_storage(&self) -> Self {
        Self {
            used_length: self.used_length,
            tag: self.tag,
            records: Vec::new(),
            logical_capacity: self.logical_capacity,
            storage: self.storage.clone(),
            inflation: None,
            deferred_records: None,
            append_cursor: None,
        }
    }

    fn storage_limit(&self) -> usize {
        if self.storage.len() > MAX_BUFFER { MAX_HOST_GRAPH_BYTES + CSS_BLOCK_SIZE } else { MAX_BUFFER }
    }

    fn has_host_graph(&self) -> bool {
        self.deferred_records.map_or_else(|| contains_host_graph(&self.records), |records| records.graph)
    }

    fn append_bytes(&mut self, bytes: &[u8], limit: usize) -> Result<(), CssError> {
        let used = self.used_length as usize;
        if used > self.storage.len() { return Err(CssError::UsedOutOfBounds); }
        let new_used = used.checked_add(bytes.len()).filter(|&used| used <= limit)
            .ok_or(CssError::TooLarge)?;
        let crossed = new_used / CSS_BLOCK_SIZE - used / CSS_BLOCK_SIZE;
        if crossed != 0 {
            let capacity = (self.logical_capacity as usize).checked_add(
                crossed.checked_mul(CSS_BLOCK_SIZE).ok_or(CssError::TooLarge)?
            ).filter(|&capacity| capacity <= limit).ok_or(CssError::TooLarge)?;
            let mut replacement = zero_storage(capacity)?;
            // Reallocation copies logical capacity, not retained allocation.
            let previous = self.logical_capacity as usize;
            replacement[..previous].copy_from_slice(&self.storage[..previous]);
            self.storage = Arc::new(replacement);
            self.logical_capacity = capacity as u32;
        }
        Arc::make_mut(&mut self.storage).get_mut(used..new_used).ok_or(CssError::UsedOutOfBounds)?
            .copy_from_slice(bytes);
        self.used_length = new_used as u32;
        Ok(())
    }
}

impl CssEncoding {
    pub fn to_css(&self) -> Result<Vec<u8>, CssError> {
        let body = &self.storage[..self.used_length as usize];
        let compression = if self.graph && body.len() >= MAX_BUFFER {
            Compression::fast()
        } else if body.len() >= MAX_BUFFER - 2 * 1024 * 1024 {
            // Preserve the compression headroom for records near the size cap.
            Compression::best()
        } else {
            Compression::default()
        };
        let mut encoder = ZlibEncoder::new(vec![0; CSS_HEADER_SIZE], compression);
        encoder.write_all(body).map_err(|_| CssError::TooLarge)?;
        let mut output = encoder.finish().map_err(|_| CssError::TooLarge)?;
        let compressed_length = u32::try_from(output.len() - CSS_HEADER_SIZE).map_err(|_| CssError::TooLarge)?;
        let portable = body.len() >= MAX_BUFFER || output.len() > MAX_BUFFER;
        let limit = if portable && self.graph { MAX_HOST_GRAPH_CSS_BYTES } else { MAX_BUFFER };
        if (portable && !self.graph) || output.len() > limit {
            return Err(CssError::TooLarge);
        }
        output[..4].copy_from_slice(if portable { PORTABLE_CSS } else { b"CSS\0" });
        output[4..8].copy_from_slice(&compressed_length.to_le_bytes());
        output[8..12].copy_from_slice(&self.used_length.to_le_bytes());
        output[12..16].copy_from_slice(&self.tag.to_le_bytes());
        Ok(output)
    }
}

fn zero_storage(capacity: usize) -> Result<Vec<u8>, CssError> {
    let mut storage = Vec::new();
    storage.try_reserve_exact(capacity).map_err(|_| CssError::AllocationFailed)?;
    storage.resize(capacity, 0);
    Ok(storage)
}

struct InflatedCss {
    tag: u32,
    used_length: u32,
    storage: Vec<u8>,
    inflation: CssInflationStatus,
    portable: bool,
}

fn inflate_css(data: &[u8]) -> Result<InflatedCss, CssError> {
    let portable = data.get(..4) == Some(PORTABLE_CSS);
    let limit = CssFile::file_size_limit(data.get(..4).unwrap_or_default());
    if data.len() > limit { return Err(CssError::TooLarge); }
    if !portable && data.get(..4) != Some(b"CSS\0") { return Err(CssError::InvalidSignature); }
    if data.len() < CSS_HEADER_SIZE { return Err(CssError::Truncated); }
    let compressed_length = u32_at(data, 4).ok_or(CssError::Truncated)? as usize;
    let used_length = u32_at(data, 8).ok_or(CssError::Truncated)?;
    let tag = u32_at(data, 12).ok_or(CssError::Truncated)?;
    let capacity = (used_length as usize / CSS_BLOCK_SIZE + 1)
        .checked_mul(CSS_BLOCK_SIZE).filter(|&capacity| capacity <= limit).ok_or(CssError::TooLarge)?;
    let end = CSS_HEADER_SIZE.checked_add(compressed_length).ok_or(CssError::TooLarge)?;
    let compressed = data.get(CSS_HEADER_SIZE..end).ok_or(CssError::Truncated)?;
    // Preserve bytes inflated before a zlib error and trust the declared
    // native used length independently of zlib's total_out.
    let mut storage = zero_storage(capacity)?;
    let inflation = inflate_container(compressed, &mut storage, limit);
    if portable && (!inflation.stream_end || inflation.output_truncated || inflation.output_written != used_length) {
        return Err(CssError::InvalidCompression);
    }
    Ok(InflatedCss { tag, used_length, storage, inflation, portable })
}

fn contains_host_graph(records: &[CssRecord]) -> bool {
    records.iter().any(|record| record.data.starts_with(HOST_GRAPH_MAGIC))
}

fn inflate_container(input: &[u8], storage: &mut [u8], limit: usize) -> CssInflationStatus {
    let mut decoder = Decompress::new(true);
    let mut result = CssInflationStatus::default();
    let mut scratch = [0u8; 0x1000];
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let written = result.output_written as usize;
        let available = storage.len() - written;
        let direct = available >= scratch.len();
        let output = if direct {
            &mut storage[written..written + scratch.len()]
        } else {
            &mut scratch[..]
        };
        let status = decoder.decompress(
            &input[before_in as usize..], output, FlushDecompress::None,
        );
        let produced = (decoder.total_out() - before_out) as usize;
        let length = produced.min(available);
        if !direct {
            storage[written..written + length].copy_from_slice(&scratch[..length]);
        } else if status.is_err() {
            // Only total_out bytes were retained by the scratch-buffer path.
            output[length..].fill(0);
        }
        result.output_written += length as u32;
        result.input_consumed = decoder.total_in() as u32;
        result.output_truncated |= length != produced;
        // The original helper continues consuming input after capacity is
        // full. Keep that behavior for bounded streams, with an explicit
        // diagnostic when discarded expansion would exceed the reader limit.
        if decoder.total_out() > limit as u64 {
            result.limit_reached = true;
            break;
        }
        match status {
            Ok(Status::StreamEnd) => { result.stream_end = true; break; }
            Err(error) => { result.error = Some(error.to_string()); break; }
            _ => {}
        }
        if produced == 0 && decoder.total_in() == before_in { break; }
    }
    result
}

fn record_end(storage: &[u8], offset: usize) -> Result<usize, CssError> {
    let length = u32_at(storage, offset + 4).ok_or(CssError::InvalidRecord)? as usize;
    offset.checked_add(8).and_then(|body| body.checked_add(length))
        .filter(|&end| end <= storage.len()).ok_or(CssError::InvalidRecord)
}

fn find_record(storage: &[u8], capacity: usize, id: u32) -> Result<Option<(usize, usize, usize)>, CssError> {
    find_record_with_tail(storage, capacity, id, None)
}

fn find_record_with_tail(storage: &[u8], capacity: usize, id: u32, mut zero_tail: Option<usize>)
    -> Result<Option<(usize, usize, usize)>, CssError> {
    if capacity > storage.len() { return Err(CssError::InvalidRecord); }
    let mut offset = 0;
    for _ in 0..=MAX_ITEMS {
        // Safe boundary for a partial header at the logical allocation end.
        if capacity.saturating_sub(offset) < 8 { return Ok(None); }
        let found = u32_at(storage, offset).ok_or(CssError::InvalidRecord)?;
        let end = record_end(storage, offset)?;
        if found == id { return Ok(Some((offset, offset + 8, end))); }
        if found == 0 && end == offset + 8
            && offset >= *zero_tail.get_or_insert_with(|| zero_tail_start(&storage[..capacity]))
        {
            return Ok(None);
        }
        offset = end;
    }
    Err(CssError::TooLarge)
}

fn record_view(data: &[u8], capacity: usize) -> Result<Vec<CssRecord>, CssError> {
    record_view_with_cursor(data, capacity, u32::MAX).map(|(records, _)| records)
}

fn record_view_with_cursor(data: &[u8], capacity: usize, used_length: u32)
    -> Result<(Vec<CssRecord>, Option<u32>), CssError> {
    if capacity > data.len() { return Err(CssError::InvalidRecord); }
    let zero_tail = zero_tail_start(&data[..capacity]);
    let mut records = Vec::new();
    let offset = scan_records(data, capacity, zero_tail, |id, body| {
        records.push(CssRecord { id, data: body.to_vec() });
    })?;
    let cursor = (data.len() == capacity
        && offset == used_length as usize
        && offset >= zero_tail
        && capacity > offset).then_some(used_length);
    Ok((records, cursor))
}

fn scan_records(data: &[u8], capacity: usize, zero_tail: usize, mut record: impl FnMut(u32, &[u8]))
    -> Result<usize, CssError> {
    let mut offset = 0usize;
    let mut count = 0;
    while capacity.saturating_sub(offset) >= 8 {
        if count >= MAX_ITEMS { return Err(CssError::TooLarge); }
        let id = u32_at(data, offset).ok_or(CssError::InvalidRecord)?;
        let end = record_end(data, offset)?;
        // Deterministic zero fill makes ID zero queryable at the first empty
        // tail header. Avoid materializing millions of synthetic view rows.
        if id == 0 && end == offset + 8 && offset >= zero_tail {
            break;
        }
        record(id, &data[offset + 8..end]);
        count += 1;
        offset = end;
    }
    Ok(offset)
}

fn zero_tail_start(data: &[u8]) -> usize {
    const ZEROS: [u8; 32] = [0; 32];
    let mut end = data.len();
    let chunks = data.rchunks_exact(ZEROS.len());
    let remainder = chunks.remainder();
    for chunk in chunks {
        if chunk != ZEROS {
            let last = chunk.iter().rposition(|&byte| byte != 0).unwrap();
            return end - ZEROS.len() + last + 1;
        }
        end -= ZEROS.len();
    }
    remainder.iter().rposition(|&byte| byte != 0).map_or(0, |offset| offset + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_deferred_load_preserves_queries_reencoding_and_writes() -> Result<(), CssError> {
        let mut original = CssFile::new(17);
        original.append(42, b"first")?;
        original.append(42, b"second")?;
        let bytes = original.to_css()?;
        let mut eager = CssFile::parse(&bytes)?;
        let mut deferred = CssFile::from_css_deferred(&bytes)?.unwrap();
        let view = CssReadView::from_css(&bytes)?.unwrap();
        assert!(deferred.records.is_empty());
        assert_eq!(deferred.try_record(42)?, Some(b"first".as_slice()));
        assert_eq!(deferred.try_record(0)?, eager.try_record(0)?);
        assert_eq!(deferred.inflation_status(), view.inflation_status());
        assert_eq!(deferred.to_css()?, bytes);
        assert_eq!(deferred.snapshot()?, eager.snapshot()?);

        let mut remove_first = deferred.clone();
        assert!(remove_first.try_remove(42)?);
        assert_eq!(remove_first.try_record(42)?, Some(b"second".as_slice()));

        eager.append(6, b"new")?;
        deferred.append(6, b"new")?;
        assert_eq!(deferred, eager);
        assert_eq!(deferred.records, eager.records);
        assert!(deferred.deferred_records.is_none());
        Ok(())
    }

    #[test]
    fn portable_css_roundtrips_a_file_over_the_ordinary_limit() -> Result<(), CssError> {
        let mut payload = vec![0; MAX_BUFFER + 1024];
        let mut rng = 0xaceu32;
        for pixel in payload.as_chunks_mut::<4>().0 {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            *pixel = rng.to_le_bytes();
        }
        payload[..HOST_GRAPH_MAGIC.len()].copy_from_slice(HOST_GRAPH_MAGIC);
        let mut file = CssFile::new(1000);
        assert_eq!(file.append(42, &payload), Err(CssError::TooLarge));
        file.append_host_graph(42, &payload)?;
        let mut encoded = file.to_css()?;
        drop(file);
        assert!(encoded.len() > MAX_BUFFER);
        assert_eq!(&encoded[..4], PORTABLE_CSS);
        encoded[..4].copy_from_slice(b"CSS\0");
        assert_eq!(CssFile::parse(&encoded).unwrap_err(), CssError::TooLarge);
        encoded[..4].copy_from_slice(PORTABLE_CSS);
        let restored = CssFile::from_css(&encoded)?.unwrap();
        assert_eq!(restored.try_record(42)?, Some(payload.as_slice()));
        assert_eq!(restored.inflation_status().unwrap().output_written, restored.used_len());
        Ok(())
    }

    #[test]
    fn css_append_rolls_back_an_invalid_write_inside_logical_capacity() {
        let mut storage = vec![0; 31];
        storage[..4].copy_from_slice(&1_u32.to_le_bytes());
        storage[4..8].copy_from_slice(&4_u32.to_le_bytes());
        storage[8..12].copy_from_slice(b"keep");
        let mut container = CssFile::from_storage_state(7, 31, 1, storage).unwrap();
        let before = container.clone();

        assert_eq!(container.append(0x1122_3344, b"new"), Err(CssError::InvalidRecord));
        assert_eq!(container, before);
        assert_eq!(container.records, before.records);
        assert_eq!(container.try_record(1).unwrap(), Some(b"keep".as_slice()));
    }

    #[test]
    fn css_incremental_append_matches_rebuild_at_a_crossed_block() -> Result<(), CssError> {
        let mut incremental = CssFile::new(7);
        let mut rebuilt = incremental.clone();
        let large = vec![0x42; CSS_BLOCK_SIZE - 12];
        for (id, body) in [(1, large.as_slice()), (2, b"split header"), (0, b""), (3, b"trailing")] {
            incremental.append(id, body)?;
            rebuilt.append_cursor = None;
            rebuilt.append(id, body)?;
            assert_eq!(incremental, rebuilt);
            assert_eq!(incremental.records, rebuilt.records);
        }
        let reopened = CssFile::parse(&incremental.to_css()?)?;
        assert_eq!(reopened, incremental);
        assert_eq!(reopened.append_cursor, Some(reopened.used_len()));
        Ok(())
    }
}
