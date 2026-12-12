use crate::{RuntimeError, RuntimeResult};
use blowfish::{
    BlowfishLE,
    cipher::{BlockDecrypt, KeyInit},
};
use cs2_formats::{Archive, ArchiveEntry, ConfigXml};
use cs2_formats::archive::RawEncryptedDirectory;
use encoding_rs::SHIFT_JIS;
use serde::{Deserialize, Serialize, ser::{SerializeMap, SerializeSeq}};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::time::SystemTime;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use crate::resource_router::{GameLanguage, MAX_ARCHIVE_KEY_BYTES, MAX_PATH_UNITS, ResourceMode, ResourceRouter, RoutedResource, directory_key, encode_wide_name, wide_query_key};

#[path = "resource_labyrinth.rs"]
mod labyrinth;
pub(crate) use labyrinth::LABYRINTH_PATCH;

const KIF_HEADER_SIZE: u64 = 8;
const KIF_STANDARD_ENTRY_SIZE: u64 = 72;
const KIF_LEGACY_ENTRY_SIZE: u64 = 40;
const MAX_KIF_ENTRIES: u32 = 1_000_000;
const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;
const PARALLEL_KIF_BYTES: usize = 512 * 1024;
#[cfg(unix)]
const MAX_IDLE_ARCHIVES: usize = 16;
const CONFIG_BOOTSTRAP_PREFIXES: [&str; 4] = ["config/", "", "system/config/", "system/"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryFile {
    pub relative_path: PathBuf,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ArchiveStatus {
    Indexed,
    Encrypted { raw_entry_count: u32 },
    NotAnArchive,
    Malformed { reason: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ArchiveLayout {
    Standard64,
    Legacy32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveIndex {
    pub path: PathBuf,
    pub entry_count: u32,
    pub entries: Vec<ArchiveResourceEntry>,
    pub status: ArchiveStatus,
    #[serde(default)]
    pub layout: Option<ArchiveLayout>,
    payload_key: Option<u32>,
    pub name_seed: Option<u32>,
    pub name_seed_score: Option<i64>,
}

impl ArchiveIndex {
    pub fn is_encrypted(&self) -> bool {
        matches!(self.status, ArchiveStatus::Encrypted { .. })
            || self.payload_key.is_some()
            || self.name_seed.is_some()
    }

    pub fn is_readable(&self) -> bool {
        matches!(self.status, ArchiveStatus::Indexed)
    }

    pub fn raw_entry_count(&self) -> u32 {
        match self.status {
            ArchiveStatus::Encrypted { raw_entry_count } => raw_entry_count,
            _ => self.entry_count,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveResourceEntry {
    pub name: String,
    pub raw_name: Vec<u8>,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ResourceLocation {
    File {
        path: PathBuf,
    },
    Archive {
        path: PathBuf,
        offset: u64,
        size: u64,
        name_seed: Option<u32>,
        payload_key: Option<u32>,
    },
}

impl ResourceLocation {
    fn path(&self) -> &Path {
        match self {
            Self::File { path } | Self::Archive { path, .. } => path,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceCandidate {
    pub name: String,
    pub location: ResourceLocation,
    pub size: u64,
    pub priority: i32,
}

/// Physical file version and the precise routed payload, including archive range and cipher.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceStamp {
    location: ResourceLocation,
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}

impl ResourceStamp {
    pub fn payload_size(&self) -> u64 {
        match &self.location {
            ResourceLocation::File { .. } => self.len,
            ResourceLocation::Archive { size, .. } => *size,
        }
    }

    pub fn observe(candidate: &ResourceCandidate) -> Option<Self> {
        let metadata = fs::metadata(candidate.location.path()).ok()?;
        Self::observe_metadata(candidate, &metadata)
    }

    /// Construct a resource stamp from a transaction-local physical-file
    /// observation. Callers must never persist the metadata between polls.
    pub fn observe_metadata(candidate: &ResourceCandidate, metadata: &fs::Metadata) -> Option<Self> {
        if !metadata.is_file() { return None; }
        if let ResourceLocation::Archive { offset, size, .. } = &candidate.location
            && offset.checked_add(*size)? > metadata.len() { return None; }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            location: candidate.location.clone(),
            len: metadata.len(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            inode: (metadata.dev(), metadata.ino(), metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ScanDiagnosticLevel {
    Warning,
    Error,
}

#[derive(Debug)]
struct ArchiveHandle {
    #[cfg(unix)]
    path: PathBuf,
    file: File,
    metadata: fs::Metadata,
}

type CandidateId = u32;
type ArchiveDirectoryLookup = BTreeMap<Vec<u8>, Option<CandidateId>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexedArchiveRange {
    offset: u64,
    size: u64,
    name_seed: Option<u32>,
    payload_key: Option<u32>,
}

#[derive(Debug, Clone)]
struct CandidateRecord {
    name: String,
    path: Arc<PathBuf>,
    archive: Option<IndexedArchiveRange>,
    size: u64,
    priority: i32,
    expanded: OnceLock<Box<ResourceCandidate>>,
}

impl CandidateRecord {
    fn new(name: String, path: Arc<PathBuf>, archive: Option<IndexedArchiveRange>, size: u64, priority: i32) -> Self {
        Self { name, path, archive, size, priority, expanded: OnceLock::new() }
    }

    fn to_public(&self) -> ResourceCandidate {
        let path = self.path.as_ref().clone();
        let location = match self.archive {
            None => ResourceLocation::File { path },
            Some(range) => ResourceLocation::Archive {
                path, offset: range.offset, size: range.size,
                name_seed: range.name_seed, payload_key: range.payload_key,
            },
        };
        ResourceCandidate { name: self.name.clone(), location, size: self.size, priority: self.priority }
    }

    fn public(&self) -> &ResourceCandidate {
        self.expanded.get_or_init(|| Box::new(self.to_public()))
    }

    fn same_source(&self, candidate: &ResourceCandidate) -> bool {
        self.size == candidate.size && self.path.as_path() == candidate.location.path()
            && match (&candidate.location, self.archive) {
                (ResourceLocation::File { .. }, None) => true,
                (ResourceLocation::Archive { offset, size, name_seed, payload_key, .. }, Some(range)) =>
                    range == IndexedArchiveRange {
                        offset: *offset, size: *size, name_seed: *name_seed, payload_key: *payload_key,
                    },
                _ => false,
            }
    }
}

#[derive(Debug, Clone, Default)]
struct CandidateGroup {
    ids: Vec<CandidateId>,
    expanded: OnceLock<Box<[ResourceCandidate]>>,
}

#[derive(Debug, Clone, Default)]
struct CandidateDirectory {
    records: Vec<CandidateRecord>,
    aliases: BTreeMap<String, CandidateGroup>,
}

impl CandidateDirectory {
    fn push(&mut self, record: CandidateRecord) -> Option<CandidateId> {
        let id = CandidateId::try_from(self.records.len()).ok()?;
        self.records.push(record);
        Some(id)
    }

    fn add_alias(&mut self, alias: &str, id: CandidateId) -> RuntimeResult<()> {
        let key = normalize_name(alias);
        if key.is_empty() {
            return Err(RuntimeError::InvalidResourceName(alias.to_string()));
        }
        self.aliases.entry(key).or_default().ids.push(id);
        Ok(())
    }

    fn record(&self, id: CandidateId) -> &CandidateRecord {
        &self.records[id as usize]
    }

    fn ids(&self, key: &str) -> &[CandidateId] {
        self.aliases.get(key).map_or(&[], |group| group.ids.as_slice())
    }

    fn group(&self, key: &str) -> &[ResourceCandidate] {
        let Some(group) = self.aliases.get(key) else { return &[]; };
        group.expanded.get_or_init(|| group.ids.iter()
            .map(|id| self.record(*id).to_public()).collect())
    }

    fn sort(&mut self) {
        let records = &self.records;
        for group in self.aliases.values_mut() {
            group.ids.sort_by(|&left, &right| compare_candidates(&records[left as usize], &records[right as usize]));
            group.ids.dedup_by(|left, right| {
                let (left, right) = (&records[*left as usize], &records[*right as usize]);
                left.name == right.name && left.size == right.size && left.priority == right.priority
                    && left.path == right.path && left.archive == right.archive
            });
        }
    }
}

struct SerializedCandidateGroup<'a>(&'a CandidateDirectory, &'a CandidateGroup);

impl Serialize for SerializedCandidateGroup<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.1.ids.len()))?;
        for id in &self.1.ids {
            sequence.serialize_element(&self.0.record(*id).to_public())?;
        }
        sequence.end()
    }
}

impl Serialize for CandidateDirectory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.aliases.len()))?;
        for (alias, group) in &self.aliases {
            map.serialize_entry(alias, &SerializedCandidateGroup(self, group))?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for CandidateDirectory {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let legacy = BTreeMap::<String, Vec<ResourceCandidate>>::deserialize(deserializer)?;
        let mut directory = Self::default();
        let mut paths = BTreeSet::<Arc<PathBuf>>::new();
        for (alias, candidates) in legacy {
            let mut group = CandidateGroup::default();
            for candidate in candidates {
                let (path, archive) = match candidate.location {
                    ResourceLocation::File { path } => (path, None),
                    ResourceLocation::Archive { path, offset, size, name_seed, payload_key } =>
                        (path, Some(IndexedArchiveRange { offset, size, name_seed, payload_key })),
                };
                let path = if let Some(existing) = paths.get(&path) { Arc::clone(existing) } else {
                    let path = Arc::new(path);
                    paths.insert(Arc::clone(&path));
                    path
                };
                let record = CandidateRecord::new(candidate.name, path, archive, candidate.size, candidate.priority);
                let id = directory.push(record).ok_or_else(|| serde::de::Error::custom("too many resource candidates"))?;
                group.ids.push(id);
            }
            directory.aliases.insert(alias, group);
        }
        Ok(directory)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanDiagnostic {
    pub level: ScanDiagnosticLevel,
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceIndex {
    root: PathBuf,
    files: Arc<Vec<DirectoryFile>>,
    archives: Arc<Vec<ArchiveIndex>>,
    candidates: Arc<CandidateDirectory>,
    diagnostics: Arc<Vec<ScanDiagnostic>>,
    #[serde(default)]
    archive_name_seed: Option<u32>,
    #[serde(default)]
    archive_name_seeds: Arc<Vec<u32>>,
    #[serde(default)]
    game_language: GameLanguage,
    #[serde(default)]
    routing: Option<Arc<ResourceRouter>>,
    #[serde(default)]
    routing_base: PathBuf,
    #[serde(default)]
    routing_error: Option<String>,
    /// The startup document used to prepare the mounts. Category lookup is
    /// based on this startup state, not on a later search for a loose alias.
    #[serde(default)]
    routing_startup: Option<Arc<Vec<u8>>>,
    #[serde(skip)]
    routing_document: Arc<OnceLock<Result<Arc<ConfigXml>, String>>>,
    #[serde(skip)]
    startup_files: Arc<Mutex<Vec<StartupFile>>>,
    #[serde(skip)]
    category_slots: Arc<OnceLock<CategorySlots>>,
    #[serde(skip)]
    directory_lookups: Arc<OnceLock<Vec<OnceLock<ArchiveDirectoryLookup>>>>,
    #[serde(skip)]
    file_lookup: Arc<OnceLock<BTreeMap<String, CandidateId>>>,
    #[cfg(unix)]
    #[serde(skip)]
    archive_handles: Arc<Mutex<Vec<ArchiveHandle>>>,
    #[serde(skip)]
    payload_ciphers: Arc<RwLock<BTreeMap<u32, Arc<BlowfishLE>>>>,
}

#[derive(Debug)]
struct StartupFile {
    version: ResourceStamp,
    document: Arc<ConfigXml>,
}

#[derive(Debug, Clone, Default)]
struct CategorySlots {
    slots: BTreeMap<Vec<u8>, u32>,
    invalid_name: bool,
}

impl CategorySlots {
    fn from_config(config: &ConfigXml) -> Self {
        let mut categories = Self::default();
        for slot in 0..128 {
            let key = format!("int{slot:02}");
            let path = [b"document".as_slice(), b"INT", key.as_bytes(), b"name"];
            let name = config.text(&path).unwrap_or_default();
            if name.len() >= 32 {
                // The original lookup stops at the first malformed name.
                // Earlier matching slots remain usable.
                categories.invalid_name = true;
                break;
            }
            categories.slots.entry(name.to_ascii_lowercase()).or_insert(slot);
        }
        categories
    }

    fn get(&self, category: &[u8]) -> RuntimeResult<Option<u32>> {
        let mut folded = [0; 31];
        if let Some(folded) = folded.get_mut(..category.len()) {
            folded.copy_from_slice(category);
            folded.make_ascii_lowercase();
            if let Some(&slot) = self.slots.get(&*folded) {
                return Ok(Some(slot));
            }
        }
        if self.invalid_name {
            return Err(RuntimeError::Host("INT name exceeds original capacity".into()));
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigMatch {
    Startup,
    Sound,
    Language,
    GameDefinition,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ConfigKind {
    Startup,
    Sound,
    Language,
    GameDefinition,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigCandidate {
    pub kind: ConfigKind,
    pub requested_name: String,
    pub resource: ResourceCandidate,
}

pub enum ResourceReader {
    File(File),
    Archive(Cursor<Vec<u8>>),
}

pub struct BoundedReader {
    file: File,
    start: u64,
    length: u64,
    position: u64,
}

/// A bounded encoded-media reader. Complete Blowfish blocks are decrypted
/// independently. The final 0..7 bytes retain the archive's original clear tail.
pub struct MediaResourceReader {
    source: BoundedReader,
    encrypted: Option<EncryptedMedia>,
}

const MEDIA_BLOCK_BYTES: usize = 8;
const MEDIA_BUFFER_BYTES: usize = 64 * 1024;

struct EncryptedMedia {
    cipher: Arc<BlowfishLE>,
    buffer: Vec<u8>,
    buffered: std::ops::Range<u64>,
    position: u64,
}

impl MediaResourceReader {
    fn new(source: BoundedReader, cipher: Option<Arc<BlowfishLE>>) -> Self {
        Self {
            source,
            encrypted: cipher.map(|cipher| EncryptedMedia {
                cipher,
                buffer: Vec::new(),
                buffered: 0..0,
                position: 0,
            }),
        }
    }
}

impl ResourceIndex {
    /// Media decoding uses a stream rather than the small resource Vec API.
    /// The caller supplies a finite encoded-size ceiling (for example 4 GiB).
    pub fn open_media(
        &self, name: impl AsRef<str>, max_bytes: u64,
    ) -> RuntimeResult<MediaResourceReader> {
        let name = name.as_ref();
        self.open_routed_media(name, None, max_bytes)?
            .ok_or_else(|| RuntimeError::ResourceNotFound(name.to_owned()))?
    }

    /// Route and open media using a single file handle. The optional mode
    /// overrides default filename routing. Errors in the selected source's
    /// range or cipher are returned separately from routing errors.
    pub fn open_routed_media(
        &self, name: &str, mode: Option<ResourceMode>, max_bytes: u64,
    ) -> RuntimeResult<Option<RuntimeResult<MediaResourceReader>>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let wide = encode_wide_name(name, &mut scratch)?;
        let mode = match mode { Some(mode) => mode, None => self.default_resource_mode(wide)? };
        Ok(self.open_routed_resource(wide, mode)?.map(|(candidate, file, length)| {
            let archive = candidate.archive.map(|range| (range.offset, range.size, range.payload_key));
            let range = media_range(candidate.size, archive, max_bytes)?;
            self.media_reader(file, length, range)
        }))
    }

    pub fn open_media_candidate(
        &self, candidate: &ResourceCandidate, max_bytes: u64,
    ) -> RuntimeResult<MediaResourceReader> {
        self.ensure_indexed_candidate(candidate)?;
        let archive = match &candidate.location {
            ResourceLocation::File { .. } => None,
            ResourceLocation::Archive { offset, size, payload_key, .. } => Some((*offset, *size, *payload_key)),
        };
        let range = media_range(candidate.size, archive, max_bytes)?;
        let path = candidate.location.path();
        let io = |source| RuntimeError::Io { path: path.to_path_buf(), source };
        let file = File::open(path).map_err(io)?;
        let length = file.metadata().map_err(io)?.len();
        self.media_reader(file, length, range)
    }

    fn media_reader(
        &self, file: File, file_length: u64, (start, length, key): (u64, u64, Option<u32>),
    ) -> RuntimeResult<MediaResourceReader> {
        if start.checked_add(length).is_none_or(|end| end > file_length) {
            return Err(RuntimeError::Archive("media entry points outside its current file".into()));
        }
        let cipher = key.map(|key| self.payload_cipher(key)).transpose()?;
        Ok(MediaResourceReader::new(
            BoundedReader { file, start, length, position: 0 }, cipher,
        ))
    }

    pub fn scan(root: impl AsRef<Path>) -> RuntimeResult<Self> {
        Self::scan_with_language(root, GameLanguage::Automatic)
    }

    pub fn scan_with_language(root: impl AsRef<Path>, language: GameLanguage) -> RuntimeResult<Self> {
        let root = root.as_ref().to_path_buf();
        if !root.is_dir() {
            return Err(RuntimeError::MissingGameDirectory(root));
        }
        let mut paths = Vec::new();
        collect_files(&root, &mut paths)?;
        paths.sort_by_key(|path| path_sort_key(path));
        let name_seeds = find_archive_name_seeds(&root, &paths);
        Self::scan_inventory(root, paths, &name_seeds, language)
    }

    pub fn scan_with_name_seed(
        root: impl AsRef<Path>,
        name_seed: Option<u32>,
    ) -> RuntimeResult<Self> {
        let seeds = name_seed.into_iter().collect::<Vec<_>>();
        Self::scan_with_name_seeds(root, &seeds)
    }

    /// Scan a game directory with an ordered set of executable-derived archive
    /// name seeds. Each encrypted archive may select the first seed that
    /// produces a valid directory; this supports coexisting localized/runtime
    /// executable variants without changing the explicit single-seed API.
    pub fn scan_with_name_seeds(root: impl AsRef<Path>, name_seeds: &[u32]) -> RuntimeResult<Self> {
        let root = root.as_ref().to_path_buf();
        if !root.is_dir() {
            return Err(RuntimeError::MissingGameDirectory(root));
        }
        let mut paths = Vec::new();
        collect_files(&root, &mut paths)?;
        paths.sort_by_key(|path| path_sort_key(path));
        Self::scan_inventory(root, paths, name_seeds, GameLanguage::Automatic)
    }

    fn scan_inventory(root: PathBuf, paths: Vec<PathBuf>, name_seeds: &[u32], game_language: GameLanguage) -> RuntimeResult<Self> {
        let name_seeds = name_seeds
            .iter()
            .copied()
            .fold(Vec::new(), |mut seeds, seed| {
                if !seeds.contains(&seed) {
                    seeds.push(seed);
                }
                seeds
            });

        let mut index = Self {
            root,
            files: Arc::default(),
            archives: Arc::default(),
            candidates: Arc::default(),
            diagnostics: Arc::default(),
            archive_name_seed: name_seeds.first().copied(),
            archive_name_seeds: Arc::new(name_seeds.clone()),
            game_language,
            routing: None,
            routing_base: PathBuf::new(),
            routing_startup: None,
            routing_document: Arc::default(),
            startup_files: Arc::default(),
            category_slots: Arc::default(),
            routing_error: None,
            directory_lookups: Arc::default(),
            file_lookup: Arc::default(),
            #[cfg(unix)]
            archive_handles: Arc::default(),
            payload_ciphers: Arc::default(),
        };

        for path in paths {
            let metadata = fs::metadata(&path).map_err(|source| RuntimeError::Io {
                path: path.clone(),
                source,
            })?;
            let relative_path = path
                .strip_prefix(&index.root)
                .map_err(|_| RuntimeError::InvalidResourceName(path.display().to_string()))?
                .to_path_buf();
            let size = metadata.len();
            Arc::make_mut(&mut index.files).push(DirectoryFile {
                relative_path: relative_path.clone(),
                size,
            });

            let priority = directory_priority(&relative_path);
            let shared_path = Arc::new(path.clone());
            let name = relative_path.to_string_lossy();
            let candidates = Arc::make_mut(&mut index.candidates);
            let id = candidates.push(CandidateRecord::new(
                name.to_string(), Arc::clone(&shared_path), None, size, priority,
            )).ok_or_else(candidate_limit_error)?;
            candidates.add_alias(&name, id)?;

            if let Some(file_name) = relative_path.file_name().and_then(|name| name.to_str()) {
                if relative_path.components().count() > 1 {
                    let id = candidates.push(CandidateRecord::new(
                        name.to_string(), Arc::clone(&shared_path), None, size, priority - 1,
                    )).ok_or_else(candidate_limit_error)?;
                    candidates.add_alias(file_name, id)?;
                }
            }

            let archive = if path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("int"))
            {
                Some(parse_archive(&path, relative_path, &name_seeds)?)
            } else if path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(LABYRINTH_PATCH)) {
                labyrinth::scan(&path, relative_path, size)?
            } else {
                None
            };
            if let Some(archive) = archive {
                let priority = archive_priority(&archive.path);
                let qualified_path = archive.path.to_string_lossy().replace('\\', "/");
                let basename = archive.path.file_name().and_then(|value| value.to_str())
                    .filter(|name| !qualified_path.eq_ignore_ascii_case(name));
                for entry in &archive.entries {
                    let range = IndexedArchiveRange { offset: entry.offset, size: entry.size,
                        name_seed: archive.name_seed, payload_key: archive.payload_key };
                    let id = candidates.push(CandidateRecord::new(
                        entry.name.clone(), Arc::clone(&shared_path), Some(range), entry.size, priority,
                    )).ok_or_else(candidate_limit_error)?;
                    candidates.add_alias(&entry.name, id)?;
                    // A virtual resource contains the archive identity. Keeping
                    // it avoids taking a same-named entry from another mount.
                    let qualified = format!("{qualified_path}/{}", entry.name);
                    candidates.add_alias(&qualified, id)?;
                    if let Some(file_name) = basename {
                        let alias = format!("{file_name}/{}", entry.name);
                        candidates.add_alias(&alias, id)?;
                    }
                }
                let diagnostic = match &archive.status {
                    ArchiveStatus::Encrypted { .. } => {
                        Some("archive is encrypted and needs the executable name seed".to_string())
                    }
                    ArchiveStatus::Malformed { reason } => Some(reason.clone()),
                    ArchiveStatus::Indexed | ArchiveStatus::NotAnArchive => None,
                };
                if let Some(message) = diagnostic {
                    Arc::make_mut(&mut index.diagnostics).push(ScanDiagnostic {
                        level: ScanDiagnosticLevel::Warning,
                        path: archive.path.clone(),
                        message,
                    });
                }
                Arc::make_mut(&mut index.archives).push(archive);
            }
        }

        Arc::make_mut(&mut index.candidates).sort();

        index.prepare_archive_lookups();

        // Keep inventory usable when startup data is corrupt, but never let
        // production reads silently fall back to the inventory's global sort.
        if let Err(cause) = index.initialize_resource_router() {
            index.routing_error = Some(cause.to_string());
            Arc::make_mut(&mut index.diagnostics).push(ScanDiagnostic {
                level: ScanDiagnosticLevel::Error, path: PathBuf::from("startup.xml"),
                message: format!("resource routing initialization: {cause}"),
            });
        }

        Ok(index)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn game_language(&self) -> GameLanguage {
        self.game_language
    }

    /// Cloning an index preserves its immutable inventory and routing tables.
    /// Re-scans and router replacements must invalidate worker snapshots,
    /// even when they point to the same directory and filenames.
    pub fn shares_routing_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.candidates, &other.candidates)
            && Arc::ptr_eq(&self.category_slots, &other.category_slots)
            && match (&self.routing, &other.routing) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => self.routing_error == other.routing_error,
                _ => false,
            }
    }

    pub fn shared_snapshot(&self, slot: &mut Option<Arc<Self>>) -> Arc<Self> {
        if slot.as_deref().is_some_and(|old| !self.shares_routing_with(old)) {
            *slot = None;
        }
        Arc::clone(slot.get_or_insert_with(|| Arc::new(self.clone())))
    }

    pub fn files(&self) -> &[DirectoryFile] {
        &self.files
    }

    pub fn archives(&self) -> &[ArchiveIndex] {
        &self.archives
    }

    pub fn diagnostics(&self) -> &[ScanDiagnostic] {
        &self.diagnostics
    }

    pub fn archive_name_seed(&self) -> Option<u32> {
        self.archive_name_seed
    }

    pub fn archive_name_seeds(&self) -> &[u32] {
        &self.archive_name_seeds
    }

    pub fn archive_payload_key(&self, path: impl AsRef<Path>) -> Option<u32> {
        self.archive_index(path)
            .and_then(|archive| archive.payload_key)
    }

    pub fn candidates(&self, name: impl AsRef<str>) -> &[ResourceCandidate] {
        self.candidates.group(&normalize_name(name.as_ref()))
    }

    pub fn archive_candidates(
        &self,
        name: impl AsRef<str>,
    ) -> impl Iterator<Item = &ResourceCandidate> {
        self.candidates.ids(&normalize_name(name.as_ref()))
            .iter()
            .map(|id| self.candidates.record(*id))
            .filter(|record| record.archive.is_some())
            .map(CandidateRecord::public)
    }

    pub fn archive_index(&self, path: impl AsRef<Path>) -> Option<&ArchiveIndex> {
        let requested = normalize_name(&path.as_ref().to_string_lossy());
        self.archives
            .iter()
            .find(|archive| normalize_name(&archive.path.to_string_lossy()) == requested)
    }

    pub fn find(&self, name: impl AsRef<str>) -> Option<&ResourceCandidate> {
        // Compatibility presence query cannot express diagnostics. Actual
        // reads/open/cache use resolve(), which propagates routing errors.
        self.resolve(name.as_ref()).ok().flatten()
    }

    pub fn resource_router(&self) -> Option<&ResourceRouter> { self.routing.as_deref() }

    /// Explicit hosts can install their actual dynamic registration state.
    pub fn set_resource_router(&mut self, router: ResourceRouter) -> RuntimeResult<()> {
        if router.slots.len() != 256 { return Err(RuntimeError::Host("resource router requires 256 slots".into())); }
        if router.slots.iter().filter_map(|s| s.archive.as_ref()).chain(router.patches.iter())
            .any(|mount| mount.archive >= self.archives.len()) {
            return Err(RuntimeError::Host("resource mount refers to an absent archive".into()));
        }
        self.routing = Some(Arc::new(router));
        self.routing_error = None;
        Ok(())
    }

    /// Existing API: bare names use the empty-prefix LooseFirst search;
    /// registered virtual names use LooseFirst; explicit host file paths use
    /// File. All three share the same patch-first routing core.
    pub fn resolve(&self, name: &str) -> RuntimeResult<Option<&ResourceCandidate>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let wide = encode_wide_name(name, &mut scratch)?;
        self.resolve_mode_candidate_utf16(wide, self.default_resource_mode(wide)?)
    }

    fn default_resource_mode(&self, wide: &[u16]) -> RuntimeResult<ResourceMode> {
        let (prefix, _) = crate::resource_router::split_name(wide);
        let mut virtual_name = prefix.is_empty() || crate::resource_router::list_prefix(prefix);
        if !virtual_name {
            if let Some(router) = &self.routing {
                for slot in &router.slots {
                    if crate::resource_router::prefix_equal(prefix, &slot.prefix)? {
                        virtual_name = true;
                        break;
                    }
                }
            }
        }
        Ok(if virtual_name { ResourceMode::LooseFirst } else { ResourceMode::File })
    }

    pub fn resolve_mode_candidate(&self, name: &str, mode: ResourceMode)
        -> RuntimeResult<Option<&ResourceCandidate>> {
        self.resolve_mode_candidate_utf16(encode_wide_name(name, &mut [0; MAX_PATH_UNITS])?, mode)
    }

    fn resolve_mode_candidate_utf16(&self, name: &[u16], mode: ResourceMode)
        -> RuntimeResult<Option<&ResourceCandidate>> {
        self.router_for_lookup()?.route_value_utf16(name, mode,
            |path| self.routed_file_candidate(path),
            |archive, internal| self.routed_archive_candidate(archive, internal))
    }

    /// Read candidates in router order. A rejected payload lets the search continue.
    pub fn read_mode_with<T>(
        &self, name: &str, mode: ResourceMode, read: impl FnMut(&ResourceCandidate) -> Option<T>,
    ) -> RuntimeResult<Option<T>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let name = encode_wide_name(name, &mut scratch)?;
        let read = std::cell::RefCell::new(read);
        self.router_for_lookup()?.route_value_utf16(name, mode,
            |path| Ok(self.routed_file_candidate(path)?.and_then(|candidate| read.borrow_mut()(candidate))),
            |archive, internal| Ok(self.routed_archive_candidate(archive, internal)?
                .and_then(|candidate| read.borrow_mut()(candidate))))
    }

    /// Try each routed candidate through its already opened handle. A
    /// callback can reject a candidate after inspecting its metadata or bytes.
    pub fn read_mode_with_open<T>(
        &self, name: &str, mode: ResourceMode,
        visit: impl FnMut(&ResourceCandidate, &fs::Metadata,
            &mut dyn FnMut(usize) -> RuntimeResult<Option<Vec<u8>>>) -> Option<T>,
    ) -> RuntimeResult<Option<T>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let name = encode_wide_name(name, &mut scratch)?;
        let visit = std::cell::RefCell::new(visit);
        self.route_open_resource(name, mode, |candidate, file, metadata| {
            Ok(self.visit_open_resource(candidate, file, metadata, |source, metadata, read| {
                visit.borrow_mut()(source, metadata, read)
            }))
        })
    }

    pub fn resolve_mode_utf16(&self, name: &[u16], mode: ResourceMode)
        -> RuntimeResult<Option<RoutedResource<&ResourceCandidate>>> {
        self.router_for_lookup()?.route_utf16(name, mode,
            |path| self.routed_file_candidate(path),
            |archive, internal| self.routed_archive_candidate(archive, internal))
    }

    fn router_for_lookup(&self) -> RuntimeResult<&ResourceRouter> {
        if let Some(cause) = &self.routing_error { return Err(RuntimeError::Host(cause.clone())); }
        self.routing.as_deref().ok_or_else(|| RuntimeError::Host("resource routing has not been initialized".into()))
    }

    pub fn read_mode(&self, name: &str, mode: ResourceMode) -> RuntimeResult<Option<Vec<u8>>> {
        self.read_mode_utf16(encode_wide_name(name, &mut [0; MAX_PATH_UNITS])?, mode)
    }

    pub fn read_mode_utf16(&self, name: &[u16], mode: ResourceMode) -> RuntimeResult<Option<Vec<u8>>> {
        self.with_routed_resource(name, mode, |candidate, file, metadata| {
            self.read_routed_bounded(candidate, file, metadata.len(), MAX_RESOURCE_BYTES)?
                .ok_or_else(resource_size_error)
        })
    }

    /// Observe and read the selected source through the same open file. A
    /// rejected observation leaves the selected source unread. The inner
    /// result carries read failures independently of routing failures.
    pub fn read_mode_bounded_observed<T>(
        &self, name: &str, mode: ResourceMode, max_bytes: usize,
        observe: impl Fn(&ResourceCandidate, &fs::Metadata) -> Option<T>,
    ) -> RuntimeResult<Option<(T, RuntimeResult<Option<Vec<u8>>>)>> {
        self.with_open_resource(name, mode, |candidate, metadata, read| {
            observe(candidate, metadata).map(|observation| (observation, read(max_bytes)))
        }).map(Option::flatten)
    }

    /// Read the selected source under a caller-supplied byte ceiling. A
    /// selected source that exceeds the ceiling does not trigger fallback.
    pub fn read_mode_bounded(&self, name: &str, mode: ResourceMode, max_bytes: usize)
        -> RuntimeResult<Option<RuntimeResult<Option<Vec<u8>>>>> {
        self.with_open_resource(name, mode, |_, _, read| read(max_bytes))
    }

    /// Route once and lend the selected candidate and its metadata. The
    /// callback may read the already opened resource once with a byte limit,
    /// or return its own cached result without reading the payload.
    pub fn with_open_resource<T>(
        &self, name: &str, mode: ResourceMode,
        visit: impl Fn(&ResourceCandidate, &fs::Metadata,
            &mut dyn FnMut(usize) -> RuntimeResult<Option<Vec<u8>>>) -> T,
    ) -> RuntimeResult<Option<T>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let name = encode_wide_name(name, &mut scratch)?;
        self.with_routed_resource(name, mode, |candidate, file, metadata| {
            Ok(self.visit_open_resource(candidate, file, metadata, &visit))
        })
    }

    fn visit_open_resource<T>(
        &self, candidate: &CandidateRecord, file: &mut File, metadata: &fs::Metadata,
        visit: impl FnOnce(&ResourceCandidate, &fs::Metadata,
            &mut dyn FnMut(usize) -> RuntimeResult<Option<Vec<u8>>>) -> T,
    ) -> T {
        let mut unread = Some(file);
        let mut read = |max_bytes: usize| {
            let file = unread.take().ok_or_else(|| RuntimeError::Host("routed resource was already read".into()))?;
            let limit = (max_bytes as u64).min(MAX_RESOURCE_BYTES);
            self.read_routed_bounded(candidate, file, metadata.len(), limit)
        };
        visit(candidate.public(), metadata, &mut read)
    }

    fn read_routed_bounded(
        &self, candidate: &CandidateRecord, file: &mut File, length: u64, limit: u64,
    ) -> RuntimeResult<Option<Vec<u8>>> {
        match candidate.archive {
            None => read_loose_bounded(file, length, &candidate.path, limit),
            Some(range) if range.size <= limit && candidate.size <= limit => self.read_open_archive_range(
                file, length, &candidate.path, range.offset, range.size, range.payload_key,
            ).map(Some),
            Some(_) => Ok(None),
        }
    }

    /// Read only a routed asset's indexed prefix. Encrypted entries fetch at
    /// most one partial block beyond the prefix, including a clear KIF tail.
    pub fn read_mode_prefix(
        &self, name: &str, mode: ResourceMode, prefix_bytes: usize, max_bytes: u64,
    ) -> RuntimeResult<Option<Vec<u8>>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let name = encode_wide_name(name, &mut scratch)?;
        self.with_routed_resource(name, mode, |candidate, file, metadata| {
            let file_length = metadata.len();
            let archive = candidate.archive.map(|range| (range.offset, range.size, range.payload_key));
            let (offset, length, key) = media_range(candidate.size, archive, max_bytes)?;
            if offset.checked_add(length).is_none_or(|end| end > file_length) {
                return Err(RuntimeError::Archive("media entry points outside its current file".into()));
            }
            let prefix = length.min(prefix_bytes as u64);
            if prefix > MAX_RESOURCE_BYTES { return Err(resource_size_error()); }
            let block = MEDIA_BLOCK_BYTES as u64;
            let length = if key.is_some() { prefix.div_ceil(block).saturating_mul(block).min(length) } else { prefix };
            let mut bytes = self.read_open_archive_range(file, file_length, &candidate.path, offset, length, key)?;
            bytes.truncate(prefix as usize);
            Ok(bytes)
        })
    }

    fn with_routed_resource<T>(
        &self, name: &[u16], mode: ResourceMode,
        read: impl Fn(&CandidateRecord, &mut File, &fs::Metadata) -> RuntimeResult<T>,
    ) -> RuntimeResult<Option<T>> {
        self.route_open_resource(name, mode, |candidate, file, metadata| {
            read(candidate, file, metadata).map(Some)
        })
    }

    fn route_open_resource<T>(
        &self, name: &[u16], mode: ResourceMode,
        read: impl Fn(&CandidateRecord, &mut File, &fs::Metadata) -> RuntimeResult<Option<T>>,
    ) -> RuntimeResult<Option<T>> {
        self.router_for_lookup()?.route_value_utf16(name, mode,
            |path| {
                let Some(candidate) = self.indexed_file_candidate(path)? else { return Ok(None); };
                let Some((mut file, metadata)) = probe_file(&candidate.path)? else { return Ok(None); };
                read(candidate, &mut file, &metadata)
            },
            |archive, name| {
                let Some(candidate) = self.indexed_archive_candidate(archive, name)? else { return Ok(None); };
                self.with_routed_archive(&candidate.path, |handle| {
                    read(candidate, &mut handle.file, &handle.metadata)
                }).map(Option::flatten)
            })
    }

    fn open_routed_resource<'a>(
        &'a self, name: &[u16], mode: ResourceMode,
    ) -> RuntimeResult<Option<(&'a CandidateRecord, File, u64)>> {
        let open = |candidate: Option<&'a CandidateRecord>|
            -> RuntimeResult<Option<(&'a CandidateRecord, File, u64)>> {
            let Some(candidate) = candidate else { return Ok(None); };
            Ok(probe_file(&candidate.path)?
                .map(|(file, metadata)| (candidate, file, metadata.len())))
        };
        self.router_for_lookup()?.route_value_utf16(name, mode,
            |path| open(self.indexed_file_candidate(path)?),
            |archive, name| open(self.indexed_archive_candidate(archive, name)?))
    }

    /// A literal file opened by an engine file object, independently of the
    /// resource service. In particular this does not apply patch archives or
    /// category completion. Access remains inside the portable game's root.
    pub fn resolve_plain_file(&self, name: &str) -> RuntimeResult<Option<&ResourceCandidate>> {
        let mut scratch = [0; MAX_PATH_UNITS];
        let wide = encode_wide_name(name, &mut scratch).map_err(|_| RuntimeError::InvalidResourceName(
            "plain file name exceeds 259 UTF-16 units".into()))?;
        self.routed_file_candidate(wide)
    }

    fn routed_file_candidate(&self, name: &[u16]) -> RuntimeResult<Option<&ResourceCandidate>> {
        let Some(candidate) = self.indexed_file_candidate(name)? else { return Ok(None); };
        Ok(probe_file(&candidate.path)?.map(|_| candidate.public()))
    }

    fn indexed_file_candidate(&self, name: &[u16]) -> RuntimeResult<Option<&CandidateRecord>> {
        let mut scratch = [0; 3 * MAX_PATH_UNITS];
        let mut len = 0;
        for character in char::decode_utf16(name.iter().copied()) {
            let character = character.map_err(|_| RuntimeError::InvalidResourceName("invalid UTF-16 file name".into()))?;
            let character = if character == '\\' { '/' } else { character };
            len += character.encode_utf8(&mut scratch[len..]).len();
        }
        let relative = Path::new(std::str::from_utf8(&scratch[..len]).expect("encoded UTF-8"));
        // The portable host keeps original game access inside its read-only
        // root. Do not turn a leading backslash into a relative path.
        if relative.is_absolute() || relative.components().any(|part| matches!(part,
            std::path::Component::ParentDir | std::path::Component::Prefix(_) | std::path::Component::RootDir)) {
            return Ok(None);
        }
        let lookup = self.file_lookup.get_or_init(|| {
            self.candidates.aliases.iter().filter_map(|(key, group)| {
                group.ids.iter().copied().find(|id| {
                    let record = self.candidates.record(*id);
                    record.archive.is_none() && normalize_name(&record.name) == *key
                }).map(|id| (key.clone(), id))
            }).collect()
        });
        let candidate_at = |key: &str| lookup.get(key).map(|&id| self.candidates.record(id));
        let candidate = if self.routing_base.as_os_str().is_empty() || relative.starts_with(&self.routing_base) {
            scratch[..len].make_ascii_lowercase();
            let key = std::str::from_utf8(&scratch[..len]).expect("encoded UTF-8");
            candidate_at(key.trim_start_matches("./").trim_start_matches('/'))
        } else {
            candidate_at(&normalize_name(&self.routing_base.join(relative).to_string_lossy()))
        };
        Ok(candidate)
    }

    fn routed_archive_candidate(&self, index: usize, name: &[u16]) -> RuntimeResult<Option<&ResourceCandidate>> {
        let Some(candidate) = self.indexed_archive_candidate(index, name)? else { return Ok(None); };
        self.with_routed_archive(&candidate.path, |_| Ok(candidate.public()))
    }

    fn indexed_archive_candidate(&self, index: usize, name: &[u16]) -> RuntimeResult<Option<&CandidateRecord>> {
        let archive = self.archives.get(index).ok_or_else(|| RuntimeError::Host("resource mount index is outside archive inventory".into()))?;
        if !archive.is_readable() { return Ok(None); }
        let lookups = self.directory_lookups.get_or_init(|| {
            (0..self.archives.len()).map(|_| OnceLock::new()).collect()
        });
        let lookup = lookups[index].get_or_init(|| self.archive_lookup(archive));
        let mut scratch = [0; MAX_ARCHIVE_KEY_BYTES];
        let Some(entry) = lookup.get(wide_query_key(name, &mut scratch)?) else { return Ok(None); };
        let id = entry.ok_or_else(|| RuntimeError::Archive("archive directory has no matching indexed payload".into()))?;
        let record = self.candidates.record(id);
        if record.size == 0 && self.routing.as_ref().is_some_and(|router|
            router.ignores_empty_archive_entry(index, &record.name))
        {
            return Ok(None);
        }
        Ok(Some(record))
    }

    fn archive_lookup(&self, archive: &ArchiveIndex) -> ArchiveDirectoryLookup {
        let mut lookup = BTreeMap::new();
        let path = self.root.join(&archive.path);
        for entry in &archive.entries {
            lookup.entry(directory_key(&entry.raw_name)).or_insert_with(|| {
                self.candidates.ids(&normalize_name(&entry.name)).iter().copied().find(|id| {
                    let record = self.candidates.record(*id);
                    *record.path == path && record.archive.is_some_and(|range|
                        range.offset == entry.offset && range.size == entry.size)
                })
            });
        }
        lookup
    }

    fn prepare_archive_lookups(&self) {
        let lookups = self.directory_lookups.get_or_init(|| {
            (0..self.archives.len()).map(|_| OnceLock::new()).collect()
        });
        let build = |start: usize, stride: usize| {
            for (slot, archive) in lookups.iter().zip(self.archives.iter()).skip(start).step_by(stride) {
                if archive.is_readable() { slot.get_or_init(|| self.archive_lookup(archive)); }
            }
        };
        let parallel = self.archives.len() > 1 && std::thread::available_parallelism().is_ok_and(|count| count.get() > 1);
        if parallel {
            std::thread::scope(|scope| {
                let worker = std::thread::Builder::new().name("cs2-archive-lookup".into())
                    .spawn_scoped(scope, || build(1, 2));
                if worker.is_ok() { build(0, 2); } else { build(0, 1); }
            });
        } else {
            build(0, 1);
        }
    }

    pub fn initialize_resource_router(&mut self) -> RuntimeResult<()> {
        Arc::make_mut(&mut self.diagnostics).retain(|diagnostic| !diagnostic.message.starts_with(
            crate::resource_router::ARCHIVE_LIST_WARNING_PREFIX));
        self.routing_startup = None;
        self.routing_document = Arc::default();
        self.startup_files = Arc::default();
        self.category_slots = Arc::default();
        let mut startup = None;
        for prefix in CONFIG_BOOTSTRAP_PREFIXES {
            if let Some(candidate) = self.candidates(format!("{prefix}startup.xml")).first() {
                startup = Some(candidate.clone());
                break;
            }
        }
        let base = if let Some(candidate) = startup {
            let version = ResourceStamp::observe(&candidate);
            let bytes = self.read_candidate(&candidate)?;
            let config = Arc::new(ConfigXml::parse_runtime(&bytes)
                .map_err(|cause| RuntimeError::Host(format!("startup runtime XML: {cause}")))?);
            if let Some(version) = version
                && ResourceStamp::observe(&candidate).as_ref() == Some(&version)
            {
                let mut cache = self.startup_files.lock().unwrap_or_else(|poison| poison.into_inner());
                cache.push(StartupFile { version, document: Arc::clone(&config) });
            }
            self.routing_document.get_or_init(|| Ok(config));
            self.routing_startup = Some(Arc::new(bytes));
            let parent = match &candidate.location {
                ResourceLocation::File { path } => {
                    let parent = path.parent().unwrap_or(&self.root);
                    if parent.file_name().is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("config")) {
                        parent.parent().unwrap_or(&self.root)
                    } else { parent }
                },
                ResourceLocation::Archive { path, .. } => path.parent().unwrap_or(&self.root),
            };
            parent.strip_prefix(&self.root).unwrap_or(Path::new("")).to_path_buf()
        } else { PathBuf::new() };
        let config = self.routing_document.get().and_then(|document| document.as_ref().ok()).map(Arc::as_ref);
        let mut diagnostics = Vec::new();
        let router = ResourceRouter::from_index(self, config, &base, &mut diagnostics);
        Arc::make_mut(&mut self.diagnostics).extend(diagnostics);
        let router = router?;
        self.routing_base = base;
        self.set_resource_router(router)
    }

    pub fn startup_configuration(&self) -> RuntimeResult<Option<ConfigXml>> {
        Ok(self.startup_configuration_ref()?.cloned())
    }

    /// Discover a specific startup file through ordinary resource routing.
    /// Discovery callers may fall back to a different path for each field.
    /// Reuse the parsed document only for the same current physical source.
    pub fn discover_startup_file(&self, name: &str) -> Option<Arc<ConfigXml>> {
        if !CONFIG_BOOTSTRAP_PREFIXES.iter().any(|prefix| name.strip_prefix(prefix) == Some("startup.xml")) {
            return None;
        }
        let mut scratch = [0; MAX_PATH_UNITS];
        let wide = encode_wide_name(name, &mut scratch).ok()?;
        let mode = self.default_resource_mode(wide).ok()?;
        let visited = self.with_routed_resource(wide, mode, |candidate, file, metadata| {
            let version = ResourceStamp::observe_metadata(candidate.public(), metadata);
            {
                let cache = self.startup_files.lock().unwrap_or_else(|poison| poison.into_inner());
                if let Some(entry) = cache.iter().find(|entry| Some(&entry.version) == version.as_ref()) {
                    return Ok(Some(Arc::clone(&entry.document)));
                }
            }
            let Some(bytes) = self.read_routed_bounded(candidate, file, metadata.len(), MAX_RESOURCE_BYTES)? else {
                return Ok(None);
            };
            let Ok(parsed) = ConfigXml::parse_runtime(&bytes) else { return Ok(None) };
            let document = Arc::new(parsed);
            if let Some(version) = version
                && ResourceStamp::observe(candidate.public()).as_ref() == Some(&version)
            {
                let mut cache = self.startup_files.lock().unwrap_or_else(|poison| poison.into_inner());
                if let Some(entry) = cache.iter().find(|entry| entry.version == version) {
                    return Ok(Some(Arc::clone(&entry.document)));
                }
                if cache.len() == CONFIG_BOOTSTRAP_PREFIXES.len() { cache.remove(0); }
                cache.push(StartupFile { version, document: Arc::clone(&document) });
            }
            Ok(Some(document))
        });
        visited.ok().flatten().flatten()
    }

    /// The declaration in the same startup XML selected for resource routing.
    pub fn startup_declared_encoding(&self) -> Option<&[u8]> {
        ConfigXml::runtime_declared_encoding(self.routing_startup.as_deref()?).ok()
    }

    /// Borrow the parsed startup snapshot already used for category routing.
    pub fn startup_configuration_ref(&self) -> RuntimeResult<Option<&ConfigXml>> {
        if let Some(cause) = &self.routing_error { return Err(RuntimeError::Host(cause.clone())); }
        let Some(bytes) = self.routing_startup.as_deref() else { return Ok(None); };
        // Deserialize preserves the startup bytes. Its first lookup rebuilds
        // the same parsed snapshot that fresh indexes seed during routing.
        match self.routing_document.get_or_init(|| {
            ConfigXml::parse_runtime(bytes).map(Arc::new).map_err(|cause| format!("startup runtime XML: {cause}"))
        }) {
            Ok(config) => Ok(Some(config)),
            Err(cause) => Err(RuntimeError::Host(cause.clone())),
        }
    }

    /// Load a named configuration through its declared category, with file
    /// paths for legacy games that have no config category.
    pub fn read_optional_configuration(
        &self,
        name: &str,
    ) -> RuntimeResult<Option<cs2_formats::ConfigXml>> {
        if name.eq_ignore_ascii_case("startup.xml") {
            return self.startup_configuration();
        }
        let (names, mode) = match self.optional_category_names(b"config", name)? {
            Some(names) => (names, ResourceMode::LooseFirst),
            None => (
                CONFIG_BOOTSTRAP_PREFIXES
                    .iter()
                    .map(|prefix| format!("{prefix}{name}"))
                    .collect(),
                ResourceMode::File,
            ),
        };
        for name in names {
            if let Some(bytes) = self.read_mode(&name, mode)? {
                return cs2_formats::ConfigXml::parse_runtime(&bytes)
                    .map(Some)
                    .map_err(|cause| RuntimeError::Host(format!("configuration {name:?}: {cause}")));
            }
        }
        Ok(None)
    }

    /// Resolve one virtual name. The router applies the corresponding slot's
    /// loose/archive order; returning separate loose names would reorder it.
    pub fn category_names(&self, category: &[u8], source: &str) -> RuntimeResult<Vec<String>> {
        self.optional_category_names(category, source)?.ok_or_else(|| {
            RuntimeError::InvalidResourceName(format!(
                "resource category is absent: {}", String::from_utf8_lossy(category)
            ))
        })
    }

    pub fn optional_category_names(&self, category: &[u8], source: &str)
        -> RuntimeResult<Option<Vec<String>>> {
        let source = source.split('\0').next().unwrap_or_default().to_owned();
        if crate::resource_router::has_category_directory(&source)? {
            return Ok(Some(vec![source]));
        }
        if let Some(config) = self.startup_configuration_ref()? {
            let categories = self.category_slots.get_or_init(|| CategorySlots::from_config(config));
            if let Some(slot) = categories.get(category)? {
                return crate::resource_router::complete_category(config, slot, &source)
                    .map(|name| Some(vec![name]));
            }
        }
        Ok(None)
    }

    pub fn read_category(&self, category: &[u8], name: &str) -> RuntimeResult<Vec<u8>> {
        let names = self.category_names(category, name)?;
        for candidate in &names {
            if let Some(bytes) = self.read_mode(candidate, ResourceMode::LooseFirst)? {
                return Ok(bytes);
            }
        }
        Err(RuntimeError::ResourceNotFound(names.join(" | ")))
    }

    pub fn category_slot_name(&self, slot: u32, source: &str) -> RuntimeResult<String> {
        if slot >= 128 { return Err(RuntimeError::InvalidResourceName("INT category slot is outside 0..127".into())); }
        let source = source.split('\0').next().unwrap_or_default();
        if crate::resource_router::has_category_directory(source)? { return Ok(source.to_owned()); }
        if let Some(config) = self.startup_configuration_ref()? {
            return crate::resource_router::complete_category(config, slot, source);
        }
        Err(RuntimeError::ResourceNotFound("startup.xml".into()))
    }

    pub fn open_candidate(&self, candidate: &ResourceCandidate) -> RuntimeResult<ResourceReader> {
        match &candidate.location {
            ResourceLocation::File { path } => {
                self.ensure_indexed_candidate(candidate)?;
                if candidate.size > MAX_RESOURCE_BYTES {
                    return Err(resource_size_error());
                }
                File::open(path).map(ResourceReader::File).map_err(|source| RuntimeError::Io {
                    path: path.clone(), source,
                })
            }
            ResourceLocation::Archive { .. } => self.read_candidate(candidate)
                .map(|bytes| ResourceReader::Archive(Cursor::new(bytes))),
        }
    }

    pub fn read_candidate(&self, candidate: &ResourceCandidate) -> RuntimeResult<Vec<u8>> {
        self.read_candidate_bounded(candidate, MAX_RESOURCE_BYTES as usize)?
            .ok_or_else(resource_size_error)
    }

    /// Returns `None` for payloads too large to admit, before allocating their buffer.
    pub fn read_candidate_bounded(
        &self, candidate: &ResourceCandidate, max_bytes: usize,
    ) -> RuntimeResult<Option<Vec<u8>>> {
        self.ensure_indexed_candidate(candidate)?;
        let limit = (max_bytes as u64).min(MAX_RESOURCE_BYTES);
        match &candidate.location {
            ResourceLocation::File { path } => {
                let io = |source| RuntimeError::Io { path: path.clone(), source };
                let mut file = File::open(path).map_err(io)?;
                let size = file.metadata().map_err(io)?.len();
                read_loose_bounded(&mut file, size, path, limit)
            }
            ResourceLocation::Archive { path, offset, size, payload_key, .. } => {
                if *size > limit || candidate.size > limit { return Ok(None); }
                self.read_indexed_archive_range(path, *offset, *size, *payload_key).map(Some)
            }
        }
    }

    fn with_archive_file<T>(
        &self, path: &Path, use_file: impl FnOnce(&mut ArchiveHandle) -> RuntimeResult<T>,
    ) -> RuntimeResult<T> {
        let mut handle = self.open_archive_file(path)?;
        let value = use_file(&mut handle)?;
        #[cfg(unix)]
        if handle.metadata.is_file() {
            let mut handles = self.archive_handles.lock().unwrap_or_else(|poison| poison.into_inner());
            if !handles.iter().any(|idle| idle.path == handle.path) {
                if handles.len() == MAX_IDLE_ARCHIVES { handles.remove(0); }
                handles.push(handle);
            }
        }
        Ok(value)
    }

    fn open_archive_file(&self, path: &Path) -> RuntimeResult<ArchiveHandle> {
        let io = |source| RuntimeError::Io { path: path.to_path_buf(), source };
        #[cfg(unix)]
        let cached = {
            let mut handles = self.archive_handles.lock().unwrap_or_else(|poison| poison.into_inner());
            handles.iter().position(|handle| handle.path == path).map(|slot| handles.remove(slot))
        };
        #[cfg(unix)]
        if let Some(handle) = cached {
            let current = fs::metadata(path).map_err(io)?;
            if same_archive_version(&current, &handle.metadata) { return Ok(handle); }
        }
        // Windows only exposes reliable filesystem identity on the file handle.
        // Read from that observed handle to see replacements preserving size and time.
        let file = File::open(path).map_err(io)?;
        let metadata = file.metadata().map_err(io)?;
        Ok(ArchiveHandle {
            #[cfg(unix)]
            path: path.to_path_buf(),
            file,
            metadata,
        })
    }

    fn with_routed_archive<T>(
        &self, path: &Path, use_file: impl FnOnce(&mut ArchiveHandle) -> RuntimeResult<T>,
    ) -> RuntimeResult<Option<T>> {
        match self.with_archive_file(path, |handle| Ok(handle.metadata.is_file().then(|| use_file(handle)))) {
            Ok(value) => value.transpose(),
            Err(RuntimeError::Io { source, .. }) if is_absent(&source) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_indexed_archive_range(&self, path: &Path, offset: u64, size: u64, key: Option<u32>)
        -> RuntimeResult<Vec<u8>> {
        self.with_archive_file(path, |handle| {
            self.read_open_archive_range(&mut handle.file, handle.metadata.len(), path, offset, size, key)
        })
    }

    fn read_open_archive_range(&self, file: &mut File, file_length: u64, path: &Path, offset: u64, size: u64, key: Option<u32>)
        -> RuntimeResult<Vec<u8>> {
        let mut bytes = read_file_range(file, file_length, path, offset, size)?;
        if let Some(key) = key {
            let cipher = self.payload_cipher(key)?;
            decrypt_kif_payload(&mut bytes, &cipher);
        }
        Ok(bytes)
    }

    fn payload_cipher(&self, key: u32) -> RuntimeResult<Arc<BlowfishLE>> {
        let ciphers = self.payload_ciphers.read().unwrap_or_else(|poison| poison.into_inner());
        if let Some(cipher) = ciphers.get(&key) {
            return Ok(Arc::clone(cipher));
        }
        drop(ciphers);
        let mut ciphers = self.payload_ciphers.write().unwrap_or_else(|poison| poison.into_inner());
        if let Some(cipher) = ciphers.get(&key) {
            return Ok(Arc::clone(cipher));
        }
        let cipher = Arc::new(BlowfishLE::new_from_slice(&key.to_le_bytes())
            .map_err(|_| RuntimeError::Archive("invalid KIF payload key".to_string()))?);
        ciphers.insert(key, Arc::clone(&cipher));
        Ok(cipher)
    }

    fn ensure_indexed_candidate(&self, candidate: &ResourceCandidate) -> RuntimeResult<()> {
        let same_source = |record: &CandidateRecord| record.same_source(candidate);
        // Candidate.name retains the original archive entry or loose path even
        // when it was found through a virtual alias. Avoid a full archive scan
        // for each image/audio packet lookup.
        if self.candidates.ids(&normalize_name(&candidate.name)).iter()
            .any(|id| same_source(self.candidates.record(*id))) {
            return Ok(());
        }
        let indexed = self.candidates.records.iter().any(same_source);
        if indexed {
            return Ok(());
        }
        Err(RuntimeError::InvalidResourceName(candidate.name.clone()))
    }

    pub fn read_candidates(
        &self,
        name: impl AsRef<str>,
    ) -> Vec<(ResourceCandidate, RuntimeResult<Vec<u8>>)> {
        self.candidates(name)
            .iter()
            .cloned()
            .map(|candidate| {
                let result = self.read_candidate(&candidate);
                (candidate, result)
            })
            .collect()
    }

    pub fn read_all_archive_candidates(
        &self,
        name: impl AsRef<str>,
    ) -> Vec<(ResourceCandidate, RuntimeResult<Vec<u8>>)> {
        self.archive_candidates(name)
            .cloned()
            .map(|candidate| {
                let result = self.read_candidate(&candidate);
                (candidate, result)
            })
            .collect()
    }

    pub fn read_all_candidates(
        &self,
        name: impl AsRef<str>,
    ) -> Vec<(ResourceCandidate, RuntimeResult<Vec<u8>>)> {
        self.candidates(name)
            .iter()
            .cloned()
            .map(|candidate| {
                let result = self.read_candidate(&candidate);
                (candidate, result)
            })
            .collect()
    }

    pub fn open(&self, name: impl AsRef<str>) -> RuntimeResult<ResourceReader> {
        let name = name.as_ref();
        let mut scratch = [0; MAX_PATH_UNITS];
        let wide = encode_wide_name(name, &mut scratch)?;
        let (candidate, mut file, length) = self.open_routed_resource(wide, self.default_resource_mode(wide)?)?
            .ok_or_else(|| RuntimeError::ResourceNotFound(name.to_string()))?;
        if candidate.size > MAX_RESOURCE_BYTES { return Err(resource_size_error()); }
        match candidate.archive {
            None => Ok(ResourceReader::File(file)),
            Some(range) => {
                if range.size > MAX_RESOURCE_BYTES { return Err(resource_size_error()); }
                let bytes = self.read_open_archive_range(&mut file, length, &candidate.path, range.offset, range.size, range.payload_key)?;
                Ok(ResourceReader::Archive(Cursor::new(bytes)))
            }
        }
    }

    pub fn read(&self, name: impl AsRef<str>) -> RuntimeResult<Vec<u8>> {
        let name = name.as_ref();
        let mut scratch = [0; MAX_PATH_UNITS];
        let wide = encode_wide_name(name, &mut scratch)?;
        self.read_mode_utf16(wide, self.default_resource_mode(wide)?)?
            .ok_or_else(|| RuntimeError::ResourceNotFound(name.to_owned()))
    }

    /// Reads an entry from an encrypted KIF archive using the seed supplied by
    /// the runtime fingerprint/native configuration layer.
    ///
    /// The seed is data passed into the simulator. It is never obtained by
    /// launching or loading the original game executable.
    pub fn read_archive_with_name_seed(
        &self,
        archive_name: impl AsRef<str>,
        entry_name: impl AsRef<[u8]>,
        name_seed: u32,
    ) -> RuntimeResult<Vec<u8>> {
        let requested = normalize_name(&archive_name.as_ref().to_string());
        let archive = self
            .archives
            .iter()
            .find(|archive| normalize_name(&archive.path.to_string_lossy()) == requested)
            .ok_or_else(|| RuntimeError::ResourceNotFound(archive_name.as_ref().to_string()))?;
        let path = self.root.join(&archive.path);
        let mut file = File::open(&path).map_err(|source| RuntimeError::Io {
            path: path.clone(),
            source,
        })?;
        let archive_length = file
            .metadata()
            .map_err(|source| RuntimeError::Io {
                path: path.clone(),
                source,
            })?
            .len();
        let mut header = [0; KIF_HEADER_SIZE as usize];
        file.read_exact(&mut header).map_err(|source| RuntimeError::Io { path: path.clone(), source })?;
        let directory = read_archive_directory(&mut file, &path, archive_length, header)?;
        let parsed = match directory.entries {
            KifEntries::Plain(parsed) => parsed,
            KifEntries::Encrypted(directory) => directory.prepare(archive_length)
                .map_err(|error| RuntimeError::Archive(error.to_string()))?.decode(name_seed),
        };
        let entry = parsed.find(entry_name.as_ref()).ok_or_else(|| {
            RuntimeError::ResourceNotFound(String::from_utf8_lossy(entry_name.as_ref()).to_string())
        })?;
        self.read_open_archive_range(&mut file, archive_length, &path, entry.offset, entry.size, parsed.payload_key())
    }

    /// Read one entry from a specific indexed archive using the seed selected
    /// for that archive during directory scanning.
    pub fn read_archive_entry(
        &self,
        archive_name: impl AsRef<Path>,
        entry_name: impl AsRef<[u8]>,
    ) -> RuntimeResult<Vec<u8>> {
        let archive_name = archive_name.as_ref();
        let requested = normalize_name(&archive_name.to_string_lossy());
        let archive = self
            .archives
            .iter()
            .position(|archive| normalize_name(&archive.path.to_string_lossy()) == requested)
            .ok_or_else(|| {
                RuntimeError::ResourceNotFound(archive_name.to_string_lossy().to_string())
            })?;
        let entry = self.archives[archive]
            .entries
            .iter()
            .position(|entry| names_equal(&entry.raw_name, entry_name.as_ref()))
            .ok_or_else(|| {
                RuntimeError::ResourceNotFound(
                    String::from_utf8_lossy(entry_name.as_ref()).to_string(),
                )
            })?;
        self.read_archive_entry_at(archive, entry)
    }

    pub fn read_archive_entry_by_index(
        &self,
        archive: &ArchiveIndex,
        entry: &ArchiveResourceEntry,
    ) -> RuntimeResult<Vec<u8>> {
        let archive_index = self
            .archives
            .iter()
            .position(|candidate| candidate.path == archive.path)
            .ok_or_else(|| RuntimeError::ResourceNotFound(archive.path.display().to_string()))?;
        let entry_index = self.archives[archive_index]
            .entries
            .iter()
            .position(|candidate| candidate == entry)
            .ok_or_else(|| RuntimeError::ResourceNotFound(entry.name.clone()))?;
        self.read_archive_entry_at(archive_index, entry_index)
    }

    pub fn read_archive_candidates_by_index(
        &self,
        archive_index: usize,
    ) -> Vec<(ArchiveResourceEntry, RuntimeResult<Vec<u8>>)> {
        let Some(archive) = self.archives.get(archive_index) else {
            return Vec::new();
        };
        archive
            .entries
            .iter()
            .cloned()
            .enumerate()
            .map(|(entry_index, entry)| {
                let result = self.read_archive_entry_at(archive_index, entry_index);
                (entry, result)
            })
            .collect()
    }

    /// Read an entry by its indexes in the scan result. The archive directory
    /// has already been decrypted and range-checked, so this avoids reparsing
    /// a large KIF table for every script during a workspace audit.
    pub fn read_archive_entry_at(
        &self,
        archive_index: usize,
        entry_index: usize,
    ) -> RuntimeResult<Vec<u8>> {
        let archive = self
            .archives
            .get(archive_index)
            .ok_or_else(|| RuntimeError::Archive("archive index is out of range".to_string()))?;
        let entry = archive.entries.get(entry_index).ok_or_else(|| {
            RuntimeError::Archive("archive entry index is out of range".to_string())
        })?;
        let path = self.root.join(&archive.path);
        self.read_indexed_archive_range(&path, entry.offset, entry.size, archive.payload_key)
    }

    pub fn config_candidates(&self) -> Vec<ConfigCandidate> {
        let mut result = Vec::new();
        for requested_name in [
            "startup.xml",
            "config/startup.xml",
            "soundconf.xml",
            "config/soundconf.xml",
            "adv.xml",
            "gamedef.xml",
            "config/gamedef.xml",
            "language_cn.txt",
            "language_en.txt",
            "config/gamelangtbl_cn.txt",
            "config/gamelangtbl_en.txt",
            "boot.dfn",
        ] {
            let kind = config_kind(config_match(requested_name));
            for resource in self.candidates(requested_name) {
                result.push(ConfigCandidate {
                    kind: kind.clone(),
                    requested_name: requested_name.to_string(),
                    resource: resource.clone(),
                });
            }
        }
        result
    }

}

impl Read for ResourceReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::File(file) => file.read(buffer),
            Self::Archive(reader) => reader.read(buffer),
        }
    }
}

impl Seek for ResourceReader {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::File(file) => file.seek(position),
            Self::Archive(reader) => reader.seek(position),
        }
    }
}

impl Read for BoundedReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.position >= self.length || buffer.is_empty() {
            return Ok(0);
        }
        let remaining = self.length - self.position;
        let count = buffer
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let read = read_file_at(&mut self.file, self.start + self.position, &mut buffer[..count])?;
        if read == 0 && remaining != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof, "indexed resource was truncated",
            ));
        }
        self.position += read as u64;
        Ok(read)
    }
}

impl Read for MediaResourceReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        let Some(encrypted) = &mut self.encrypted else {
            return self.source.read(output);
        };
        if output.is_empty() || encrypted.position == self.source.length {
            return Ok(0);
        }
        if !encrypted.buffered.contains(&encrypted.position) {
            let start = encrypted.position / MEDIA_BLOCK_BYTES as u64 * MEDIA_BLOCK_BYTES as u64;
            if self.source.position != start {
                self.source.seek(SeekFrom::Start(start))?;
            }
            let count = (self.source.length - start).min(MEDIA_BUFFER_BYTES as u64) as usize;
            encrypted.buffered = 0..0;
            encrypted.buffer.resize(count, 0);
            self.source.read_exact(&mut encrypted.buffer)?;
            decrypt_kif_blocks(&mut encrypted.buffer, &encrypted.cipher);
            encrypted.buffered = start..start + count as u64;
        }
        let offset = (encrypted.position - encrypted.buffered.start) as usize;
        let count = (encrypted.buffer.len() - offset).min(output.len());
        output[..count].copy_from_slice(&encrypted.buffer[offset..offset + count]);
        encrypted.position += count as u64;
        Ok(count)
    }
}

impl Seek for MediaResourceReader {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let Some(encrypted) = &mut self.encrypted else {
            return self.source.seek(position);
        };
        encrypted.position = bounded_seek_position(self.source.length, encrypted.position, position)?;
        Ok(encrypted.position)
    }
}

impl Seek for BoundedReader {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let next = bounded_seek_position(self.length, self.position, position)?;
        self.position = next;
        Ok(next)
    }
}

fn bounded_seek_position(length: u64, current: u64, position: SeekFrom) -> std::io::Result<u64> {
    let next = match position {
        SeekFrom::Start(offset) => Some(offset),
        SeekFrom::Current(offset) => current.checked_add_signed(offset),
        SeekFrom::End(offset) => length.checked_add_signed(offset),
    };
    next.filter(|&next| next <= length).ok_or_else(|| std::io::Error::new(
        std::io::ErrorKind::InvalidInput, "resource seek outside bounded archive entry",
    ))
}

fn media_range(
    size: u64, archive: Option<(u64, u64, Option<u32>)>, max_bytes: u64,
) -> RuntimeResult<(u64, u64, Option<u32>)> {
    if let Some((_, length, _)) = archive && length != size {
        return Err(RuntimeError::Archive("media entry size differs from its index".into()));
    }
    if max_bytes == 0 || size > max_bytes {
        return Err(RuntimeError::Archive(format!(
            "encoded media size {size} exceeds caller limit {max_bytes}",
        )));
    }
    Ok(archive.unwrap_or((0, size, None)))
}

fn collect_files(directory: &Path, output: &mut Vec<PathBuf>) -> RuntimeResult<()> {
    let entries = fs::read_dir(directory).map_err(|source| RuntimeError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| RuntimeError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| RuntimeError::Io {
            path: path.clone(),
            source,
        })?;
        if file_type.is_dir() {
            if !is_ignored_directory(&path) {
                collect_files(&path, output)?;
            }
        } else if file_type.is_file() {
            output.push(path);
        }
    }
    Ok(())
}

fn is_ignored_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let lower = name.to_ascii_lowercase();
            lower == ".git"
                || lower == "target"
                || lower.contains("backup")
                || name.contains("备份")
                || name.contains("補丁")
                || name.contains("补丁")
        })
        .unwrap_or(false)
}

fn probe_file(path: &Path) -> RuntimeResult<Option<(File, fs::Metadata)>> {
    let io = |source| RuntimeError::Io { path: path.to_path_buf(), source };
    match File::open(path) {
        Ok(file) => {
            let metadata = file.metadata().map_err(io)?;
            Ok(metadata.is_file().then_some((file, metadata)))
        }
        Err(source) if is_absent(&source) => Ok(None),
        Err(source) => Err(io(source)),
    }
}

fn read_loose_bounded(file: &mut File, size: u64, path: &Path, limit: u64) -> RuntimeResult<Option<Vec<u8>>> {
    let io = |source| RuntimeError::Io { path: path.to_path_buf(), source };
    if size > limit { return Ok(None); }
    let mut bytes = vec![0; size as usize];
    let mut written = 0;
    while written < bytes.len() {
        match file.read(&mut bytes[written..]) {
            Ok(0) => { bytes.truncate(written); return Ok(Some(bytes)); }
            Ok(count) => written += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io(error)),
        }
    }
    let mut extra = [0];
    if file.read(&mut extra).map_err(io)? != 0 {
        if file.metadata().map_err(io)?.len() > limit { return Ok(None); }
        return Err(RuntimeError::Archive("loose resource grew during the read".into()));
    }
    Ok(Some(bytes))
}

#[cfg(unix)]
fn same_archive_version(current: &fs::Metadata, cached: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    current.is_file() && current.dev() == cached.dev() && current.ino() == cached.ino()
        && current.len() == cached.len()
        && (current.mtime(), current.mtime_nsec()) == (cached.mtime(), cached.mtime_nsec())
        && (current.ctime(), current.ctime_nsec()) == (cached.ctime(), cached.ctime_nsec())
}

fn is_absent(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied)
}

fn resource_size_error() -> RuntimeError {
    RuntimeError::Archive(format!(
        "resource exceeds the supported {} MiB limit", MAX_RESOURCE_BYTES / (1024 * 1024)
    ))
}

fn candidate_limit_error() -> RuntimeError {
    RuntimeError::Archive("resource inventory exceeds the candidate count limit".into())
}

fn path_sort_key(path: &Path) -> String {
    path.to_string_lossy().to_ascii_lowercase()
}

fn normalize_name(name: &str) -> String {
    name.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_ascii_lowercase()
}

fn directory_priority(path: &Path) -> i32 {
    1_000 - path.components().count() as i32 * 10
}

fn archive_priority(path: &Path) -> i32 {
    let file_name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let update_number = file_name
        .strip_prefix("update")
        .and_then(|suffix| suffix.parse::<i32>().ok())
        .unwrap_or(-1);
    if is_update_archive(path) {
        2_000 + update_number.max(0)
    } else {
        500
    }
}

fn is_update_archive(path: &Path) -> bool {
    path.file_stem().and_then(|value| value.to_str()).is_some_and(|name| {
        name.get(..6).is_some_and(|prefix| prefix.eq_ignore_ascii_case("update"))
            && name.get(6..).is_some_and(|suffix| {
                suffix.len() == 2 && suffix.bytes().all(|value| value.is_ascii_digit())
            })
    })
}

fn find_archive_name_seeds(root: &Path, paths: &[PathBuf]) -> Vec<u32> {
    let mut executables = paths
        .iter()
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
                && is_runtime_executable(root, path)
                && !is_utility_executable(path)
        })
        .collect::<Vec<_>>();
    executables.sort_by_key(|path| executable_seed_rank(path));
    let mut seeds = Vec::new();
    for path in executables {
        if let Some(seed) = crate::pe_resources::archive_name_seed(path)
            .ok()
            .flatten()
            && !seeds.contains(&seed)
        {
            seeds.push(seed);
        }
    }
    seeds
}

fn is_runtime_executable(root: &Path, path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !name.ends_with(".exe") || is_utility_executable(path) {
        return false;
    }
    let known_runtime = name == "cs2_open.exe"
        || name == "cs2.exe"
        || name.starts_with("nekopara")
        || name.starts_with("grisaia");
    let is_root_executable = path.parent().is_some_and(|parent| parent == root);
    known_runtime
        || (is_root_executable
            && !path.components().any(|component| {
                let component = component.as_os_str().to_string_lossy().to_ascii_lowercase();
                component == "system"
                    || component == "tool"
                    || component == "tools"
                    || component == "directx"
                    || component.contains("patch")
                    || component.contains("backup")
                    || component.contains("补丁")
                    || component.contains("备份")
            }))
}

fn is_utility_executable(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.contains("install")
        || name.contains("uninstall")
        || name.contains("boot")
        || name.contains("setup")
}

fn executable_seed_rank(path: &Path) -> (u8, usize, String) {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let rank = if name == "cs2_open.exe" {
        0
    } else if name == "cs2.exe" {
        1
    } else if name.starts_with("nekopara") {
        2
    } else {
        3
    };
    (rank, path.components().count(), name)
}

fn compare_candidates(left: &CandidateRecord, right: &CandidateRecord) -> Ordering {
    right
        .priority
        .cmp(&left.priority)
        .then_with(|| left.name.cmp(&right.name))
}

fn parse_archive(
    path: &Path,
    relative_path: PathBuf,
    name_seeds: &[u32],
) -> RuntimeResult<ArchiveIndex> {
    let mut file = File::open(path).map_err(|source| RuntimeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let file_length = file
        .metadata()
        .map_err(|source| RuntimeError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if file_length < KIF_HEADER_SIZE {
        return Ok(malformed_archive(relative_path, 0, "archive header is truncated"));
    }
    let mut signature = [0u8; 8];
    file.read_exact(&mut signature).map_err(|source| RuntimeError::Io {
        path: path.to_path_buf(), source,
    })?;
    if &signature == cs2_formats::archive::fuyin::SIGNATURE {
        return parse_fuyin_archive(&mut file, path, relative_path, file_length);
    }
    let KifDirectory { entries: directory, count: entry_count, layout } = match read_archive_directory(&mut file, path, file_length, signature) {
        Ok(value) => value,
        Err(RuntimeError::Archive(reason)) if reason == "invalid KIF signature" => {
            return Ok(ArchiveIndex {
                path: relative_path,
                entry_count: 0,
                entries: Vec::new(),
                status: ArchiveStatus::NotAnArchive,
                layout: None,
                payload_key: None,
                name_seed: None,
                name_seed_score: None,
            });
        }
        Err(RuntimeError::Archive(reason)) => {
            return Ok(malformed_archive(relative_path, 0, reason));
        }
        Err(error) => return Err(error),
    };
    let (parsed, selected_name_seed, selected_seed_score) = match directory {
        KifEntries::Plain(archive) => (archive, None, None),
        KifEntries::Encrypted(directory) => {
            let Some((&last_seed, earlier_seeds)) = name_seeds.split_last() else {
                return Ok(ArchiveIndex {
                    path: relative_path, entry_count, entries: Vec::new(),
                    status: ArchiveStatus::Encrypted { raw_entry_count: entry_count },
                    layout: Some(layout), payload_key: None, name_seed: None, name_seed_score: None,
                });
            };
            let prepared = match directory.prepare(file_length) {
                Ok(prepared) => prepared,
                Err(error) => return Ok(malformed_archive(relative_path, entry_count, error.to_string())),
            };
            let mut selected = None;
            for &seed in earlier_seeds {
                let archive = prepared.clone().decode(seed);
                let score = archive_name_score(&archive.entries);
                if selected.as_ref().is_none_or(|(_, _, best)| score > *best) {
                    selected = Some((archive, seed, score));
                }
            }
            let archive = prepared.decode(last_seed);
            let score = archive_name_score(&archive.entries);
            let (archive, seed, score) = selected.filter(|(_, _, best)| *best >= score)
                .unwrap_or((archive, last_seed, score));
            (archive, Some(seed), Some(score))
        }
    };
    let payload_key = parsed.payload_key();
    let entries = parsed.entries.into_iter()
        .map(|entry| {
            let name = decode_archive_name(&entry.name);
            ArchiveResourceEntry {
                name,
                raw_name: entry.name,
                offset: entry.offset,
                size: entry.size,
            }
        })
        .collect();
    Ok(ArchiveIndex {
        path: relative_path,
        entry_count,
        entries,
        status: ArchiveStatus::Indexed,
        layout: Some(layout),
        payload_key,
        name_seed: selected_name_seed,
        name_seed_score: selected_seed_score,
    })
}

fn parse_fuyin_archive(
    file: &mut File,
    path: &Path,
    relative_path: PathBuf,
    file_length: u64,
) -> RuntimeResult<ArchiveIndex> {
    use cs2_formats::archive::fuyin::{FuyinArchive, FuyinError};
    let parsed = match FuyinArchive::read_directory(file, file_length) {
        Ok(parsed) => parsed,
        Err(FuyinError::Io(source)) => return Err(RuntimeError::Io {
            path: path.to_path_buf(), source,
        }),
        Err(error) => return Ok(malformed_archive(relative_path, 0, error.to_string())),
    };
    let entries = parsed.entries.into_iter().map(|entry| ArchiveResourceEntry {
        name: decode_archive_name(&entry.name), raw_name: entry.name,
        offset: entry.offset, size: entry.size,
    }).collect::<Vec<_>>();
    Ok(ArchiveIndex {
        path: relative_path, entry_count: entries.len() as u32, entries,
        status: ArchiveStatus::Indexed,
        // This field describes a KIF name layout; FUYINPAK has length-prefixed
        // external names, and deliberately does not masquerade as either KIF.
        layout: None, payload_key: None, name_seed: None, name_seed_score: None,
    })
}

fn decode_archive_name(bytes: &[u8]) -> String {
    SHIFT_JIS.decode_without_bom_handling(bytes).0.into_owned()
}

fn archive_name_score(entries: &[ArchiveEntry]) -> i64 {
    const KNOWN_EXTENSIONS: &[&[u8]] = &[
        b"anm", b"bmp", b"cst", b"cstl", b"dat", b"dfn", b"fes", b"font", b"gif", b"hg2", b"hg3",
        b"ini", b"jpg", b"jpeg", b"kcs", b"ogg", b"png", b"ptc", b"ptcl", b"qdb", b"txt", b"wav",
        b"webm", b"wmv", b"wss", b"xml", b"mpg", b"mp4", b"m1v",
    ];
    let mut score = 0_i64;
    let mut scored = 0_i64;
    for entry in entries.iter().take(8192) {
        if entry.name.is_empty() {
            score -= 8;
            scored += 1;
            continue;
        }
        let mut position = 0;
        let mut valid = true;
        while position < entry.name.len() {
            let byte = entry.name[position];
            if byte.is_ascii() {
                if byte.is_ascii_control() {
                    valid = false;
                    break;
                }
                position += 1;
            } else if (0x81..=0x9f).contains(&byte) || (0xe0..=0xfc).contains(&byte) {
                let Some(&trail) = entry.name.get(position + 1) else {
                    valid = false;
                    break;
                };
                if !((0x40..=0x7e).contains(&trail) || (0x80..=0xfc).contains(&trail)) {
                    valid = false;
                    break;
                }
                position += 2;
            } else if (0xa1..=0xdf).contains(&byte) {
                position += 1;
            } else {
                valid = false;
                break;
            }
        }
        if valid {
            let (_, had_errors) = SHIFT_JIS.decode_without_bom_handling(&entry.name);
            valid = !had_errors;
        }
        if valid {
            score += 1;
        } else {
            score -= 12;
        }

        let basename = entry
            .name
            .rsplit(|byte| matches!(*byte, b'/' | b'\\'))
            .next()
            .unwrap_or(&entry.name);
        if let Some(dot) = basename.iter().rposition(|byte| *byte == b'.') {
            let extension = &basename[dot + 1..];
            if KNOWN_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
            {
                score += 24;
            } else if !extension.is_empty()
                && extension.len() <= 8
                && extension.iter().all(u8::is_ascii_alphanumeric)
            {
                score += 2;
            } else {
                score -= 2;
            }
        }
        scored += 1;
    }
    if scored == 0 { i64::MIN } else { score }
}

fn kif_table_is_encrypted(table: &[u8]) -> bool {
    for name_size in [32usize, 64] {
        if let Some(name) = table
            .get(KIF_HEADER_SIZE as usize..KIF_HEADER_SIZE as usize + name_size)
            .and_then(|name| name.split(|byte| *byte == 0).next())
            && name.eq_ignore_ascii_case(b"__key__.dat")
        {
            return true;
        }
    }
    false
}

fn malformed_archive(path: PathBuf, entry_count: u32, reason: impl Into<String>) -> ArchiveIndex {
    ArchiveIndex {
        path,
        entry_count,
        entries: Vec::new(),
        status: ArchiveStatus::Malformed {
            reason: reason.into(),
        },
        layout: None,
        payload_key: None,
        name_seed: None,
        name_seed_score: None,
    }
}

struct KifDirectory {
    entries: KifEntries,
    count: u32,
    layout: ArchiveLayout,
}

enum KifEntries {
    Plain(Archive),
    Encrypted(RawEncryptedDirectory),
}

fn read_archive_directory(
    file: &mut File,
    path: &Path,
    archive_length: u64,
    header: [u8; KIF_HEADER_SIZE as usize],
) -> RuntimeResult<KifDirectory> {
    if &header[..4] != b"KIF\0" {
        return Err(RuntimeError::Archive("invalid KIF signature".to_string()));
    }
    let entry_count = u32::from_le_bytes(header[4..8].try_into().expect("fixed header"));
    if entry_count > MAX_KIF_ENTRIES {
        return Err(RuntimeError::Archive(format!(
            "entry count exceeds the supported limit of {MAX_KIF_ENTRIES}"
        )));
    }
    let probe_length = usize::try_from(
        archive_length
            .saturating_sub(KIF_HEADER_SIZE)
            .min(KIF_STANDARD_ENTRY_SIZE),
    )
    .map_err(|_| RuntimeError::Archive("KIF header probe is too large".to_string()))?;
    let mut bytes = vec![0_u8; KIF_HEADER_SIZE as usize + probe_length];
    bytes[..header.len()].copy_from_slice(&header);
    file.read_exact(&mut bytes[header.len()..])
        .map_err(|source| RuntimeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let legacy_hint = bytes
        .get(KIF_HEADER_SIZE as usize..KIF_HEADER_SIZE as usize + 32)
        .is_some_and(|name| {
            name.iter().position(|byte| *byte == 0).is_some()
                && bytes
                    .get(40..48)
                    .is_some_and(|metadata| metadata.iter().any(|&byte| byte != 0))
        });
    let encrypted = kif_table_is_encrypted(&bytes);
    let layouts = if legacy_hint {
        [
            (KIF_LEGACY_ENTRY_SIZE, ArchiveLayout::Legacy32),
            (KIF_STANDARD_ENTRY_SIZE, ArchiveLayout::Standard64),
        ]
    } else {
        [
            (KIF_STANDARD_ENTRY_SIZE, ArchiveLayout::Standard64),
            (KIF_LEGACY_ENTRY_SIZE, ArchiveLayout::Legacy32),
        ]
    };

    let mut selected = None;
    let mut last_error = None;
    for (layout_index, (entry_size, layout)) in layouts.into_iter().enumerate() {
        if encrypted && layout_index != 0 {
            break;
        }
        let table_length = KIF_HEADER_SIZE
            .checked_add(
                (entry_count as u64)
                    .checked_mul(entry_size)
                    .ok_or_else(|| {
                        RuntimeError::Archive("entry table size overflows".to_string())
                    })?,
            )
            .ok_or_else(|| RuntimeError::Archive("entry table size overflows".to_string()))?;
        if table_length > archive_length {
            last_error = Some("entry table extends beyond the archive".to_string());
            continue;
        }
        let table_length = usize::try_from(table_length)
            .map_err(|_| RuntimeError::Archive("entry table is too large".to_string()))?;
        if table_length > bytes.len() {
            let offset = bytes.len();
            bytes.resize(table_length, 0);
            file.read_exact(&mut bytes[offset..]).map_err(|source| RuntimeError::Io {
                path: path.to_path_buf(), source,
            })?;
        }
        let table = &bytes[..table_length];
        let expanded;
        let normalized = if layout == ArchiveLayout::Legacy32 {
            expanded = expand_legacy_kif_table_with_count(table, entry_count)?;
            expanded.as_slice()
        } else {
            table
        };
        if kif_table_is_encrypted(table) {
            match Archive::parse_raw_encrypted_directory(normalized) {
                Ok(directory) => return Ok(KifDirectory { count: entry_count, layout,
                    entries: KifEntries::Encrypted(directory) }),
                Err(error) => { last_error = Some(error.to_string()); continue; }
            }
        }
        let parsed = Archive::parse_directory(normalized, archive_length, None);
        match parsed {
            Ok(archive) => {
                if !encrypted
                    && archive
                        .entries
                        .iter()
                        .any(|entry| entry.size > 0 && entry.offset < table_length as u64)
                {
                    last_error = Some("KIF resource overlaps its entry table".to_string());
                    continue;
                }
                let score = if encrypted {
                    0
                } else {
                    archive_name_score(&archive.entries)
                };
                if selected.as_ref().is_none_or(|(previous, _)| score > *previous) {
                    selected = Some((score, KifDirectory { count: entry_count, layout, entries: KifEntries::Plain(archive) }));
                }
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }

    selected.map(|(_, directory)| directory).ok_or_else(|| RuntimeError::Archive(
        last_error.unwrap_or_else(|| if encrypted {
            "hinted encrypted KIF layout is invalid".to_string()
        } else {
            "KIF entry table is invalid".to_string()
        })))
}

fn expand_legacy_kif_table_with_count(table: &[u8], entry_count: u32) -> RuntimeResult<Vec<u8>> {
    let expected = KIF_HEADER_SIZE
        .checked_add(u64::from(entry_count).saturating_mul(KIF_LEGACY_ENTRY_SIZE))
        .ok_or_else(|| RuntimeError::Archive("legacy KIF table size overflows".to_string()))?;
    if table.len() as u64 != expected {
        return Err(RuntimeError::Archive(
            "legacy KIF table length does not match its entry count".to_string(),
        ));
    }
    let standard_size = KIF_HEADER_SIZE
        .checked_add(u64::from(entry_count).saturating_mul(KIF_STANDARD_ENTRY_SIZE))
        .ok_or_else(|| RuntimeError::Archive("KIF table size overflows".to_string()))?;
    let standard_size = usize::try_from(standard_size)
        .map_err(|_| RuntimeError::Archive("KIF table is too large".to_string()))?;
    let mut expanded = vec![0_u8; standard_size];
    expanded[..8].copy_from_slice(&table[..8]);
    for index in 0..entry_count as usize {
        let source = 8 + index * KIF_LEGACY_ENTRY_SIZE as usize;
        let destination = 8 + index * KIF_STANDARD_ENTRY_SIZE as usize;
        expanded[destination..destination + 32].copy_from_slice(&table[source..source + 32]);
        expanded[destination + 64..destination + 72]
            .copy_from_slice(&table[source + 32..source + 40]);
    }
    Ok(expanded)
}

fn read_file_range(file: &mut File, file_length: u64, path: &Path, offset: u64, size: u64) -> RuntimeResult<Vec<u8>> {
    let end = offset
        .checked_add(size)
        .ok_or_else(|| RuntimeError::Archive("resource range overflows".to_string()))?;
    if end > file_length {
        return Err(RuntimeError::Archive(
            "resource points outside the archive".to_string(),
        ));
    }
    let size = usize::try_from(size)
        .map_err(|_| RuntimeError::Archive("resource is too large".to_string()))?;
    if size as u64 > MAX_RESOURCE_BYTES {
        return Err(RuntimeError::Archive(format!(
            "resource exceeds the supported {} MiB limit",
            MAX_RESOURCE_BYTES / (1024 * 1024)
        )));
    }
    let mut payload = vec![0_u8; size];
    #[cfg(unix)]
    let read = std::os::unix::fs::FileExt::read_exact_at(file, &mut payload, offset);
    #[cfg(windows)]
    let read = read_archive_at_windows(file, offset, &mut payload);
    #[cfg(not(any(unix, windows)))]
    let read = file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(&mut payload));
    read.map_err(|source| RuntimeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(payload)
}

#[cfg(windows)]
fn read_archive_at_windows(file: &mut File, mut offset: u64, mut output: &mut [u8]) -> std::io::Result<()> {
    while !output.is_empty() {
        match read_file_at(file, offset, output) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                offset += read as u64;
                output = &mut output[read..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_file_at(file: &mut File, offset: u64, output: &mut [u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, output, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, output, offset);
    #[cfg(not(any(unix, windows)))]
    {
        file.seek(SeekFrom::Start(offset))?;
        file.read(output)
    }
}

fn decrypt_kif_blocks(bytes: &mut [u8], cipher: &BlowfishLE) {
    for block in bytes.as_chunks_mut::<MEDIA_BLOCK_BYTES>().0 {
        cipher.decrypt_block(block.into());
    }
}

struct KifDecryptPool {
    threads: rayon_core::ThreadPool,
    admission: Mutex<()>,
}

impl KifDecryptPool {
    fn new(helpers: usize) -> Option<Self> {
        if helpers == 0 {
            return None;
        }
        let threads = rayon_core::ThreadPoolBuilder::new()
            .num_threads(helpers)
            .thread_name(|index| format!("cs2-kif-decrypt-{index}"))
            .build()
            .ok()?;
        Some(Self { threads, admission: Mutex::new(()) })
    }

    fn decrypt(&self, bytes: &mut [u8], cipher: &BlowfishLE) {
        // Allow one packet to use the helper threads. Concurrent callers do
        // their own work and cannot queue behind an active packet.
        let Ok(_admission) = self.admission.try_lock() else {
            decrypt_kif_blocks(bytes, cipher);
            return;
        };
        let lanes = self.threads.current_num_threads() + 1;
        let blocks = bytes.len() / MEDIA_BLOCK_BYTES;
        let stride = blocks.div_ceil(lanes).max(1) * MEDIA_BLOCK_BYTES;
        let mut chunks = bytes[..blocks * MEDIA_BLOCK_BYTES].chunks_mut(stride);
        let Some(first) = chunks.next() else { return; };
        // Only aligned, disjoint slices go to helpers. Scoping waits for all
        // blocks before the caller receives the buffer, including its tail.
        self.threads.in_place_scope(|scope| {
            for chunk in chunks {
                scope.spawn(move |_| decrypt_kif_blocks(chunk, cipher));
            }
            decrypt_kif_blocks(first, cipher);
        });
    }
}

fn decrypt_kif_payload(bytes: &mut [u8], cipher: &BlowfishLE) {
    static POOL: OnceLock<Option<KifDecryptPool>> = OnceLock::new();
    if bytes.len() >= PARALLEL_KIF_BYTES {
        let pool = POOL.get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |count| count.get());
            KifDecryptPool::new(cores.saturating_sub(1).min(2))
        });
        if let Some(pool) = pool {
            pool.decrypt(bytes, cipher);
            return;
        }
    }
    decrypt_kif_blocks(bytes, cipher);
}

fn names_equal(left: &[u8], right: &[u8]) -> bool {
    let mut left = left;
    let mut right = right;
    while !left.is_empty() && !right.is_empty() {
        let left_lead = matches!(left[0], 0x81..=0x9f | 0xe0..=0xef);
        let right_lead = matches!(right[0], 0x81..=0x9f | 0xe0..=0xef);
        if left_lead || right_lead {
            if left.len() < 2 || right.len() < 2 || left[..2] != right[..2] {
                return false;
            }
            left = &left[2..];
            right = &right[2..];
        } else {
            if !left[0].eq_ignore_ascii_case(&right[0]) {
                return false;
            }
            left = &left[1..];
            right = &right[1..];
        }
    }
    left.is_empty() && right.is_empty()
}

fn config_match(name: &str) -> ConfigMatch {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with("startup.xml") {
        ConfigMatch::Startup
    } else if lower.ends_with("soundconf.xml") {
        ConfigMatch::Sound
    } else if lower.contains("language") || lower.contains("gamelangtbl") {
        ConfigMatch::Language
    } else if lower.ends_with("gamedef.xml") {
        ConfigMatch::GameDefinition
    } else {
        ConfigMatch::Other
    }
}

fn config_kind(kind: ConfigMatch) -> ConfigKind {
    match kind {
        ConfigMatch::Startup => ConfigKind::Startup,
        ConfigMatch::Sound => ConfigKind::Sound,
        ConfigMatch::Language => ConfigKind::Language,
        ConfigMatch::GameDefinition => ConfigKind::GameDefinition,
        ConfigMatch::Other => ConfigKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn kif_decode_pool_matches_scalar_with_partial_tail_and_nested_contention() {
        use blowfish::cipher::BlockEncrypt;

        fn check_cipher_traits<T: Clone + Send + Sync>() {}
        check_cipher_traits::<BlowfishLE>();

        let pool = KifDecryptPool::new(2).expect("start KIF test helpers");
        let cipher = BlowfishLE::new_from_slice(&0x1234_5678_u32.to_le_bytes()).unwrap();
        let length = (PARALLEL_KIF_BYTES / (3 * MEDIA_BLOCK_BYTES) + 1) * 3 * MEDIA_BLOCK_BYTES;
        let clear: Vec<_> = (0..length + 7)
            .map(|index| (index.wrapping_mul(37) ^ (index >> 9)) as u8)
            .collect();
        let mut encrypted = clear.clone();
        for block in encrypted.as_chunks_mut::<MEDIA_BLOCK_BYTES>().0 {
            cipher.encrypt_block(block.into());
        }

        // All three lanes have equally many blocks. The seven trailing
        // bytes are outside the cipher even when the buffer crosses a lane.
        let mut pooled = encrypted.clone();
        pool.decrypt(&mut pooled, &cipher);
        assert_eq!(pooled, clear);
        let mut regular = encrypted.clone();
        decrypt_kif_payload(&mut regular, &cipher);
        assert_eq!(regular, clear);

        // A call from a helper during active admission still finishes. A
        // blocking lock or a second scope would stall this call.
        let _active = pool.admission.lock().unwrap();
        pool.threads.install(|| pool.decrypt(&mut encrypted, &cipher));
        assert_eq!(encrypted, clear);
    }

    #[test]
    fn archive_seed_adapter_reads_an_entry_without_launching_a_host() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-runtime-resource-{suffix}"));
        fs::create_dir_all(&root).unwrap();
        let archive_path = root.join("scene.int");
        let table_size = 8 + 72;
        let mut bytes = vec![0; table_size + 4];
        bytes[..4].copy_from_slice(b"KIF\0");
        bytes[4..8].copy_from_slice(&1_u32.to_le_bytes());
        bytes[8..8 + 10].copy_from_slice(b"start.cst\0");
        bytes[8 + 64..8 + 68].copy_from_slice(&(table_size as u32).to_le_bytes());
        bytes[8 + 68..8 + 72].copy_from_slice(&4_u32.to_le_bytes());
        bytes[table_size..].copy_from_slice(b"test");
        fs::write(&archive_path, &bytes).unwrap();
        fs::create_dir(root.join("modules")).unwrap();
        fs::write(root.join("modules/side.int"), bytes).unwrap();

        let index = ResourceIndex::scan(&root).unwrap();
        assert_eq!(index.read("start.cst").unwrap(), b"test");
        assert_eq!(
            index
                .read_archive_with_name_seed("scene.int", b"START.CST", 0)
                .unwrap(),
            b"test"
        );
        let nested = index.candidates.ids("modules/side.int/start.cst");
        assert_eq!(nested.len(), 1);
        assert_eq!(index.candidates.ids("side.int/start.cst"), nested);
        assert!(index.candidates.ids("start.cst").contains(&nested[0]));
        assert!(index.candidates.record(nested[0]).expanded.get().is_none());
        let serialized = serde_json::to_value(&index.candidates).unwrap();
        let legacy: BTreeMap<String, Vec<ResourceCandidate>> = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(legacy["modules/side.int/start.cst"], legacy["side.int/start.cst"]);
        let restored: CandidateDirectory = serde_json::from_value(serialized).unwrap();
        assert_eq!(restored.group("start.cst"), index.candidates("start.cst"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn missing_seed_keeps_encrypted_archive_diagnostic_and_scanning_continues() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-runtime-encrypted-{suffix}"));
        fs::create_dir_all(&root).unwrap();
        let mut bytes = vec![0_u8; 8 + 72 + 8];
        bytes[..4].copy_from_slice(b"KIF\0");
        bytes[4..8].copy_from_slice(&1_u32.to_le_bytes());
        bytes[8..8 + 11].copy_from_slice(b"__key__.dat");
        bytes[8 + 64..8 + 68].copy_from_slice(&(8_u32 + 72).to_le_bytes());
        bytes[8 + 68..8 + 72].copy_from_slice(&8_u32.to_le_bytes());
        fs::write(root.join("encrypted.int"), bytes).unwrap();
        fs::write(root.join("loose.cst"), b"loose script").unwrap();

        let index = ResourceIndex::scan_with_name_seed(&root, None).unwrap();

        assert!(matches!(
            index.archives()[0].status,
            ArchiveStatus::Encrypted { raw_entry_count: 1 }
        ));
        assert!(
            index
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.message.contains("name seed"))
        );
        assert_eq!(index.read("loose.cst").unwrap(), b"loose script");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn legacy_kif_layout_is_indexed_and_all_archive_candidates_are_readable() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-runtime-legacy-kif-{suffix}"));
        fs::create_dir_all(&root).unwrap();

        let payload = b"legacy payload";
        let table_size = 8 + 40;
        let mut archive = vec![0_u8; table_size + payload.len()];
        archive[..4].copy_from_slice(b"KIF\0");
        archive[4..8].copy_from_slice(&1_u32.to_le_bytes());
        archive[8..8 + 10].copy_from_slice(b"scene.kcs\0");
        archive[8 + 32..8 + 36].copy_from_slice(&(table_size as u32).to_le_bytes());
        archive[8 + 36..8 + 40].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        archive[table_size..].copy_from_slice(payload);
        fs::write(root.join("legacy.int"), archive).unwrap();
        fs::write(root.join("scene.kcs"), b"loose payload").unwrap();

        let mut index = ResourceIndex::scan(&root).unwrap();
        assert_eq!(index.archives()[0].layout, Some(ArchiveLayout::Legacy32));
        assert!(index.directory_lookups.get().unwrap()[0].get().is_some());
        assert_eq!(index.candidates("legacy.int/scene.kcs").len(), 1);
        assert_eq!(index.read("scene.kcs").unwrap(), b"loose payload");
        let archive_results = index.read_all_archive_candidates("scene.kcs");
        assert_eq!(archive_results.len(), 1);
        assert_eq!(archive_results[0].1.as_ref().unwrap(), payload);
        assert_eq!(index.archive_index("legacy.int").unwrap().entry_count, 1);
        let archive_path = root.join("legacy.int");
        #[cfg(unix)]
        {
            assert_eq!(index.archive_handles.lock().unwrap().len(), 1);
            index.with_archive_file(&archive_path, |_| {
                assert!(index.archive_handles.lock().unwrap().is_empty());
                assert_eq!(index.read_archive_entry_at(0, 0)?, payload);
                Ok(())
            }).unwrap();
            assert_eq!(index.archive_handles.lock().unwrap().len(), 1);
        }

        let mut observed = Vec::new();
        let routed = index.read_mode_with_open("scene.kcs", ResourceMode::LooseFirst, |candidate, _, read| {
            let bytes = read(64).unwrap().unwrap();
            observed.push(bytes.clone());
            match &candidate.location {
                ResourceLocation::File { .. } => None,
                ResourceLocation::Archive { .. } => Some(bytes),
            }
        }).unwrap().unwrap();
        assert_eq!(observed, [b"loose payload".to_vec(), payload.to_vec()]);
        assert_eq!(routed, payload);

        let modified = fs::metadata(&archive_path).unwrap().modified().unwrap();
        let mut archive = fs::read(&archive_path).unwrap();
        let replacement = b"second payload";
        assert_eq!(replacement.len(), payload.len());
        archive[table_size..].copy_from_slice(replacement);
        crate::write_private_file_with_modified_time(&archive_path, &archive, modified).unwrap();
        assert_eq!(fs::metadata(&archive_path).unwrap().modified().unwrap(), modified);
        assert_eq!(index.read_archive_entry_at(0, 0).unwrap(), replacement);
        assert_eq!(index.read_mode_prefix("scene.kcs", ResourceMode::LooseFirst, 5, 64).unwrap().unwrap(), b"loose");

        use blowfish::cipher::BlockEncrypt;
        let key = 0x1234_5678u32;
        let cipher = BlowfishLE::new_from_slice(&key.to_le_bytes()).unwrap();
        cipher.encrypt_block((&mut archive[table_size..table_size + 8]).into());
        crate::write_private_file_with_modified_time(&archive_path, &archive, modified).unwrap();
        let directory = Arc::make_mut(&mut index.candidates);
        for record in &mut directory.records {
            if let Some(range) = &mut record.archive {
                range.payload_key = Some(key);
                record.expanded.take();
            }
        }
        fs::remove_file(root.join("scene.kcs")).unwrap();
        for prefix in [0, 3, 8, 9, 14, 20] {
            let actual = index.read_mode_prefix("scene.kcs", ResourceMode::LooseFirst, prefix, 64).unwrap().unwrap();
            assert_eq!(actual, replacement[..prefix.min(replacement.len())]);
        }
        assert_eq!(index.read("scene.kcs").unwrap(), replacement);
        {
            let mut opened = index.open("scene.kcs").unwrap();
            let mut bytes = Vec::new();
            opened.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, replacement);
            let mut media = index.open_media("scene.kcs", 64).unwrap();
            media.seek(SeekFrom::Start(7)).unwrap();
            bytes.clear();
            media.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, replacement[7..]);
            media.seek(SeekFrom::Start(2)).unwrap();
            let mut prefix = [0; 5];
            media.read_exact(&mut prefix).unwrap();
            assert_eq!(prefix, replacement[2..7]);
        }
        fs::remove_file(&archive_path).unwrap();
        assert!(index.read_archive_entry_at(0, 0).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn candidate_reads_preserve_priority_order_and_report_each_source() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-runtime-candidates-{suffix}"));
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(root.join("config").join("same.bin"), b"nested").unwrap();
        fs::write(root.join("same.bin"), b"root").unwrap();

        let index = ResourceIndex::scan(&root).unwrap();
        let results = index.read_candidates("same.bin");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].1.as_ref().unwrap(), b"root");
        assert_eq!(results[1].1.as_ref().unwrap(), b"nested");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resource_lookup_uses_exact_loose_path_and_current_file_size() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("cs2-resource-lookup-{stamp}"));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/same.bin"), b"x").unwrap();
        let index = ResourceIndex::scan(&root).unwrap();
        assert!(index.resolve_plain_file("same.bin").unwrap().is_none());
        assert!(index.resolve_plain_file("../nested/same.bin").unwrap().is_none());
        let candidate = index.resolve_plain_file("NESTED\\SAME.BIN\0ignored").unwrap().unwrap();
        assert_eq!(candidate.size, 1);
        fs::write(root.join("nested/same.bin"), b"grown").unwrap();
        assert!(index.read_candidate_bounded(candidate, 4).unwrap().is_none());
        let bytes = index.read_candidate_bounded(candidate, 5).unwrap().unwrap();
        assert_eq!(bytes.capacity(), 5);
        assert_eq!(bytes, b"grown");
        assert_eq!(index.read_candidate(candidate).unwrap(), b"grown");

        let path = root.join("nested/same.bin");
        let displaced = path.with_extension("old");
        let replacement = path.with_extension("new");
        fs::write(&replacement, b"replacement").unwrap();
        let observed_bytes = index.with_open_resource("nested/same.bin", ResourceMode::File,
            |source, metadata, read| {
                assert_eq!(source, candidate);
                assert_eq!(metadata.len(), 5);
                // Renaming the open source to a vacant name works on Windows
                // and Unix. MoveFileEx cannot overwrite an open destination.
                fs::rename(&path, &displaced).unwrap();
                fs::rename(&replacement, &path).unwrap();
                read(5).unwrap().unwrap()
            }).unwrap().unwrap();
        assert_eq!(observed_bytes, b"grown");
        assert_eq!(index.read_mode("nested/same.bin", ResourceMode::File).unwrap().unwrap(), b"replacement");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn decrypts_real_newton_and_nekopara_script_entries() {
        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .expect("runtime crate should be inside the workspace")
            .join("games");
        let samples = [
            workspace_root.join("牛顿与苹果树"),
            workspace_root
                .join("[170526][NEKO WORKs] ネコぱら vol.3 steam版 (files)")
                .join("nekopara_vol3"),
        ];

        for root in samples {
            if !root.is_dir() {
                continue;
            }
            let index = ResourceIndex::scan(&root).expect("sample scan should succeed");
            let name_seed = index
                .archive_name_seed
                .expect("sample runtime executable should provide a name seed");
            let mut checked_script = false;
            for archive in index.archives() {
                if !matches!(archive.status, ArchiveStatus::Indexed) {
                    continue;
                }
                if let Some(script) = archive
                    .entries
                    .iter()
                    .find(|entry| entry.name.to_ascii_lowercase().ends_with(".cst"))
                {
                    let archive_seed = archive.name_seed.unwrap_or(name_seed);
                    let bytes = index
                        .read_archive_with_name_seed(
                            archive.path.to_string_lossy(),
                            &script.raw_name,
                            archive_seed,
                        )
                        .expect("encrypted script entry should decrypt");
                    assert!(!bytes.is_empty());
                    assert!(bytes.starts_with(b"CatScene"));
                    checked_script = true;
                    break;
                }
            }
            assert!(checked_script, "sample should contain an indexed CST entry");
        }
    }
}
