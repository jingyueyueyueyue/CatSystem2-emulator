//! CPU message layout and persistent real pixels. This is an independent
//! implementation over the project's FontRasterizer/GlyphMask/Canvas APIs.
//! Layout, glyph effects and ordinary plane transforms share this CPU path.
//!
//! Batch priorities came from static sample payloads (including archive/update
//! versions): 193 XML and 728 FES entries, with indent=1 at 111 layout sites,
//! Unicode profmode=1 at 13, rsize=0 at 32, and fontfix values 0/1 at 22/4.
//! No sample, VM, compiler or test was executed to derive those counts.
//! Effect arithmetic follows docs/message.md, not the generic Canvas maximum
//! outline. Exact font hinting and full custom break-character sets remain
//! separate from this portable pixel/layout implementation.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use cs2_renderer::{
    Canvas, Color, FontRasterizer, GlyphEffects, GlyphMask, GlyphMetrics, ImageDrawOptions, Point,
    Rect, RendererError, RgbaFrame,
};
use cs2_runtime::{ResourceCandidate, ResourceIndex, ResourceLocation, resource_router::ResourceMode};
use cs2_runtime::message_object::{
    MessageAtom, MessageAtomKind, MessageBackend, MessageBreakCharacters, MessageConfiguration,
    MessageCopy, MessageEncoding, MessageFontSubstitution, MessageGlyphState, MessageLayout,
    MessageLayoutEntry, MessageObject, MessagePaintFailure, MessagePaintResult,
    MessagePixelSnapshot, MessageRenderRequest, MessageSurfaceChange, MessageUserGlyph,
};
use cs2_script::{Result, ScriptError};

use super::message_native::{decode_inline_image, decode_user_glyph, scale_user_glyph};
use super::perf_detail::{TextStage, TextTimer};
#[cfg(any(windows, target_os = "android"))]
use super::perf_detail::{TextFallbackEvent, text_fallback_event};
use super::text::{
    FontOrigin, FontVersion, LoadedFont, prepare_font_face, resource_font_version,
    shared_candidate_font, shared_font_face, shared_font_file, shared_resource_font,
    system_font_metadata, system_font_paths,
};

const MAX_SURFACE_BYTES: usize = 64 * 1024 * 1024;

fn next_font_layout_revision() -> u64 {
    static REVISION: AtomicU64 = AtomicU64::new(0);
    REVISION.fetch_add(1, Ordering::Relaxed)
}

#[cfg(any(windows, target_os = "android"))]
fn is_east_asian_message_character(character: char) -> bool {
    matches!(character as u32,
        0x2e80..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xfe30..=0xffef
            | 0x20000..=0x2ffff | 0x30000..=0x323af)
}
const MAX_DEVICE_BYTES: usize = 256 * 1024 * 1024;
const GLYPH_SIDE: usize = 128;

fn archived_game_fonts(resources: &ResourceIndex) -> impl Iterator<Item = (&str, &ResourceCandidate)> {
    resources
        .archives()
        .iter()
        .filter(|archive| {
            archive.path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("font.int"))
        })
        .flat_map(|archive| &archive.entries)
        .map(|entry| entry.name.as_str())
        .filter(|name| resource_font_filename(name) && super::text::use_resource_font(resources, name))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|name| {
            let candidate = resources
                .resolve_mode_candidate(&format!("font.int/{name}"), ResourceMode::ArchiveFirst)
                .ok()
                .flatten()?;
            matches!(candidate.location, ResourceLocation::Archive { .. }).then_some((name, candidate))
        })
}

fn resource_font_filename(name: &str) -> bool {
    std::path::Path::new(name).extension().is_some_and(|extension| {
        ["ttf", "ttc", "otf"].iter().any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn font_registration_versions(resources: &ResourceIndex, names: &BTreeSet<String>, system: &[PathBuf])
    -> Vec<(String, std::result::Result<FontVersion, String>)> {
    let mut versions = Vec::new();
    for name in names {
        versions.push((format!("resource:{name}"), resource_font_version(resources, name).map_err(|error| error.to_string())));
    }
    for (name, candidate) in archived_game_fonts(resources) {
        versions.push((
            format!("font.int:{name}"),
            FontVersion::candidate(candidate).map_err(|error| error.to_string()),
        ));
    }
    // Filename backends also accept nonstandard extensions. Include exactly
    // their active plain-file routes, independently of the generic 64 faces.
    for file in resources.files() {
        let relative = file.relative_path.to_string_lossy().replace('\\', "/");
        let lower = relative.to_ascii_lowercase();
        let indexed = resources.root().join(&file.relative_path);
        for (offset, _) in lower.match_indices("font/") {
            if offset != 0 && lower.as_bytes()[offset - 1] != b'/' { continue; }
            if let Ok(Some(candidate)) = resources.resolve_plain_file(&relative[offset..])
                && let ResourceLocation::File { path } = &candidate.location
                && *path == indexed
            {
                versions.push((format!("filename:{}", &lower[offset + 5..]), FontVersion::file(path).map_err(|error| error.to_string())));
                break;
            }
        }
    }
    for path in system {
        versions.push((format!("system:{}", path.to_string_lossy()), FontVersion::file(path).map_err(|error| error.to_string())));
    }
    versions
}

#[cfg(windows)]
fn installed_settings_fonts() -> Vec<(String, bool)> {
    #[repr(C)]
    struct LogFont { metrics: [i32; 5], flags: [u8; 8], face: [u16; 32] }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn EnumFontFamiliesExW(dc: isize, font: *const LogFont,
            callback: unsafe extern "system" fn(*const LogFont, *const std::ffi::c_void, u32, isize) -> i32,
            parameter: isize, flags: u32) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" { fn GetDC(window: isize) -> isize; fn ReleaseDC(window: isize, dc: isize) -> i32; }
    unsafe extern "system" fn collect(font: *const LogFont, _: *const std::ffi::c_void, _: u32, parameter: isize) -> i32 {
        let font = unsafe { &*font };
        let rows = unsafe { &mut *(parameter as *mut Vec<(String, bool)>) };
        if font.flags[3] == 128 && font.face[0] != 0x40 && rows.len() < 4096 {
            let end = font.face.iter().position(|&unit| unit == 0).unwrap_or(32);
            if let Ok(name) = String::from_utf16(&font.face[..end]) {
                rows.push((name, font.flags[7] & 15 == 1));
            }
        }
        1
    }
    let mut rows = Vec::new();
    let dc = unsafe { GetDC(0) };
    if dc != 0 {
        let mut font = LogFont { metrics: [0; 5], flags: [0; 8], face: [0; 32] };
        font.flags[3] = 128;
        unsafe { EnumFontFamiliesExW(dc, &font, collect, &mut rows as *mut _ as isize, 0); ReleaseDC(0, dc); }
    }
    rows
}

fn invalid(message: &'static str) -> ScriptError {
    ScriptError::InvalidStructuredText { offset: 0, message }
}

fn message_surface_error(width: u32, height: u32, error: RendererError) -> ScriptError {
    ScriptError::HostCallFailed {
        message: format!("message pixel surface {width}x{height}: {error}"),
    }
}

#[derive(Debug)]
pub(super) struct DesktopMessageDevice {
    fonts: Arc<[LoadedFont]>,
    /// SFNT aliases share one lazy face. System font paths are retained instead
    /// of eagerly decoding/copying every installed font into every alias.
    named_fonts: BTreeMap<String, Vec<Arc<NamedFace>>>,
    resource_font_files: BTreeMap<String, GameFontFile>,
    fallback_faces: Vec<Arc<NamedFace>>,
    localization_font_family: Option<String>,
    font_selection: RefCell<FontSelectionCache>,
    #[cfg(any(windows, target_os = "android"))]
    fallback_cache: RefCell<FontFallbackCache>,
    platform_substitutions: RefCell<BTreeSet<MessageFontSubstitution>>,
    fonts_loaded: bool,
    font_registration_us: u128,
    font_layout_revision: u64,
    font_source_versions: Vec<(String, std::result::Result<FontVersion, String>)>,
    fes_font_faces: OnceLock<Vec<String>>,
    surfaces: BTreeMap<i32, MessageSurface>,
    composited_glyphs: RefCell<CompositedGlyphCache>,
    pixel_less_message: Option<i32>,
    pub(super) time_scale: Option<u32>,
    pub(super) drawing_enabled: bool,
    pub(super) settings_loaded: bool,
    pub(super) ruby_font_name: Vec<u16>,
    raw_font_controls: Option<[u32; 5]>,
    cursor_visible: bool,
    cursor_visibility_request: Option<bool>,
}

#[derive(Debug, Default)]
struct FontSelectionCache {
    names: BTreeMap<Vec<u16>, Arc<RequestedFontName>>,
    rankings: BTreeMap<(Option<Arc<str>>, bool, bool), Arc<[usize]>>,
}

#[derive(Debug)]
struct RequestedFontName {
    display: String,
    family: Arc<str>,
    file: String,
}

/// Ranking has at most 64 policies. Keep the character table separately
/// bounded because requested names and message text come from scripts.
#[cfg(any(windows, target_os = "android"))]
#[derive(Debug, Default)]
struct FontFallbackCache {
    ranked: BTreeMap<FallbackPolicy, Vec<usize>>,
    selected: BTreeMap<Vec<u16>, BTreeMap<FallbackCharacter, usize>>,
    selections: usize,
}

#[cfg(any(windows, target_os = "android"))]
impl FontFallbackCache {
    fn remember(&mut self, name: &[u16], key: FallbackCharacter, face: usize) {
        const MAX_SELECTIONS: usize = 4096;
        const MAX_NAME_UNITS: usize = 64;
        if name.len() > MAX_NAME_UNITS {
            return;
        }
        if self.selections == MAX_SELECTIONS {
            self.selected.clear();
            self.selections = 0;
        }
        let selections = self.selected.entry(name.to_vec()).or_default();
        if selections.insert(key, face).is_none() {
            self.selections += 1;
        }
    }
}

#[cfg(any(windows, target_os = "android"))]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct FallbackCharacter {
    charset: u8,
    bold: bool,
    italic: bool,
    character: char,
}

#[cfg(any(windows, target_os = "android"))]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct FallbackPolicy {
    cjk: bool,
    serif: bool,
    mono: bool,
    bold: bool,
    italic: bool,
    japanese_cjk: bool,
}

#[cfg(any(windows, target_os = "android"))]
impl FallbackPolicy {
    fn new(requested_name: &str, key: FallbackCharacter) -> Self {
        let cjk = is_east_asian_message_character(key.character);
        let japanese = key.charset == 128
            || requested_name.contains("gothic")
            || requested_name.contains("mincho")
            || requested_name.contains("ゴシック")
            || requested_name.contains("明朝");
        Self {
            cjk,
            serif: requested_name.contains("mincho")
                || requested_name.contains("明朝")
                || requested_name.contains("serif") && !requested_name.contains("sans"),
            mono: requested_name.contains("mono")
                || requested_name.contains("ｍｓ ゴシック")
                || requested_name == "ms gothic",
            bold: key.bold,
            italic: key.italic,
            japanese_cjk: cjk && japanese,
        }
    }

    fn rank(self, faces: &[Arc<NamedFace>]) -> Vec<usize> {
        let weight = if self.bold { 700 } else { 400 };
        let mut candidates: Vec<_> = faces.iter().enumerate()
            .filter_map(|(index, face)| (!face.last_resort).then_some(index))
            .collect();
        // Keep the earlier stable order when two faces have the same score.
        candidates.sort_by_cached_key(|&index| {
            let face = &faces[index];
            let family = face.face_name.to_ascii_lowercase();
            let japanese_face = family.contains("cjkjp") || family.contains("cjk jp")
                || family.contains("sansjp") || family.contains("serifjp");
            (
                !face.private,
                face.cjk != self.cjk,
                face.serif != self.serif,
                self.mono && !face.monospace,
                face.italic != self.italic,
                (i32::from(face.weight) - weight).abs(),
                self.japanese_cjk && !japanese_face,
            )
        });
        candidates
    }
}

#[derive(Debug)]
enum FontSource {
    Bytes(Arc<Vec<u8>>),
    File(std::path::PathBuf),
}

#[derive(Debug)]
enum GameFontFile {
    Loose {
        path: PathBuf,
        face: OnceLock<std::result::Result<GameFontFace, String>>,
    },
    Archived(std::result::Result<GameFontFace, String>),
}

#[derive(Debug)]
struct GameFontFace {
    font: Arc<FontRasterizer>,
    name: String,
    bold: bool,
    italic: bool,
}

impl GameFontFile {
    fn load_loose(path: &std::path::Path) -> std::result::Result<GameFontFace, String> {
        let face = path.file_name().map_or(&[][..], std::ffi::OsStr::as_encoded_bytes);
        let _load = TextTimer::new(TextStage::FaceLoad).face(face, 0);
        let bytes = shared_font_file(path).map_err(|error| format!("could not be read: {error}"))?;
        GameFontFace::decode(&bytes, &path.to_string_lossy())
    }

    fn prepared_face(&self) -> Option<&std::result::Result<GameFontFace, String>> {
        match self {
            Self::Loose { face, .. } => face.get(),
            Self::Archived(face) => Some(face),
        }
    }

    fn face(&self) -> std::result::Result<&GameFontFace, &String> {
        match self {
            Self::Loose { path, face } => face.get_or_init(|| Self::load_loose(path)),
            Self::Archived(face) => face,
        }.as_ref()
    }
}

impl GameFontFace {
    fn decode(bytes: &Arc<Vec<u8>>, source: &str) -> std::result::Result<Self, String> {
        let offset = if bytes.starts_with(b"ttcf") {
            be32(bytes, 12).unwrap_or(0) as usize
        } else {
            0
        };
        let bold = sfnt_weight(bytes, offset) == Some(700);
        let italic = sfnt_italic(bytes, offset);
        let name = sfnt_face_name(&sfnt_names(bytes, offset)).unwrap_or_else(|| source.to_owned());
        let face = shared_font_face(bytes, 0);
        let font = prepare_font_face(bytes, 0, &face)
            .ok_or_else(|| String::from("could not be decoded: invalid font data"))?;
        Ok(GameFontFace {
            font, name, bold, italic,
        })
    }
}

struct SelectedFont<'a> {
    font: &'a Arc<FontRasterizer>,
    name: &'a str,
    bold: bool,
    italic: bool,
    missing: bool,
}

const MAX_GLYPH_WARMUP: usize = 32;
const MAX_GLYPH_WARMUP_ATOMS: usize = 96;

struct GlyphWarmup {
    font: Weak<FontRasterizer>,
    character: char,
    size: u32,
    bold: bool,
}

impl GlyphWarmup {
    fn remember(batch: &mut Vec<Self>, font: &Arc<FontRasterizer>, character: char, size: u32, bold: bool) {
        if size > 128 || batch.len() >= MAX_GLYPH_WARMUP
            || batch.iter().any(|warmup| {
                warmup.font.as_ptr() == Arc::as_ptr(font) && warmup.character == character
                    && warmup.size == size && warmup.bold == bold
            })
        {
            return;
        }
        batch.push(Self { font: Arc::downgrade(font), character, size, bold });
    }

    fn prepare(batch: Vec<Self>) {
        for glyph in batch {
            if let Some(font) = glyph.font.upgrade() {
                let _ = font.rasterize_styled_shared(glyph.character, glyph.size, glyph.bold, false);
            }
        }
    }
}

fn message_glyph_error(stage: &str, requested: &str, actual: Option<&str>, character: char) -> ScriptError {
    ScriptError::HostCallFailed {
        message: format!(
            "message glyph {stage}: codepoint=U+{:04X} requested_font={requested:?} actual_font={:?}",
            character as u32,
            actual.unwrap_or("<none>"),
        ),
    }
}

fn requested_font_name(configuration: &MessageConfiguration, override_name: Option<&[u16]>) -> String {
    let units = override_name.map_or_else(|| configuration.font_name(), |name| name.to_vec());
    if units.is_empty() {
        return String::from("<default>");
    }
    String::from_utf16_lossy(&units)
}

#[derive(Debug)]
struct NamedFace {
    source: Arc<FontSource>,
    index: u32,
    weight: u16,
    italic: bool,
    last_resort: bool,
    private: bool,
    face_name: String,
    cjk: bool,
    serif: bool,
    monospace: bool,
    cmap: Option<Arc<[u8]>>,
    font: Arc<OnceLock<Option<Arc<FontRasterizer>>>>,
}

impl NamedFace {
    fn select<'a>(&'a self, font: &'a Arc<FontRasterizer>) -> SelectedFont<'a> {
        SelectedFont { font, name: &self.face_name, bold: self.weight == 700, italic: self.italic, missing: false }
    }

    fn get_if_covers(&self, characters: impl IntoIterator<Item = char> + Clone) -> Option<&Arc<FontRasterizer>> {
        if self.font.get().is_none()
            && self.cmap.as_deref().and_then(ttf_parser::cmap::Table::parse).is_some_and(|table| {
                characters.clone().into_iter().any(|character| {
                    // fontdue accepts all raw cmap subtables, including legacy
                    // symbol encodings. Allow the full decoder to resolve hits.
                    !table.subtables.into_iter().any(|subtable| subtable.glyph_index(character as u32).is_some())
                })
            })
        {
            return None;
        }
        self.get().filter(|font| characters.into_iter().all(|character| font.has_character(character)))
    }

    fn get(&self) -> Option<&Arc<FontRasterizer>> {
        if let Some(font) = self.font.get() {
            return font.as_ref();
        }
        let _load = TextTimer::new(TextStage::FaceLoad).face(self.face_name.as_bytes(), self.index);
        let bytes = match self.source.as_ref() {
            FontSource::Bytes(bytes) => Some(Arc::clone(bytes)),
            FontSource::File(path) => shared_font_file(path).ok(),
        };
        let prepared = bytes.and_then(|bytes| {
            let shared = shared_font_face(&bytes, self.index);
            prepare_font_face(&bytes, self.index, &shared)
        });
        let _ = self.font.set(prepared);
        self.font.get()?.as_ref()
    }

}

impl Default for DesktopMessageDevice {
    fn default() -> Self {
        Self {
            fonts: Arc::default(),
            named_fonts: BTreeMap::new(),
            resource_font_files: BTreeMap::new(),
            fallback_faces: Vec::new(),
            localization_font_family: None,
            font_selection: RefCell::default(),
            #[cfg(any(windows, target_os = "android"))]
            fallback_cache: RefCell::default(),
            platform_substitutions: RefCell::new(BTreeSet::new()),
            fonts_loaded: false,
            font_registration_us: 0,
            font_layout_revision: next_font_layout_revision(),
            font_source_versions: Vec::new(),
            fes_font_faces: OnceLock::new(),
            surfaces: BTreeMap::new(),
            composited_glyphs: RefCell::default(),
            pixel_less_message: None,
            time_scale: None,
            drawing_enabled: true,
            settings_loaded: false,
            ruby_font_name: Vec::new(),
            raw_font_controls: None,
            cursor_visible: true,
            cursor_visibility_request: None,
        }
    }
}

#[derive(Debug)]
struct MessageSurface {
    generation: u64,
    upload_slot: Arc<()>,
    visible: Canvas,
    source: Option<Canvas>,
    /// Drawing-context texture: changes only after real full/dirty copies.
    submitted: Canvas,
    projection: RefCell<Option<MessageProjection>>,
    dirty: Option<Rect>,
    /// Local ink bounds and reveal starts survive clock reversal and failures.
    glyphs: BTreeMap<usize, RevealGlyph>,
    reveal_layout: Option<Weak<MessageLayout>>,
    reveal_starts: Vec<Option<i32>>,
    restore_pending: bool,
    /// Restored/reconstructed surfaces may intentionally retain RGB that
    /// differs from the pre-generated source until the next paint call.
    rgb_sync_pending: bool,
}

impl MessageSurface {
    fn submit_full(&mut self) {
        if self.submitted.content_revision() == self.visible.content_revision()
            || self.projection.get_mut().is_some() && self.submitted.pixels() == self.visible.pixels()
        {
            return;
        }
        self.submitted.copy_from_canvas(&self.visible).expect("message surface dimensions match");
        *self.projection.get_mut() = None;
    }

    fn submit_dirty(&mut self, rectangle: Rect) {
        copy_rectangle(&mut self.submitted, &self.visible, rectangle);
        if let Some(projection) = self.projection.get_mut() {
            if projection.source.is_some() {
                add_dirty(&mut projection.source_dirty, Some(rectangle));
            }
            add_dirty(&mut projection.dirty, Some(rectangle));
        }
    }
}

#[derive(Debug)]
struct MessageProjection {
    source: Option<RgbaFrame>,
    source_dirty: Option<Rect>,
    tint: u32,
    shift: [i64; 2],
    frame: RgbaFrame,
    dirty: Option<Rect>,
}

#[derive(Clone, Copy, Debug)]
struct RevealGlyph {
    position: [i32; 2],
    bounds: [i32; 4],
    start: i32,
}

pub(super) struct MessageSurfaceView<'a> {
    pub(super) generation: u64,
    pub(super) visible: &'a Canvas,
    pub(super) source: Option<&'a Canvas>,
    pub(super) submitted: &'a Canvas,
    pub(super) dirty: Option<Rect>,
}

impl DesktopMessageDevice {
    pub(super) fn set_glyph_cache_budget(&mut self, bytes: usize) {
        let cache = self.composited_glyphs.get_mut();
        cache.host_budget = Some(bytes);
        cache.trim(bytes, MAX_GLYPH_CACHE_ENTRIES);
    }

    /// Commit E's already validated, negative-ID FES staging surfaces. Keep
    /// the live font device/cache and ordinary nonnegative message surfaces.
    pub(crate) fn commit_fes_surfaces(&mut self, mut prepared: Self) {
        self.surfaces.retain(|id, _| *id >= 0);
        self.surfaces.append(&mut prepared.surfaces);
    }

    /// Real retained state for the software input device. Native presenters
    /// consume this device's latest visibility request before presenting.
    pub(super) fn show_device_cursor(&mut self, requested: u32) {
        self.cursor_visible = requested != 0;
        self.cursor_visibility_request = Some(self.cursor_visible);
    }

    pub(super) fn device_cursor_visible(&self) -> u32 {
        u32::from(self.cursor_visible)
    }

    pub(super) fn take_cursor_visibility_request(&mut self) -> Option<bool> {
        self.cursor_visibility_request.take()
    }

    pub(super) fn legacy_mask(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        size: u32,
    ) -> Result<GlyphMask> {
        self.mask(
            configuration,
            character,
            size,
            configuration.font_weight() == 700,
            false,
        )
    }

    pub(super) fn paint_panel_mask(
        &self, target: &mut Canvas, glyph: &GlyphMask, size: u32,
        color: u32, shadow_color: u32, effects: GlyphEffects,
    ) -> Result<()> {
        paint_font_glyph(target, glyph, [0; 2], size, color, shadow_color, effects,
            false, Some(&self.composited_glyphs))?;
        Ok(())
    }

    pub(super) fn load_fonts(&mut self, resources: &ResourceIndex) {
        // FES and input hooks call this every frame. The registered fonts are
        // an immutable session snapshot: do not enumerate directories, stat
        // sources, or rebuild generic font arrays on this path.
        if self.fonts_loaded {
            return;
        }
        self.initialize_fonts(resources, super::load_font(resources).into());
    }

    /// Explicit initialization/refresh boundary. Source version checks belong
    /// here, outside the per-frame ensure-loaded path; a new player registers
    /// its own inventory and shared source caches still validate fresh loads.
    pub(super) fn initialize_fonts(&mut self, resources: &ResourceIndex, fonts: Arc<[LoadedFont]>) {
        let names = super::text::resource_font_names(resources).collect();
        let system = system_font_paths();
        let source_versions = font_registration_versions(resources, &names, &system);
        let localization_font_family = resources.resource_router()
            .and_then(|router| router.localization_font_family()).map(str::to_lowercase);
        if self.fonts_loaded && self.localization_font_family == localization_font_family
            && self.font_source_versions == source_versions && self.fonts.len() == fonts.len() && self.fonts.iter().zip(fonts.iter()).all(|(old, new)| {
            old.origin == new.origin && old.index == new.index && Arc::ptr_eq(&old.bytes, &new.bytes)
        }) {
            return;
        }
        let start = std::time::Instant::now();
        if self.fonts_loaded {
            self.named_fonts.clear();
            self.resource_font_files.clear();
            self.fallback_faces.clear();
            self.fes_font_faces.take();
            self.platform_substitutions.get_mut().clear();
            let cache = self.composited_glyphs.get_mut();
            *cache = CompositedGlyphCache { host_budget: cache.host_budget, ..CompositedGlyphCache::default() };
            #[cfg(any(windows, target_os = "android"))]
            { *self.fallback_cache.get_mut() = FontFallbackCache::default(); }
        }
        self.fonts = fonts;
        self.localization_font_family = localization_font_family;
        self.load_font_names(resources, names, &system);
        self.load_game_font_files(resources);
        self.font_source_versions = source_versions;
        self.fonts_loaded = true;
        self.font_registration_us = start.elapsed().as_micros();
        self.font_layout_revision = next_font_layout_revision();
        self.font_selection.get_mut().rankings.clear();
    }

    pub(super) fn font_prewarm_report(&self) -> String {
        let mut seen = BTreeSet::new();
        let bytes: usize = self.fonts.iter().filter(|font| seen.insert(Arc::as_ptr(&font.bytes) as usize))
            .map(|font| font.bytes.len()).sum();
        let ready = self.fonts.iter().filter(|font| font.rasterizer.get().is_some_and(Option::is_some)).count();
        let game_faces = self.fonts.iter().filter(|font| matches!(font.origin.as_ref(), FontOrigin::Resource(_))).count();
        let files_ready = self.resource_font_files.values().filter(|file| file.prepared_face().is_some_and(|face| face.is_ok())).count();
        format!("font_prewarm faces={} ready={ready} game_faces={game_faces} system_faces={} unique_bytes={bytes} filename_ready={files_ready}/{} registration_us={}",
            self.fonts.len(), self.fonts.len() - game_faces, self.resource_font_files.len(), self.font_registration_us)
    }

    /// Explicit face aliases are case-insensitive and remain local to this
    /// device. The caller can use a game's font setting or SFNT metadata.
    pub(super) fn bind_font(&mut self, name: &str, bytes: &[u8], face: u32) -> Result<()> {
        let font = FontRasterizer::from_bytes(bytes, face)
            .map_err(|_| invalid("message named font could not be decoded"))?;
        let cached = OnceLock::new();
        let _ = cached.set(Some(Arc::new(font)));
        let offset = if bytes.starts_with(b"ttcf") {
            be32(bytes, 12 + face as usize * 4).unwrap_or(0) as usize
        } else {
            0
        };
        let names = sfnt_names(bytes, offset);
        let face_name = sfnt_face_name(&names).unwrap_or_else(|| String::from("unnamed SFNT face"));
        let face = Arc::new(NamedFace {
            source: Arc::new(FontSource::Bytes(Arc::new(bytes.to_vec()))),
            index: face,
            weight: sfnt_weight(bytes, offset).unwrap_or(400),
            italic: sfnt_italic(bytes, offset),
            last_resort: sfnt_last_resort(bytes, offset),
            private: true,
            face_name,
            cjk: names
                .iter()
                .any(|name| name.to_ascii_lowercase().contains("cjk")),
            serif: sfnt_serif(bytes, offset),
            monospace: sfnt_monospace(bytes, offset),
            cmap: None,
            font: Arc::new(cached),
        });
        self.named_fonts
            .entry(name.to_lowercase())
            .or_default()
            .push(face.clone());
        self.fallback_faces.push(face);
        self.font_layout_revision = next_font_layout_revision();
        self.font_selection.get_mut().rankings.clear();
        #[cfg(any(windows, target_os = "android"))]
        {
            *self.fallback_cache.get_mut() = FontFallbackCache::default();
        }
        Ok(())
    }

    pub(super) fn has_font_name(&self, name: &str) -> bool {
        self.named_fonts.contains_key(&name.to_lowercase())
    }
    pub(super) fn settings_font_faces(&self) -> Vec<(String, bool)> {
        #[cfg(windows)]
        let candidates = installed_settings_fonts();
        #[cfg(not(windows))]
        let candidates: Vec<_> = self.fallback_faces.iter().filter(|face| !face.last_resort && !face.italic)
            .filter(|face| face.get_if_covers("ABC\u{3042}\u{3044}\u{3046}\u{3048}\u{304a}".chars()).is_some())
            .map(|face| (face.face_name.clone(), face.monospace)).collect();
        let mut seen = BTreeSet::new();
        candidates.into_iter().filter(|(name, _)| !name.starts_with('@') && name.encode_utf16().count() <= 63
            && self.has_font_name(name) && seen.insert(name.to_lowercase())).take(4096).collect()
    }
    pub(super) fn fes_font_faces(&mut self, resources: &ResourceIndex) -> &[String] {
        self.load_fonts(resources);
        self.fes_font_faces.get_or_init(|| {
            self.settings_font_faces().into_iter().map(|(name, _)| name).collect()
        })
    }
    pub(super) fn settings_font_preview(&self, name: &str, bold: bool, sample: &str) -> Result<Canvas> {
        if sample.chars().count() > 512 { return Err(invalid("font preview text exceeds limit")); }
        let configuration = cs2_runtime::message_object::MessageDefaults {
            font_name: name.encode_utf16().collect(), bold, shadow: 0, outline: 0,
            glyph_parameter: Some(128), gradual: false,
        }.configuration(MessageEncoding::Unicode)?;
        let mut canvas = Canvas::new(640, 48).map_err(|_| invalid("font preview allocation failed"))?;
        canvas.clear(Color::WHITE);
        let mut x = 4i32;
        for character in sample.chars() {
            let glyph = self.mask(&configuration, character, 32, bold, false)?;
            canvas.draw_glyph(&glyph, Point::new(x, 4), Color::BLACK, 255, None, None)
                .map_err(|_| invalid("font preview rasterization failed"))?;
            x = x.saturating_add(glyph.advance());
            if x >= 640 { break; }
        }
        Ok(canvas)
    }
    /// [outline, shadow, bold, proportional, fixed], before conversion into
    /// MessageDefaults booleans/glyph parameters.
    pub(super) fn raw_font_controls(&self) -> Option<[u32; 5]> {
        self.raw_font_controls
    }
    /// Configuration adapters that already update defaults/notifications also
    /// publish the same raw values here for subsequent XML/FES reads.
    pub(super) fn set_raw_font_controls(&mut self, controls: [u32; 5]) {
        self.raw_font_controls = Some(controls);
    }

    pub(crate) fn restore_raw_font_controls(&mut self, controls: Option<[u32; 5]>) {
        self.raw_font_controls = controls;
    }
    pub(super) fn font_substitutions(&self) -> Vec<MessageFontSubstitution> {
        self.platform_substitutions
            .borrow()
            .iter()
            .cloned()
            .collect()
    }

    fn load_game_font_files(&mut self, resources: &ResourceIndex) {
        for file in resources.files() {
            let relative = file.relative_path.to_string_lossy().replace('\\', "/");
            let lower = relative.to_ascii_lowercase();
            let indexed_path = resources.root().join(&file.relative_path);
            for (offset, _) in lower.match_indices("font/") {
                if offset != 0 && lower.as_bytes()[offset - 1] != b'/' {
                    continue;
                }
                let Ok(Some(candidate)) = resources.resolve_plain_file(&relative[offset..]) else {
                    continue;
                };
                if let ResourceLocation::File { path } = &candidate.location
                    && *path == indexed_path
                {
                    let face = OnceLock::new();
                    // Eager face preparation, including cached failures, keeps
                    // file-font decoding out of the first message click.
                    if resource_font_filename(&relative) {
                        let _ = face.set(GameFontFile::load_loose(path));
                    }
                    self.resource_font_files.insert(
                        lower[offset + "font/".len()..].to_owned(),
                        GameFontFile::Loose { path: path.clone(), face },
                    );
                    break;
                }
            }
        }
        // The filename backend also accepts game fonts from the mounted font
        // archive. Keep an existing loose font as the explicit override.
        for (name, candidate) in archived_game_fonts(resources) {
            let key = name.replace('\\', "/").to_ascii_lowercase();
            self.resource_font_files.entry(key).or_insert_with(|| {
                let _load = TextTimer::new(TextStage::FaceLoad).face(name.as_bytes(), 0);
                let face = shared_candidate_font(resources, candidate)
                    .map_err(|error| format!("could not be read: {error}"))
                    .and_then(|bytes| GameFontFace::decode(&bytes, name));
                GameFontFile::Archived(face)
            });
        }
    }

    fn load_font_names(&mut self, resources: &ResourceIndex, names: BTreeSet<String>, system: &[PathBuf]) {
        for name in names {
            if let Ok(bytes) = shared_resource_font(resources, &name) {
                let source = Arc::new(FontSource::Bytes(Arc::clone(&bytes)));
                self.register_sfnt(&bytes, source, &FontOrigin::Resource(name));
            }
        }
        // Discovery remains complete; only rasterizer prewarming is limited.
        // Unselected files contribute sparse name/style/cmap metadata rather
        // than whole outline files or eagerly decoded fontdue faces.
        for path in system {
            self.register_system_font_path(path);
        }
    }

    fn register_system_font_path(&mut self, path: &std::path::Path) {
        #[cfg(any(windows, target_os = "android"))]
        {
            let prepared = self.fonts.iter().find_map(|font| match font.origin.as_ref() {
                FontOrigin::System(origin) if origin == path => Some(Arc::clone(&font.bytes)),
                _ => None,
            });
            if let Some(bytes) = prepared {
                self.register_system_sfnt(&bytes, path.to_path_buf());
            } else if let Ok(metadata) = system_font_metadata(path) {
                self.register_system_sfnt(&metadata, path.to_path_buf());
            }
        }
        #[cfg(not(any(windows, target_os = "android")))]
        let _ = path;
    }

    #[cfg(any(windows, target_os = "android"))]
    fn register_system_sfnt(&mut self, bytes: &[u8], path: PathBuf) {
        let origin = FontOrigin::System(path.clone());
        self.register_sfnt(bytes, Arc::new(FontSource::File(path)), &origin);
    }

    fn register_sfnt(&mut self, bytes: &[u8], source: Arc<FontSource>, origin: &FontOrigin) {
        if bytes.len() > FontRasterizer::MAX_FONT_BYTES {
            return;
        }
        self.font_selection.get_mut().rankings.clear();
        #[cfg(any(windows, target_os = "android"))]
        {
            *self.fallback_cache.get_mut() = FontFallbackCache::default();
        }
        let count = if bytes.starts_with(b"ttcf") {
            be32(bytes, 8).unwrap_or(0).min(64)
        } else {
            1
        };
        let mut cmaps = BTreeMap::<(usize, usize), Arc<[u8]>>::new();
        for face in 0..count {
            let offset = if bytes.starts_with(b"ttcf") {
                let Some(offset) = be32(bytes, 12 + face as usize * 4) else {
                    continue;
                };
                offset as usize
            } else {
                0
            };
            let aliases = sfnt_names(bytes, offset);
            let Some(face_name) = sfnt_face_name(&aliases) else {
                continue;
            };
            let weight = sfnt_weight(bytes, offset).unwrap_or(400);
            let cjk = aliases.iter().any(|name| {
                let name = name.to_ascii_lowercase();
                name.contains("cjk")
                    || name.contains("sansjp")
                    || name.contains("serifjp")
                    || name.contains("sanssc")
                    || name.contains("serifsc")
                    || name.contains("sanstc")
                    || name.contains("seriftc")
                    || name.contains("microsoft yahei")
                    || name.contains("simsun")
                    || name.contains("simhei")
                    || name.contains("droidsansfallback")
            });
            let serif = sfnt_serif(bytes, offset)
                || aliases.iter().any(|name| {
                    let name = name.to_lowercase();
                    name.contains("mincho")
                        || name.contains("明朝")
                        || name.contains("serif") && !name.contains("sans")
                });
            let cached = self.fonts.iter().find(|loaded| {
                loaded.origin.as_ref() == origin && loaded.index == face
            }).map_or_else(|| match source.as_ref() {
                FontSource::Bytes(bytes) => shared_font_face(bytes, face),
                FontSource::File(_) => Arc::new(OnceLock::new()),
            }, |loaded| Arc::clone(&loaded.rasterizer));
            let cmap = if cached.get().is_none() {
                ttf_parser::RawFace::parse(bytes, face).ok()
                    .and_then(|raw| raw.table(ttf_parser::Tag::from_bytes(b"cmap")))
                    .filter(|table| table.len() <= 1024 * 1024)
                    .map(|table| Arc::clone(cmaps.entry((table.as_ptr() as usize, table.len()))
                        .or_insert_with(|| Arc::from(table))))
            } else {
                None
            };
            let font = Arc::new(NamedFace {
                source: source.clone(),
                index: face,
                weight,
                italic: sfnt_italic(bytes, offset),
                last_resort: sfnt_last_resort(bytes, offset),
                private: matches!(source.as_ref(), FontSource::Bytes(_)),
                face_name,
                cjk,
                serif,
                monospace: sfnt_monospace(bytes, offset),
                cmap,
                font: cached,
            });
            self.fallback_faces.push(font.clone());
            for name in aliases {
                let fonts = self.named_fonts.entry(name.to_lowercase()).or_default();
                // Keep every real style in discovery order; selection sorts
                // private resources and requested style without losing faces.
                fonts.push(font.clone());
            }
        }
    }

    pub(super) fn surface(&self, id: i32) -> Option<MessageSurfaceView<'_>> {
        self.surfaces.get(&id).map(|surface| MessageSurfaceView {
            generation: surface.generation,
            visible: &surface.visible,
            source: surface.source.as_ref(),
            submitted: &surface.submitted,
            dirty: surface.dirty,
        })
    }

    /// Immutable submitted texture shared by the FES bank and its list layer.
    pub(super) fn projection_frame(&self, id: i32, tint: u32) -> cs2_renderer::Result<Option<RgbaFrame>> {
        self.projection_frame_shifted(id, tint, [0; 2])
    }

    pub(super) fn projection_frame_shifted(
        &self, id: i32, tint: u32, shift: [i64; 2],
    ) -> cs2_renderer::Result<Option<RgbaFrame>> {
        let Some(surface) = self.surfaces.get(&id) else { return Ok(None); };
        let mut projection = surface.projection.borrow_mut();
        if projection.is_none() {
            let source = RgbaFrame::from_rgba8(
                surface.submitted.width(), surface.submitted.height(), surface.submitted.pixels().to_vec(),
            )?.with_upload_slot(Arc::clone(&surface.upload_slot));
            *projection = Some(MessageProjection {
                source: None, source_dirty: None, tint: u32::MAX, shift: [0; 2],
                frame: source, dirty: None,
            });
        }
        let cached = projection.as_mut().ok_or_else(|| RendererError::Decode {
            message: "message projection cache was not initialized".into(),
        })?;
        if cached.tint == tint && cached.shift == shift {
            if let Some(dirty) = cached.dirty {
                if let Some((rectangle, mut rgba)) = message_projection_region(&surface.submitted, dirty, shift) {
                    if tint != u32::MAX {
                        tint_message_rgba(&mut rgba, tint);
                    }
                    cached.frame.replace_region_rgba_mut(rectangle, &rgba)?;
                }
                cached.dirty = None;
            }
            return Ok(Some(cached.frame.clone()));
        }
        if tint == u32::MAX && shift == [0; 2] {
            if let Some(mut source) = cached.source.take() {
                if let Some(dirty) = cached.source_dirty {
                    if let Some((rectangle, rgba)) = message_projection_region(&surface.submitted, dirty, [0; 2]) {
                        if let Err(error) = source.replace_region_rgba_mut(rectangle, &rgba) {
                            cached.source = Some(source);
                            return Err(error);
                        }
                    }
                    cached.source_dirty = None;
                }
                cached.tint = u32::MAX;
                cached.shift = [0; 2];
                cached.frame = source;
                cached.dirty = None;
                return Ok(Some(cached.frame.clone()));
            }
            let source = RgbaFrame::from_rgba8(
                surface.submitted.width(), surface.submitted.height(), surface.submitted.pixels().to_vec(),
            )?.with_upload_slot(Arc::clone(&surface.upload_slot));
            cached.source_dirty = None;
            cached.tint = u32::MAX;
            cached.shift = [0; 2];
            cached.frame = source;
            cached.dirty = None;
            return Ok(Some(cached.frame.clone()));
        }
        if let Some(source) = cached.source.as_mut() {
            if let Some(dirty) = cached.source_dirty {
                if let Some((rectangle, rgba)) = message_projection_region(&surface.submitted, dirty, [0; 2]) {
                    source.replace_region_rgba_mut(rectangle, &rgba)?;
                }
                cached.source_dirty = None;
            }
        } else if let Some(dirty) = cached.dirty {
            if let Some((rectangle, rgba)) = message_projection_region(&surface.submitted, dirty, [0; 2]) {
                cached.frame.replace_region_rgba_mut(rectangle, &rgba)?;
            }
            cached.dirty = None;
        }
        let source_ref = cached.source.as_ref().unwrap_or(&cached.frame);
        let mut frame = if tint == u32::MAX {
            source_ref.clone()
        } else {
            let mut pixels = source_ref.pixels().to_vec();
            tint_message_rgba(&mut pixels, tint);
            RgbaFrame::from_rgba8(source_ref.width(), source_ref.height(), pixels)?
        };
        if shift != [0; 2] {
            frame = shift_message_texture(&frame, shift)?;
        }
        let frame = frame.with_upload_slot(Arc::clone(&surface.upload_slot));
        let previous = std::mem::replace(&mut cached.frame, frame);
        if cached.source.is_none() {
            cached.source = Some(previous);
        }
        cached.tint = tint;
        cached.shift = shift;
        cached.dirty = None;
        Ok(Some(cached.frame.clone()))
    }

    pub(super) fn snapshot_pixels(&self, id: i32) -> Option<MessagePixelSnapshot> {
        self.surfaces.get(&id).map(|surface| MessagePixelSnapshot {
            version: 1,
            object_id: id,
            surface_generation: surface.generation,
            size: [surface.visible.width(), surface.visible.height()],
            visible_rgba: surface.visible.pixels().to_vec(),
            source_rgba: surface
                .source
                .as_ref()
                .map(|source| source.pixels().to_vec()),
            submitted_rgba: surface.submitted.pixels().to_vec(),
            dirty: surface
                .dirty
                .map(|rect| [rect.x, rect.y, rect.width as i32, rect.height as i32]),
            glyphs: surface
                .glyphs
                .iter()
                .map(|(&index, glyph)| (index, glyph.position, glyph.bounds, glyph.start))
                .collect(),
        })
    }

    pub(super) fn restore_pixels(
        &mut self,
        object: &MessageObject,
        snapshot: MessagePixelSnapshot,
    ) -> Result<()> {
        let configuration = object
            .configuration()
            .ok_or_else(|| invalid("message pixel restore requires a configured object"))?;
        if snapshot.version != 1
            || snapshot.object_id != object.id()
            || snapshot.size != configuration.size()
            || snapshot.source_rgba.is_some() != (configuration.reveal_width() != 0)
        {
            return Err(invalid(
                "message pixel snapshot identity, size, or mode differs",
            ));
        }
        let [width, height] = snapshot.size;
        let mut glyphs = BTreeMap::new();
        for (index, position, bounds, start) in snapshot.glyphs {
            if index >= object.glyph_states().len() || glyphs.contains_key(&index) {
                return Err(invalid(
                    "message pixel snapshot glyph index is invalid or repeated",
                ));
            }
            glyphs.insert(
                index,
                RevealGlyph {
                    position,
                    bounds,
                    start,
                },
            );
        }
        if object
            .glyph_states()
            .iter()
            .enumerate()
            .any(|(index, state)| {
                *state == MessageGlyphState::Revealing && !glyphs.contains_key(&index)
            })
        {
            return Err(invalid(
                "message pixel snapshot omitted a revealing glyph's bounds",
            ));
        }
        let dirty = snapshot
            .dirty
            .map(|bounds| {
                if bounds[0] < 0
                    || bounds[1] < 0
                    || bounds[2] <= 0
                    || bounds[3] <= 0
                    || i64::from(bounds[0]) + i64::from(bounds[2]) > i64::from(width)
                    || i64::from(bounds[1]) + i64::from(bounds[3]) > i64::from(height)
                {
                    return Err(invalid("message pixel snapshot dirty rectangle is invalid"));
                }
                Ok(Rect::new(
                    bounds[0],
                    bounds[1],
                    bounds[2] as u32,
                    bounds[3] as u32,
                ))
            })
            .transpose()?;
        self.ensure_surface(object, configuration)?;
        let canvas = |pixels| {
            Canvas::from_rgba8(width, height, pixels)
                .map_err(|_| invalid("message pixel snapshot RGBA capacity is invalid"))
        };
        let surface = MessageSurface {
            generation: object.surface_generation(),
            upload_slot: Arc::new(()),
            visible: canvas(snapshot.visible_rgba)?,
            source: snapshot.source_rgba.map(canvas).transpose()?,
            submitted: canvas(snapshot.submitted_rgba)?,
            projection: RefCell::default(),
            dirty,
            glyphs,
            reveal_layout: None,
            reveal_starts: Vec::new(),
            restore_pending: false,
            rgb_sync_pending: true,
        };
        self.surfaces.insert(object.id(), surface);
        Ok(())
    }

    pub(super) fn release(&mut self, id: i32) {
        self.surfaces.remove(&id);
    }

    pub(super) fn without_message_pixels<T>(
        &mut self,
        id: i32,
        update: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = self.pixel_less_message.replace(id);
        self.release(id);
        let result = update(self);
        self.pixel_less_message = previous;
        result
    }

    /// Clear/recreate also affect inactive objects, so frame/render integration
    /// must synchronize every retained object, not only active playback.
    pub(super) fn sync_object(&mut self, object: &MessageObject) -> Result<()> {
        let Some(configuration) = object.configuration() else {
            self.release(object.id());
            return Ok(());
        };
        self.ensure_surface(object, configuration)?;
        #[cfg(not(target_os = "android"))]
        if object.active() && object.reveal_trace_enabled() && !object.source().is_empty() {
            eprintln!(
                "message-reveal sync id={} gen={} playback={}",
                object.id(), object.surface_generation(), object.playback_time(),
            );
        }
        Ok(())
    }

    fn ensure_surface(
        &mut self,
        object: &MessageObject,
        configuration: &MessageConfiguration,
    ) -> Result<()> {
        if self
            .surfaces
            .get(&object.id())
            .is_some_and(|surface| surface.generation == object.surface_generation())
        {
            return Ok(());
        }
        if object.surface_change() == MessageSurfaceChange::Clear {
            if let Some(surface) = self.surfaces.get_mut(&object.id()) {
                surface.visible.clear(Color::rgba(0, 0, 0, 0));
                if let Some(source) = &mut surface.source {
                    source.clear(Color::rgba(0, 0, 0, 0));
                }
                surface.glyphs.clear();
                surface.restore_pending = false;
                surface.rgb_sync_pending = false;
                surface.generation = object.surface_generation();
                // clear() neither creates nor discards a dirty rectangle.
                // A drawing-context texture changes only on actual submission.
                return Ok(());
            }
        }
        let [width, height] = configuration.size();
        if width == 0 || height == 0 {
            return Err(message_surface_error(
                width,
                height,
                RendererError::InvalidDimensions { width, height },
            ));
        }
        let length = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| message_surface_error(width, height, RendererError::ScaledDimensionsOverflow))?;
        if length > MAX_SURFACE_BYTES {
            return Err(invalid("message surface exceeds 64 MiB"));
        }
        let copies = if configuration.reveal_width() == 0 {
            2
        } else {
            3
        };
        let other = self
            .surfaces
            .iter()
            .filter(|(id, _)| **id != object.id())
            .map(|(_, surface)| {
                surface.visible.pixels().len()
                    + surface.submitted.pixels().len()
                    + surface
                        .source
                        .as_ref()
                        .map_or(0, |source| source.pixels().len())
            })
            .sum::<usize>();
        if length.saturating_mul(copies).saturating_add(other) > MAX_DEVICE_BYTES {
            return Err(invalid("message device surfaces exceed 256 MiB"));
        }
        let canvas = || {
            Canvas::new(width, height).map_err(|error| message_surface_error(width, height, error))
        };
        let source = if configuration.reveal_width() != 0 {
            Some(canvas()?)
        } else {
            None
        };
        self.surfaces.insert(
            object.id(),
            MessageSurface {
                generation: object.surface_generation(),
                upload_slot: Arc::new(()),
                visible: canvas()?,
                source,
                submitted: canvas()?,
                projection: RefCell::default(),
                dirty: None,
                glyphs: BTreeMap::new(),
                reveal_layout: None,
                reveal_starts: Vec::new(),
                restore_pending: object
                    .glyph_states()
                    .iter()
                    .any(|state| *state != MessageGlyphState::Hidden),
                rgb_sync_pending: false,
            },
        );
        Ok(())
    }

    fn requested_font_name(&self, units: &[u16], invalid_name: &'static str) -> Result<Arc<RequestedFontName>> {
        let mut cache = self.font_selection.borrow_mut();
        if let Some(name) = cache.names.get(units) {
            return Ok(Arc::clone(name));
        }
        let display = String::from_utf16(units).map_err(|_| invalid(invalid_name))?;
        let name = Arc::new(RequestedFontName {
            family: Arc::from(display.to_lowercase()),
            file: display.replace('\\', "/").to_ascii_lowercase(),
            display,
        });
        if units.len() <= 64 {
            if cache.names.len() >= 128 { cache.names.clear(); }
            cache.names.insert(units.to_vec(), Arc::clone(&name));
        }
        Ok(name)
    }

    fn rank_requested_faces(
        &self, name: Option<&Arc<str>>, faces: &[Arc<NamedFace>], bold: bool, italic: bool,
    ) -> Arc<[usize]> {
        let key = (name.cloned(), bold, italic);
        let mut cache = self.font_selection.borrow_mut();
        if let Some(order) = cache.rankings.get(&key) {
            return Arc::clone(order);
        }
        let weight = if bold { 700 } else { 400 };
        let mut order = faces.iter().enumerate().filter_map(|(index, face)|
            (!face.last_resort).then_some(index)).collect::<Vec<_>>();
        order.sort_by_key(|&index| {
            let face = &faces[index];
            (!face.private, face.italic != italic, face.weight.abs_diff(weight))
        });
        let order: Arc<[usize]> = order.into();
        if name.is_none_or(|name| name.len() <= 256) {
            if cache.rankings.len() >= 512 { cache.rankings.clear(); }
            cache.rankings.insert(key, Arc::clone(&order));
        }
        order
    }

    fn font(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        bold: bool,
        italic: bool,
        override_name: Option<&[u16]>,
    ) -> Result<SelectedFont<'_>> {
        let _select = TextTimer::new(TextStage::FontSelect);
        let allow_missing_glyph = !character.is_control() && character != ' ';
        let owned_units;
        let units = if let Some(name) = override_name { name } else {
            owned_units = configuration.font_name();
            owned_units.as_slice()
        };
        if configuration.font_backend() != 0 {
            let requested = self.requested_font_name(units, "message font filename has an isolated UTF-16 surrogate")?;
            let name = &requested.display;
            let key = &requested.file;
            let file = self.resource_font_files.get(key).or_else(|| {
                if std::path::Path::new(key).extension().is_some() {
                    return None;
                }
                // A bare font name may refer to a uniquely named game font file.
                let mut matches = ["ttf", "ttc", "otf"].into_iter().filter_map(|extension| {
                    self.resource_font_files.get(&format!("{key}.{extension}"))
                });
                let file = matches.next()?;
                matches.next().is_none().then_some(file)
            }).ok_or_else(|| ScriptError::HostCallFailed {
                message: format!("message font resource font/{name} not found for U+{:04X}; actual_font=none", character as u32),
            })?;
            let face = file.face().map_err(|error| {
                message_glyph_error(error, name, None, character)
            })?;
            let missing = !face.font.has_character(character);
            if missing && !allow_missing_glyph {
                return Err(message_glyph_error("not covered", name, Some(&face.name), character));
            }
            return Ok(SelectedFont {
                font: &face.font, name: &face.name, bold: face.bold, italic: face.italic, missing,
            });
        }
        // The extra DWORD is a Windows character-set selector in its LOW
        // byte, not a glyph-size multiplier or a strict zero/one flag.
        // Text is already Unicode; recognized selectors affect font selection
        // only and never reinterpret a decoded character's bytes.
        if !matches!(
            configuration.glyph_parameter() as u8,
            0 | 1
                | 2
                | 77
                | 128
                | 129
                | 130
                | 134
                | 136
                | 161
                | 162
                | 163
                | 177
                | 178
                | 186
                | 204
                | 222
                | 238
                | 255
        ) {
            return Err(invalid(
                "message font extra parameter contains an unknown Windows character set",
            ));
        }
        if let Some(fonts) = self.localization_font_family.as_ref().and_then(|family| self.named_fonts.get(family))
            && let Some((face, font)) = fonts.iter().filter(|face| face.private && !face.last_resort)
                .filter_map(|face| face.get_if_covers([character]).map(|font| (face, font)))
                .min_by_key(|(face, _)| (face.italic != italic, face.weight.abs_diff(if bold { 700 } else { 400 })))
        {
            return Ok(face.select(font));
        }
        if units.is_empty() {
            let ranking = self.rank_requested_faces(None, &self.fallback_faces, bold, italic);
            let candidates = ranking.iter().map(|&index| &self.fallback_faces[index]);
            for face in candidates.clone() {
                if let Some(font) = face.get_if_covers([character]) {
                    return Ok(face.select(font));
                }
            }
            // Font data without usable SFNT names can still be a valid
            // explicitly loaded glyph source.
            if self.fallback_faces.is_empty() {
                if let Some((face, font)) = self.fonts.iter()
                    .find_map(|face| face.for_character(character).map(|font| (face, font)))
                {
                    return Ok(SelectedFont { font, name: face.origin.name(), bold: false, italic: false, missing: false });
                }
                if allow_missing_glyph && let Some((face, font)) = self.fonts.iter()
                    .find_map(|face| face.rasterizer().map(|font| (face, font)))
                {
                    return Ok(SelectedFont { font, name: face.origin.name(), bold: false, italic: false, missing: true });
                }
            }
            if allow_missing_glyph
                && let Some((face, font)) = candidates.into_iter().find_map(|face| face.get().map(|font| (face, font)))
            {
                return Ok(SelectedFont { missing: true, ..face.select(font) });
            }
            return Err(message_glyph_error("no covering font", "<default>", None, character));
        }
        let requested = self.requested_font_name(units, "message font name has an isolated UTF-16 surrogate")?;
        let name = &requested.display;
        if name.starts_with('@') {
            return Err(invalid("vertical message font is unsupported"));
        }
        let fonts = self.named_fonts.get(requested.family.as_ref()).map_or(&[][..], Vec::as_slice);
        let ranking = self.rank_requested_faces(Some(&requested.family), fonts, bold, italic);
        let candidates = ranking.iter().map(|&index| &fonts[index]);
        for face in candidates.clone() {
            if let Some(font) = face.get_if_covers([character]) {
                return Ok(face.select(font));
            }
        }
        #[cfg(any(windows, target_os = "android"))]
        if let Some(selected) = self.platform_substitute(units, &requested.family, configuration, character, bold, italic) {
            return Ok(selected);
        }
        // Render the face's normal glyph zero after every covering face
        // has been tried. The original character remains in the message.
        if allow_missing_glyph {
            if let Some((face, font)) = candidates.clone().find_map(|face| face.get().map(|font| (face, font))) {
                return Ok(SelectedFont { missing: true, ..face.select(font) });
            }
            #[cfg(any(windows, target_os = "android"))]
            if let Some(selected) = self.platform_substitute(units, &requested.family, configuration, ' ', bold, italic) {
                return Ok(SelectedFont { missing: true, ..selected });
            }
        }
        Err(message_glyph_error(
            "no covering font", name, candidates.into_iter().next().map(|face| face.face_name.as_str()), character,
        ))
    }

    #[cfg(any(windows, target_os = "android"))]
    fn platform_substitute(
        &self,
        requested: &[u16],
        requested_family: &str,
        configuration: &MessageConfiguration,
        character: char,
        bold: bool,
        italic: bool,
    ) -> Option<SelectedFont<'_>> {
        let _fallback = TextTimer::new(TextStage::FontFallback);
        let key = FallbackCharacter {
            charset: configuration.glyph_parameter() as u8,
            bold, italic, character,
        };
        let cached = self.fallback_cache.borrow().selected.get(requested)
            .and_then(|selections| selections.get(&key)).copied();
        if let Some(index) = cached && let Some(font) = self.fallback_faces[index].get_if_covers([character]) {
            let face = &self.fallback_faces[index];
            text_fallback_event(TextFallbackEvent::SelectionHit);
            return Some(face.select(font));
        }

        let policy = FallbackPolicy::new(requested_family, key);
        let selected = {
            use std::collections::btree_map::Entry;
            let mut cache = self.fallback_cache.borrow_mut();
            let candidates = match cache.ranked.entry(policy) {
                Entry::Occupied(entry) => {
                    text_fallback_event(TextFallbackEvent::RankHit);
                    entry.into_mut()
                }
                Entry::Vacant(entry) => {
                    text_fallback_event(TextFallbackEvent::RankBuild);
                    entry.insert(policy.rank(&self.fallback_faces))
                }
            };
            candidates.iter().find_map(|&index| {
                self.fallback_faces[index].get_if_covers([character]).map(|font| (index, font))
            })
        };
        if let Some((index, font)) = selected {
            let face = &self.fallback_faces[index];
            let mut substitutions = self.platform_substitutions.borrow_mut();
            // A successful cache entry has already had its one chance to
            // enter the existing append-only, chronologically capped report.
            if substitutions.len() < 256 {
                let source = match face.source.as_ref() {
                    FontSource::File(path) => path.to_string_lossy().into_owned(),
                    FontSource::Bytes(_) => String::from("private SFNT bytes"),
                };
                substitutions.insert(MessageFontSubstitution {
                    requested_name: requested.to_vec(),
                    selected_name: face.face_name.clone(),
                    source,
                    collection_index: face.index,
                    weight: face.weight,
                    italic: face.italic,
                    synthesized_bold: bold && face.weight != 700,
                    synthesized_italic: italic && !face.italic,
                });
            }
            self.fallback_cache.borrow_mut().remember(requested, key, index);
            return Some(face.select(font));
        }
        None
    }

    fn measure(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        height: i32,
    ) -> Result<i32> {
        self.measure_for_layout(configuration, character, height, None)
    }

    fn measure_for_layout(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        height: i32,
        warmup: Option<&mut Vec<GlyphWarmup>>,
    ) -> Result<i32> {
        let size = message_font_size(height)?;
        if size == 0 {
            return Ok(0);
        }
        if ansi_record_separator(configuration, character) {
            // GetTextExtentPoint32A gives 0 for byte 0x1e. In fixed-width
            // mode the original single-byte branch applies a half-cell minimum.
            return Ok(if configuration.measure_parameter() == 0 {
                0
            } else {
                height / 2 + i32::from(height % 2 > 0)
            });
        }
        let bold = configuration.font_weight() == 700;
        let selected = self.font(configuration, character, bold, false, None)?;
        let _measure = TextTimer::new(TextStage::GlyphMeasure);
        let bold = bold && !selected.bold;
        let measured = if selected.missing {
            selected.font.measure_styled_missing_glyph(size, bold, false)
        } else {
            selected.font.measure_styled(character, size, bold, false)
        }.map_err(|error| message_glyph_error(
                &format!("measurement failed: {error}"),
                &requested_font_name(configuration, None), Some(selected.name), character,
            ))?;
        if let Some(warmup) = warmup && !selected.missing {
            GlyphWarmup::remember(warmup, selected.font, character, size, bold);
        }
        if configuration.measure_parameter() == 0 {
            return Ok(measured);
        }
        let mut buffer = [0; 4];
        let (bytes, _, errors) = encoding_rs::SHIFT_JIS.encode(character.encode_utf8(&mut buffer));
        let fixed = if !errors && bytes.len() == 2 {
            height
        } else {
            height / 2 + i32::from(height % 2 > 0)
        };
        Ok(measured.max(fixed))
    }

    fn measure_inline_image(&self, configuration: &MessageConfiguration, height: i32) -> Result<i32> {
        let size = message_font_size(height)?;
        if size == 0 {
            return Ok(0);
        }
        let bold = configuration.font_weight() == 700;
        // Original ui measures code ten through the ordinary selected font,
        // independently of the decoded image's width. SFNT's actual cmap (or
        // glyph zero) supplies this metric even when LF has no visible glyph.
        let SelectedFont { font, bold: selected_bold, .. } =
            self.font(configuration, ' ', bold, false, None)?;
        let _measure = TextTimer::new(TextStage::GlyphMeasure);
        let measured = if font.has_character('\n') {
            font.measure_styled('\n', size, bold && !selected_bold, false)
                .map_err(|_| invalid("inline image control metric failed"))?
        } else {
            if !self.fallback_faces.iter().any(|face| {
                    face.font
                        .get()
                        .and_then(Option::as_ref)
                        .is_some_and(|loaded| Arc::ptr_eq(loaded, font))
            }) {
                return Err(invalid("inline image selected font has no retained SFNT source"));
            }
            let advance = font.missing_glyph_advance(size).round();
            if !advance.is_finite()
                || f64::from(advance) > f64::from(i32::MAX)
                || advance < i32::MIN as f32
            {
                return Err(invalid("inline image font metric is outside i32"));
            }
            (advance as i32).saturating_add((bold && !selected_bold) as i32)
        };
        Ok(if configuration.measure_parameter() == 0 {
            measured
        } else {
            measured.max(height / 2 + i32::from(height % 2 > 0))
        })
    }

    fn mask(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        size: u32,
        bold: bool,
        italic: bool,
    ) -> Result<GlyphMask> {
        self.mask_with_name(configuration, character, size, bold, italic, None)
    }

    fn mask_with_name(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        size: u32,
        bold: bool,
        italic: bool,
        override_name: Option<&[u16]>,
    ) -> Result<GlyphMask> {
        let glyph = self.rasterize_mask(configuration, character, size, bold, italic, override_name)?;
        if configuration.font_weight() != 700 {
            return Ok(glyph);
        }
        let alpha = glyph.alpha().iter().map(|&alpha| alpha.saturating_mul(2)).collect();
        GlyphMask::from_alpha_with_metrics(glyph.width(), glyph.height(), alpha, glyph.metrics())
            .map_err(|_| invalid("message doubled coverage construction failed"))
    }

    fn rasterize_mask(
        &self,
        configuration: &MessageConfiguration,
        character: char,
        size: u32,
        bold: bool,
        italic: bool,
        override_name: Option<&[u16]>,
    ) -> Result<GlyphMask> {
        if size == 0 {
            return GlyphMask::from_alpha_with_metrics(0, 0, Vec::new(), GlyphMetrics::default())
                .map_err(|_| invalid("empty message glyph construction failed"));
        }
        let record_separator = ansi_record_separator(configuration, character);
        let font_character = if record_separator { ' ' } else { character };
        let selected = self.font(configuration, font_character, bold, italic, override_name)?;
        let _raster = TextTimer::new(TextStage::GlyphRaster);
        let bold = bold && !selected.bold;
        let italic = italic && !selected.italic;
        let glyph = if record_separator || selected.missing {
            selected.font.rasterize_missing_glyph(size, bold, italic)
        } else {
            selected.font.rasterize_styled(character, size, bold, italic)
        };
        glyph.map_err(|error| message_glyph_error(
            &format!("rasterization failed: {error}"),
            &requested_font_name(configuration, override_name), Some(selected.name), character,
        ))
    }

    fn paint_entry(
        &self,
        target: &mut Canvas,
        request: &MessageRenderRequest<'_>,
        index: usize,
    ) -> Result<[i32; 4]> {
        let entry = &request.layout.entries[index];
        let atom = entry
            .atom
            .and_then(|index| request.object.atoms().get(index))
            .ok_or_else(|| invalid("message painter entry has no source atom"))?;
        if let Some(frame_id) = atom.inline_image {
            let Some(source) = request.object.inline_image_source() else {
                return Ok([0; 4]);
            };
            let frame = {
                let _decode = TextTimer::new(TextStage::DecodeInline);
                decode_inline_image(source, frame_id)?
            };
            let Some(frame) = frame else {
                return Ok([0; 4]);
            };
            let width = i32::try_from(frame.width())
                .map_err(|_| invalid("inline image width exceeds i32"))?;
            let height = i32::try_from(frame.height())
                .map_err(|_| invalid("inline image height exceeds i32"))?;
            let [x, y] = entry.position;
            target
                .draw_frame(&frame, &ImageDrawOptions::new(Point::new(x, y)))
                .map_err(|_| invalid("inline message image pixel composition failed"))?;
            return Ok([0, 0, width, height]);
        }
        let MessageAtomKind::Glyph {
            character,
            encoding,
            style,
            ruby,
            ..
        } = &atom.kind
        else {
            return Err(invalid(
                "message painter was asked to rasterize a control record",
            ));
        };
        // Off-surface records still become complete, without querying fonts.
        let [x, y] = entry.position;
        if i64::from(x) + 128 <= 0
            || i64::from(y) + 128 <= 0
            || i64::from(x) >= i64::from(target.width())
            || i64::from(y) >= i64::from(target.height())
        {
            return Ok([0; 4]);
        }
        let height = if *ruby {
            style.ruby_size
        } else {
            style.text_size
        } as i32;
        let size = message_font_size(height)?;
        let tail = if request.configuration.encoding() == MessageEncoding::Cp932 {
            0xc4
        } else {
            0x104
        };
        let effects = GlyphEffects {
            outline: request.configuration.word(tail + 8)? != 0,
            shadow: request.configuration.word(tail + 4)? != 0,
            shadow_offset: [1, 1],
        };
        match request.object.user_glyph(*character, *encoding) {
            Some(None) => Ok([0; 4]),
            Some(Some(mapped)) => {
                paint_message_user_glyph(target, mapped, [x, y], size, style.shadow_color, effects)
            }
            None => {
                let name = request.object.atom_font_name(entry.atom.unwrap());
                let glyph = self.rasterize_mask(
                    request.configuration,
                    *character,
                    size,
                    style.bold,
                    style.italic,
                    (!name.is_empty()).then_some(name),
                )?;
                let color = if *ruby {
                    style.ruby_color
                } else {
                    style.text_color
                };
                paint_font_glyph(
                    target,
                    &glyph,
                    [x, y],
                    size,
                    color,
                    style.shadow_color,
                    effects,
                    request.configuration.font_weight() == 700,
                    Some(&self.composited_glyphs),
                )
            }
        }
    }
}

impl MessageBackend for DesktopMessageDevice {
    fn layout_revision(&self) -> Option<u64> {
        Some(self.font_layout_revision)
    }

    fn layout(
        &mut self,
        configuration: &MessageConfiguration,
        atoms: &[MessageAtom],
        previous: Option<&MessageLayout>,
    ) -> Result<MessageLayout> {
        layout_atoms(
            self,
            configuration,
            atoms,
            previous,
            &MessageBreakCharacters::for_encoding(configuration.encoding()),
        )
    }

    fn layout_with_break_characters(
        &mut self,
        configuration: &MessageConfiguration,
        atoms: &[MessageAtom],
        previous: Option<&MessageLayout>,
        characters: &MessageBreakCharacters,
    ) -> Result<MessageLayout> {
        layout_atoms(self, configuration, atoms, previous, characters)
    }

    fn redraw_message(&mut self, object: &MessageObject) -> Result<bool> {
        let Some(configuration) = object.configuration() else {
            return Ok(false);
        };
        self.ensure_surface(object, configuration)?;
        let mut surface = self
            .surfaces
            .remove(&object.id())
            .ok_or_else(|| invalid("message redraw has no allocated surface"))?;
        surface.visible.clear(Color::rgba(0, 0, 0, 0));
        if let Some(source) = &mut surface.source {
            source.clear(Color::rgba(0, 0, 0, 0));
        }
        surface.rgb_sync_pending = surface.source.is_some();
        let empty = MessageLayout::default();
        let layout = object.layout().unwrap_or(&empty);
        let request = MessageRenderRequest {
            object,
            configuration,
            layout,
            prepare: &[],
            process: &[],
            reveal_phase: None,
            force: false,
            copy: MessageCopy::Full,
            surface_generation: object.surface_generation(),
        };
        let result = (|| {
            for (index, state) in object.glyph_states().iter().enumerate() {
                if *state == MessageGlyphState::Complete {
                    self.paint_entry(&mut surface.visible, &request, index)?;
                }
            }
            surface.dirty = Some(Rect::new(
                0,
                0,
                surface.visible.width(),
                surface.visible.height(),
            ));
            let submit = configuration.ordinary_submit() && self.drawing_enabled;
            if submit {
                surface.submit_full();
                surface.dirty = None;
            }
            surface.restore_pending = false;
            Ok(submit)
        })();
        self.surfaces.insert(object.id(), surface);
        result
    }

    fn clear_message(&mut self, object: &MessageObject) -> Result<()> {
        let Some(configuration) = object.configuration() else {
            return Ok(());
        };
        self.ensure_surface(object, configuration)?;
        let surface = self
            .surfaces
            .get_mut(&object.id())
            .ok_or_else(|| invalid("message clear has no allocated surface"))?;
        surface.visible.clear(Color::rgba(0, 0, 0, 0));
        if let Some(source) = &mut surface.source {
            source.clear(Color::rgba(0, 0, 0, 0));
        }
        if configuration.ordinary_submit() && self.drawing_enabled {
            surface.submit_full();
        }
        // Full clear helper neither consumes dirty nor refreshes completion.
        surface.glyphs.clear();
        surface.restore_pending = false;
        surface.rgb_sync_pending = false;
        Ok(())
    }

    fn decode_user_glyph(&mut self, source: &[u8], frame: u32) -> Result<Option<MessageUserGlyph>> {
        let _decode = TextTimer::new(TextStage::DecodeUser);
        decode_user_glyph(source, frame)
    }

    fn paint(&mut self, request: MessageRenderRequest<'_>) -> Result<MessagePaintResult> {
        if self.pixel_less_message == Some(request.object.id())
            && request.configuration.size() == [0, 0]
            && request.reveal_phase.is_none()
        {
            return Ok(MessagePaintResult {
                prepared: request.prepare.to_vec(),
                completed: request.process.to_vec(),
                ..MessagePaintResult::default()
            });
        }
        self.ensure_surface(request.object, request.configuration)?;
        let id = request.object.id();
        // Taking the surface out avoids self-referential mutable/immutable
        // borrows while font lookup and a persistent surface are both needed.
        let mut surface = self
            .surfaces
            .remove(&id)
            .ok_or_else(|| invalid("message surface allocation did not register its result"))?;
        let result = self.paint_surface(&mut surface, &request);
        self.surfaces.insert(id, surface);
        result
    }
}

impl DesktopMessageDevice {
    fn paint_surface(
        &self,
        surface: &mut MessageSurface,
        request: &MessageRenderRequest<'_>,
    ) -> Result<MessagePaintResult> {
        let mut result = MessagePaintResult::default();
        if !request.prepare.is_empty()
            || (request.reveal_phase.is_some() && !request.process.is_empty())
        {
            let identity = request.object.layout_identity();
            let unchanged = identity.as_ref().zip(surface.reveal_layout.as_ref())
                .is_some_and(|(current, previous)| current.ptr_eq(previous));
            if !unchanged {
                surface.reveal_starts = reveal_starts(request)?;
                surface.reveal_layout = identity;
            }
        }
        let mut rgb_dirty = surface.rgb_sync_pending.then(|| {
            Rect::new(0, 0, surface.visible.width(), surface.visible.height())
        });
        if surface.restore_pending {
            // Ordinary completed glyphs are reconstructible from the snapshot.
            // Partial Alpha needs a saved device surface; do not invent it.
            if request
                .object
                .glyph_states()
                .contains(&MessageGlyphState::Revealing)
            {
                return Err(invalid(
                    "restoring a partial gradual message needs its device pixel snapshot",
                ));
            }
            for (index, state) in request.object.glyph_states().iter().enumerate() {
                if *state == MessageGlyphState::Complete {
                    self.paint_entry(&mut surface.visible, request, index)?;
                }
            }
            if surface.source.is_some() {
                rgb_dirty = Some(Rect::new(0, 0, surface.visible.width(), surface.visible.height()));
            }
            surface.restore_pending = false;
        }
        for &index in request.prepare {
            let target = surface.source.as_mut().unwrap_or(&mut surface.visible);
            match self.paint_entry(target, request, index) {
                Ok(bounds) => {
                    surface.glyphs.insert(
                        index,
                        RevealGlyph {
                            position: request.layout.entries[index].position,
                            bounds,
                            start: surface.reveal_starts[index].unwrap_or(0),
                        },
                    );
                    let bounds = clipped_bounds(target, request.layout.entries[index].position, bounds);
                    add_dirty(&mut surface.dirty, bounds);
                    add_dirty(&mut rgb_dirty, bounds);
                    result.prepared.push(index);
                    if request.reveal_phase.is_none() {
                        result.completed.push(index);
                    }
                }
                Err(error) => {
                    result.failure = Some(paint_failure(error));
                    break;
                }
            }
        }
        if let (Some(source), Some(rectangle)) = (&surface.source, rgb_dirty) {
            // Even when a prefix failed, preserve pre-generated RGB for retry.
            // Reveal changes alpha only; source RGB changes only while new
            // glyphs are rasterized, so steady reveal ticks need no RGB pass.
            copy_rgb_rectangle(&mut surface.visible, source, rectangle);
        }
        surface.rgb_sync_pending = false;
        if result.failure.is_none() {
            if let (Some(phase), Some(source)) = (request.reveal_phase, &surface.source) {
                let width = request.configuration.reveal_width();
                for &index in request.process {
                    let Some(mut glyph) = surface.glyphs.get(&index).copied() else {
                        return Err(invalid(
                            "gradual message glyph has no persistent raster bounds",
                        ));
                    };
                    // Re-layout retains ink but future reveal uses new positions.
                    glyph.position = request.layout.entries[index].position;
                    glyph.start = surface.reveal_starts[index].unwrap_or(glyph.start);
                    surface.glyphs.insert(index, glyph);
                    let (complete, active) = apply_reveal(
                        &mut surface.visible,
                        source,
                        glyph,
                        phase,
                        width,
                        request.force,
                    );
                    if active {
                        add_dirty(
                            &mut surface.dirty,
                            clipped_bounds(source, glyph.position, glyph.bounds),
                        );
                    }
                    if complete {
                        result.completed.push(index);
                    }
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        let trace = request.object.reveal_trace_enabled()
            && (!request.process.is_empty() || surface.dirty.is_some());
        #[cfg(not(target_os = "android"))]
        let trace_dirty = trace.then_some(surface.dirty).flatten();
        #[cfg(not(target_os = "android"))]
        let changed = trace_dirty.map(|rect| differing_message_pixels(surface, rect));
        match request.copy {
            MessageCopy::None => {}
            MessageCopy::Full => {
                surface.submit_full();
                surface.dirty = None;
            }
            MessageCopy::Dirty => {
                if let Some(rectangle) = surface.dirty.take() {
                    surface.submit_dirty(rectangle);
                    result.copied_dirty = true;
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        if trace {
            eprintln!(
                "message-reveal paint id={} gen={} copy={:?} prepared={} completed={} dirty={:?} changed={:?} copied_dirty={} failure={:?}",
                request.object.id(), request.surface_generation, request.copy, result.prepared.len(),
                result.completed.len(), trace_dirty, changed, result.copied_dirty, result.failure,
            );
        }
        Ok(result)
    }
}

#[cfg(not(target_os = "android"))]
fn differing_message_pixels(surface: &MessageSurface, rect: Rect) -> usize {
    let width = surface.visible.width() as usize;
    (rect.y as usize..rect.y as usize + rect.height as usize)
        .map(|row| {
            let start = (row * width + rect.x as usize) * 4;
            let end = start + rect.width as usize * 4;
            surface.visible.pixels()[start..end]
                .chunks_exact(4)
                .zip(surface.submitted.pixels()[start..end].chunks_exact(4))
                .filter(|(visible, submitted)| visible != submitted)
                .count()
        })
        .sum()
}

fn paint_failure(error: ScriptError) -> MessagePaintFailure {
    match error {
        ScriptError::InvalidStructuredText { offset, message } => {
            MessagePaintFailure { offset, message }
        }
        _ => MessagePaintFailure {
            offset: 0,
            message: "message CPU painter failed after a rasterized prefix",
        },
    }
}

fn ansi_record_separator(configuration: &MessageConfiguration, character: char) -> bool {
    // GetGlyphOutlineA renders the default glyph for this single-byte value.
    configuration.encoding() == MessageEncoding::Cp932
        && configuration.font_backend() == 0
        && character == '\u{001e}'
}

fn message_font_size(height: i32) -> Result<u32> {
    // GDI uses a negative character height for either sign of the record height.
    height
        .checked_abs()
        .map(|size| size as u32)
        .ok_or_else(|| invalid("message font size exceeds i32"))
}

fn layout_atoms(
    device: &DesktopMessageDevice,
    configuration: &MessageConfiguration,
    atoms: &[MessageAtom],
    previous: Option<&MessageLayout>,
    characters: &MessageBreakCharacters,
) -> Result<MessageLayout> {
    let _layout = TextTimer::new(TextStage::Layout);
    let width = configuration.size()[0];
    if width > i32::MAX as u32 {
        return Err(invalid("message CPU layout width exceeds i32"));
    }
    if atoms.iter().any(|atom| {
        matches!(
            atom.kind,
            MessageAtomKind::RawX(_) | MessageAtomKind::RawY(_)
        )
    }) {
        return Err(invalid(
            "message raw X/Y record-category layout is not verified for this CPU backend",
        ));
    }
    let left = configuration.word(0x44)? as i32;
    let top = configuration.word(0x48)? as i32;
    let right = (width as i32).wrapping_sub(configuration.word(0x4c)? as i32);
    let spacing = configuration.word(0x54)? as i32;
    let line_spacing = configuration.word(0x58)? as i32;
    let normal = configuration.text_sizes()[2];
    if normal > i32::MAX as u32 {
        return Err(invalid("message normal font size exceeds i32"));
    }
    let mut sizes = Vec::with_capacity(atoms.len());
    let mut glyph_warmup = Vec::new();
    let first_new_atom = previous.and_then(|layout| layout.entries.iter().rev().find_map(|entry| entry.atom))
        .map_or(0, |atom| atom.saturating_add(1));
    for (index, atom) in atoms.iter().enumerate() {
        sizes.push(match &atom.kind {
            MessageAtomKind::Glyph {
                character,
                style,
                ruby,
                ..
            } => {
                let height = if *ruby {
                    style.ruby_size
                } else {
                    style.text_size
                } as i32;
                let width = if atom.inline_image.is_some() {
                    device.measure_inline_image(configuration, height)?
                } else if device.drawing_enabled
                    && (first_new_atom..first_new_atom.saturating_add(MAX_GLYPH_WARMUP_ATOMS)).contains(&index)
                    && atom.font_depth == 0 && style.bold == (configuration.font_weight() == 700)
                    && !style.italic && glyph_warmup.len() < MAX_GLYPH_WARMUP
                {
                    device.measure_for_layout(configuration, *character, height, Some(&mut glyph_warmup))?
                } else {
                    device.measure(configuration, *character, height)?
                };
                [width, height]
            }
            _ => [0; 2],
        });
    }
    // Retain automatic breaks from earlier preparation. A wider later window
    // must not erase those breaks; explicit reconfigure passes no old layout.
    let mut forced = BTreeSet::new();
    if let Some(previous) = previous {
        for (index, entry) in previous.entries.iter().enumerate() {
            if entry.atom.is_none() {
                if let Some(atom) = previous.entries[index + 1..]
                    .iter()
                    .find_map(|entry| entry.atom)
                {
                    forced.insert(atom);
                }
            }
        }
    }
    let mut layout = MessageLayout::default();
    let mut x = left;
    let mut y = top;
    let mut line = 0u32;
    let mut height = 0i32;
    let mut line_start = 0usize;
    let mut alignment = 0u32;
    let mut previous_body = None;
    let mut previous_group = None;
    let breaking = configuration.word(0x6c)? != 0;
    let word_wrap = breaking
        && configuration.encoding() == MessageEncoding::Unicode
        && configuration.word(0x11c)? != 0;
    let hanging = configuration.word(0x70)? != 0;
    let indent_width = if hanging {
        atoms
            .iter()
            .enumerate()
            .find_map(|(index, atom)| match atom.kind {
                MessageAtomKind::Glyph {
                    character,
                    ruby: false,
                    ..
                } => Some(if characters.indent_open.contains(&character) {
                    sizes[index][0].wrapping_add(spacing)
                } else {
                    0
                }),
                _ => None,
            })
            .unwrap_or(0)
    } else {
        0
    };
    let mut indent_active = true;
    let mut line_left = left;
    for (atom_index, atom) in atoms.iter().enumerate() {
        let mut automatic = forced.contains(&atom_index);
        if let MessageAtomKind::Glyph {
            character,
            ruby: false,
            group,
            ..
        } = &atom.kind
        {
            let mut required = sizes[atom_index][0];
            if breaking
                && characters.repeated.contains(character)
                && previous_body != Some(*character)
            {
                let repeated_width: i64 = atoms[atom_index..]
                    .iter()
                    .zip(&sizes[atom_index..])
                    .take_while(|(next, _)| {
                        matches!(&next.kind,
                        MessageAtomKind::Glyph { character: next_character, ruby: false, .. }
                            if next_character == character)
                    })
                    .map(|(_, size)| i64::from(size[0]) + i64::from(spacing))
                    .sum();
                if repeated_width <= i64::from(right) - i64::from(line_left) {
                    required = required
                        .max(repeated_width.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                }
            }
            if word_wrap
                && *character != ' '
                && previous_body.is_none_or(|previous| previous == ' ')
            {
                let mut word_width = 0i64;
                for (next, size) in atoms[atom_index..].iter().zip(&sizes[atom_index..]) {
                    match next.kind {
                        MessageAtomKind::Glyph {
                            character: ' ',
                            ruby: false,
                            ..
                        } => break,
                        MessageAtomKind::Glyph { ruby: false, .. } => {
                            word_width += i64::from(size[0]) + i64::from(spacing);
                        }
                        MessageAtomKind::Glyph { ruby: true, .. } => {}
                        _ => break,
                    }
                }
                if word_width <= i64::from(right) - i64::from(left) - i64::from(indent_width) {
                    required = required
                        .max(word_width.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                }
            }
            if group.is_some() && *group != previous_group {
                let group_width: i64 = atoms[atom_index..]
                    .iter()
                    .zip(&sizes[atom_index..])
                    .take_while(|(atom, _)| {
                        matches!(&atom.kind,
                        MessageAtomKind::Glyph { group: next, .. } if next == group)
                    })
                    .filter(|(atom, _)| {
                        matches!(atom.kind, MessageAtomKind::Glyph { ruby: false, .. })
                    })
                    .map(|(_, size)| i64::from(size[0]) + i64::from(spacing))
                    .sum();
                if breaking && group_width <= i64::from(right) - i64::from(left) {
                    required = required
                        .max(group_width.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
                }
            }
            if x != line_left
                && i64::from(x) + i64::from(required) > i64::from(right)
                && !(breaking
                    && (characters.no_start.contains(character)
                        || previous_body
                            .is_some_and(|previous| characters.no_end.contains(&previous))))
            {
                automatic = true;
            }
        }
        if automatic {
            align_line(&mut layout.entries[line_start..], x, right, alignment);
            layout.entries.push(MessageLayoutEntry {
                atom: None,
                position: [0; 2],
                size: [0; 2],
                line,
                display_anchor: None,
            });
            line = line.wrapping_add(1);
            y = y
                .wrapping_add(if height > 0 { height } else { normal as i32 })
                .wrapping_add(line_spacing);
            indent_active = next_indent_state(atoms, atom_index, indent_active, characters);
            line_left = if indent_active {
                left.wrapping_add(indent_width)
            } else {
                left
            };
            x = line_left;
            line_start = layout.entries.len();
            height = 0;
            previous_body = None;
            previous_group = None;
        }
        let mut size = sizes[atom_index];
        if configuration.encoding() == MessageEncoding::Cp932
            && x == line_left
            && y != top
            && matches!(
                atom.kind,
                MessageAtomKind::Glyph {
                    character: '\u{3000}',
                    ruby: false,
                    ..
                }
            )
        {
            size[0] = 0;
        }
        layout.entries.push(MessageLayoutEntry {
            atom: Some(atom_index),
            position: [x, y],
            size,
            line,
            display_anchor: None,
        });
        match &atom.kind {
            MessageAtomKind::Glyph {
                character,
                ruby: false,
                group,
                ..
            } => {
                layout.cursor = [x.wrapping_add(size[0]), y];
                layout.bottom = layout.bottom.max(y.wrapping_add(size[1]));
                x = x.wrapping_add(size[0]).wrapping_add(spacing);
                height = height.max(size[1]);
                previous_body = Some(*character);
                previous_group = *group;
            }
            MessageAtomKind::Newline | MessageAtomKind::Control(8)
                if matches!(atom.kind, MessageAtomKind::Newline)
                    || configuration.encoding() == MessageEncoding::Unicode =>
            {
                align_line(&mut layout.entries[line_start..], x, right, alignment);
                indent_active = next_indent_state(atoms, atom_index + 1, indent_active, characters);
                line_left = if indent_active {
                    left.wrapping_add(indent_width)
                } else {
                    left
                };
                x = line_left;
                y = y
                    .wrapping_add(if height > 0 { height } else { normal as i32 })
                    .wrapping_add(line_spacing);
                line = line.wrapping_add(1);
                height = 0;
                line_start = layout.entries.len();
                previous_body = None;
                previous_group = None;
            }
            MessageAtomKind::Align(next) => alignment = *next,
            MessageAtomKind::Control(6) => {
                alignment = 0;
                previous_group = None;
            }
            _ => {}
        }
    }
    align_line(&mut layout.entries[line_start..], x, right, alignment);
    layout.line_count = layout
        .entries
        .iter()
        .filter(|entry| {
            entry.atom.is_some_and(|atom| {
                matches!(atoms[atom].kind, MessageAtomKind::Glyph { ruby: false, .. })
            })
        })
        .map(|entry| entry.line.wrapping_add(1))
        .max()
        .unwrap_or(0);
    vertical_align(&mut layout, atoms, configuration.word(0x60)?);
    position_ruby(
        &mut layout,
        atoms,
        left,
        right,
        configuration.word(0x5c)? as i32,
    )?;
    layout.validate(atoms)?;
    if !glyph_warmup.is_empty() {
        let _ = crate::resource_workers::submit(
            crate::resource_workers::Priority::Prefetch, glyph_warmup, GlyphWarmup::prepare,
        );
    }
    Ok(layout)
}

fn next_indent_state(
    atoms: &[MessageAtom],
    start: usize,
    previous: bool,
    characters: &MessageBreakCharacters,
) -> bool {
    let character = atoms[start..].iter().find_map(|atom| match atom.kind {
        MessageAtomKind::Glyph {
            character,
            ruby: false,
            ..
        } => Some(character),
        _ => None,
    });
    match character {
        Some(character) if characters.indent_open.contains(&character) => false,
        Some(character) if characters.indent_keep.contains(&character) => previous,
        _ => true,
    }
}
fn align_line(entries: &mut [MessageLayoutEntry], end: i32, right: i32, alignment: u32) {
    let spare = right.wrapping_sub(end);
    let shift = match alignment {
        1 => spare / 2,
        2 => spare,
        _ => 0,
    };
    for entry in entries {
        entry.position[0] = entry.position[0].wrapping_add(shift);
    }
}
fn vertical_align(layout: &mut MessageLayout, atoms: &[MessageAtom], mode: u32) {
    if !matches!(mode, 1 | 2) {
        return;
    }
    let mut lines: BTreeMap<u32, (i32, i32)> = BTreeMap::new();
    for entry in &layout.entries {
        if entry.atom.is_some_and(|atom| {
            matches!(atoms[atom].kind, MessageAtomKind::Glyph { ruby: false, .. })
        }) {
            let bounds = lines
                .entry(entry.line)
                .or_insert((entry.position[1], entry.position[1]));
            bounds.0 = bounds.0.min(entry.position[1]);
            bounds.1 = bounds.1.max(entry.position[1].wrapping_add(entry.size[1]));
        }
    }
    for entry in &mut layout.entries {
        if entry.atom.is_some_and(|atom| {
            matches!(atoms[atom].kind, MessageAtomKind::Glyph { ruby: false, .. })
        }) {
            if let Some(&(top, bottom)) = lines.get(&entry.line) {
                entry.position[1] = if mode == 1 {
                    top
                } else {
                    bottom.wrapping_sub(entry.size[1])
                };
            }
        }
    }
}
fn position_ruby(
    layout: &mut MessageLayout,
    atoms: &[MessageAtom],
    left: i32,
    right: i32,
    offset: i32,
) -> Result<()> {
    let mut groups: BTreeMap<(u32, u32), (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    let mut ruby_groups: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (index, entry) in layout.entries.iter().enumerate() {
        if let Some(MessageAtom {
            kind:
                MessageAtomKind::Glyph {
                    group: Some(group),
                    ruby,
                    ..
                },
            ..
        }) = entry.atom.and_then(|atom| atoms.get(atom))
        {
            if *ruby {
                ruby_groups.entry(*group).or_default().push(index);
            } else {
                groups
                    .entry((*group, entry.line))
                    .or_default()
                    .0
                    .push(index);
            }
        }
    }
    for (group, rubies) in ruby_groups {
        let segments: Vec<_> = groups
            .iter()
            .filter(|((id, _), _)| *id == group)
            .map(|(_, (body, _))| body.clone())
            .collect();
        if segments.is_empty() {
            return Err(invalid("message ruby group has no earlier body glyph"));
        }
        let total: usize = segments.iter().map(Vec::len).sum();
        let mut consumed_body = 0usize;
        let mut consumed_ruby = 0usize;
        for body in segments {
            consumed_body += body.len();
            let end = consumed_body * rubies.len() / total;
            let reading = &rubies[consumed_ruby..end];
            consumed_ruby = end;
            if reading.is_empty() {
                continue;
            }
            let body_width: i32 = body.iter().fold(0i32, |value, &index| {
                value.wrapping_add(layout.entries[index].size[0])
            });
            let ruby_width: i32 = reading.iter().fold(0i32, |value, &index| {
                value.wrapping_add(layout.entries[index].size[0])
            });
            let body_left = layout.entries[body[0]].position[0];
            let mut x = body_left;
            let mut spare = body_width.wrapping_sub(ruby_width);
            if spare < 0 {
                x = x
                    .wrapping_add(spare / 2)
                    .max(left)
                    .min(right.wrapping_sub(ruby_width));
            }
            let top = body
                .iter()
                .map(|&index| layout.entries[index].position[1])
                .min()
                .unwrap();
            let height = reading
                .iter()
                .map(|&index| layout.entries[index].size[1])
                .max()
                .unwrap();
            for (position, &index) in reading.iter().enumerate() {
                let anchor = body[(position * body.len() / reading.len()).min(body.len() - 1)];
                if anchor >= index {
                    return Err(invalid(
                        "message ruby layout anchor is not an earlier record",
                    ));
                }
                let anchor_line = layout.entries[anchor].line;
                let entry = &mut layout.entries[index];
                entry.position = [x, top.wrapping_sub(height).wrapping_add(offset)];
                entry.line = anchor_line;
                entry.display_anchor = Some(anchor);
                x = x.wrapping_add(entry.size[0]);
                if spare >= 0 {
                    let interval = spare / (reading.len() - position) as i32;
                    x = x.wrapping_add(interval);
                    spare -= interval;
                }
            }
        }
    }
    Ok(())
}

fn reveal_starts(request: &MessageRenderRequest<'_>) -> Result<Vec<Option<i32>>> {
    let mut lines: BTreeMap<u32, u32> = BTreeMap::new();
    for entry in &request.layout.entries {
        if entry.atom.is_some_and(|atom| {
            matches!(
                request.object.atoms()[atom].kind,
                MessageAtomKind::Glyph { .. }
            )
        }) {
            lines
                .entry(entry.line)
                .and_modify(|x| *x = (*x).min(entry.position[0] as u32))
                .or_insert(entry.position[0] as u32);
        }
    }
    let mut result = vec![None; request.layout.entries.len()];
    let mut current_line = None;
    let mut accumulated = 0i32;
    let mut last_edge = 0i32;
    for (index, entry) in request.layout.entries.iter().enumerate() {
        let kind = entry.atom.map(|atom| &request.object.atoms()[atom].kind);
        if matches!(
            kind,
            Some(MessageAtomKind::Control(9) | MessageAtomKind::ResetWait)
        ) {
            accumulated = 0;
        }
        if !matches!(kind, Some(MessageAtomKind::Glyph { .. })) {
            continue;
        }
        if current_line.is_some_and(|line| line != entry.line) {
            accumulated = accumulated.wrapping_add(last_edge);
        }
        current_line = Some(entry.line);
        let start = lines.get(&entry.line).copied().unwrap_or(0) as i32;
        let relative = entry.position[0].wrapping_sub(start);
        result[index] = Some(accumulated.wrapping_add(relative));
        last_edge = relative.wrapping_add(entry.size[0]);
    }
    Ok(result)
}

fn apply_reveal(
    target: &mut Canvas,
    source: &Canvas,
    glyph: RevealGlyph,
    phase: i32,
    width: u32,
    force: bool,
) -> (bool, bool) {
    let elapsed = phase.wrapping_sub(glyph.start);
    let complete = force || elapsed.wrapping_sub(width as i32) >= glyph.bounds[2];
    if !complete && elapsed < glyph.bounds[0] {
        return (false, false);
    }
    let endpoint = |value: i32, position: i32, limit: u32| {
        (value.wrapping_add(position) as u32).min(limit.saturating_sub(1))
    };
    let left = endpoint(glyph.bounds[0], glyph.position[0], target.width());
    let top = endpoint(glyph.bounds[1], glyph.position[1], target.height());
    let right = endpoint(glyph.bounds[2], glyph.position[0], target.width());
    let bottom = endpoint(glyph.bounds[3], glyph.position[1], target.height());
    let source_pixels = source.pixels();
    let stride = source.width() as usize * 4;
    // The gradient depends on the column, not the row. Small fixed blocks
    // avoid both one division per pixel and a per-glyph heap allocation.
    let mut column = left;
    while column < right {
        let count = (right - column).min(128) as usize;
        let mut weights = [0u16; 128];
        for (offset, weight) in weights[..count].iter_mut().enumerate() {
            let x = column + offset as u32;
            let local = (x as i32).wrapping_sub(glyph.position[0]);
            let distance = elapsed.wrapping_sub(local);
            if complete || distance >= width as i32 {
                // A partial gradient can also weigh 256, but it must keep
                // the previous alpha when the reveal clock moves backwards.
                *weight = 257;
            } else if distance >= 0 {
                let gradient_index = width.wrapping_sub(distance as u32).min(width - 1);
                let gradient = 255u32.wrapping_sub(gradient_index.wrapping_mul(255) / width) as u8;
                *weight = u16::from(gradient) + 1;
            }
        }
        if weights[..count].iter().any(|&weight| weight != 0) && top < bottom {
            let target_pixels = target.pixels_mut();
            for y in top..bottom {
                let start = y as usize * stride + column as usize * 4;
                let end = start + count * 4;
                for ((target, source), &weight) in target_pixels[start..end].chunks_exact_mut(4)
                    .zip(source_pixels[start..end].chunks_exact(4)).zip(&weights[..count])
                {
                    if weight == 257 {
                        target[3] = source[3];
                    } else if weight != 0 {
                        let next = ((u32::from(weight) * u32::from(source[3])) >> 8) as u8;
                        target[3] = target[3].max(next);
                    }
                }
            }
        }
        column += count as u32;
    }
    (complete, true)
}

fn clipped_bounds(canvas: &Canvas, position: [i32; 2], bounds: [i32; 4]) -> Option<Rect> {
    let left = (i64::from(position[0]) + i64::from(bounds[0]))
        .max(0)
        .min(i64::from(canvas.width()));
    let top = (i64::from(position[1]) + i64::from(bounds[1]))
        .max(0)
        .min(i64::from(canvas.height()));
    let right = (i64::from(position[0]) + i64::from(bounds[2]))
        .max(0)
        .min(i64::from(canvas.width()));
    let bottom = (i64::from(position[1]) + i64::from(bounds[3]))
        .max(0)
        .min(i64::from(canvas.height()));
    (right > left && bottom > top).then_some(Rect::new(
        left as i32,
        top as i32,
        (right - left) as u32,
        (bottom - top) as u32,
    ))
}
fn add_dirty(target: &mut Option<Rect>, next: Option<Rect>) {
    let Some(next) = next else {
        return;
    };
    *target = Some(match *target {
        None => next,
        Some(old) => {
            let left = old.x.min(next.x);
            let top = old.y.min(next.y);
            let right = (i64::from(old.x) + i64::from(old.width))
                .max(i64::from(next.x) + i64::from(next.width));
            let bottom = (i64::from(old.y) + i64::from(old.height))
                .max(i64::from(next.y) + i64::from(next.height));
            Rect::new(
                left,
                top,
                (right - i64::from(left)) as u32,
                (bottom - i64::from(top)) as u32,
            )
        }
    });
}
fn copy_rectangle(target: &mut Canvas, source: &Canvas, rectangle: Rect) {
    let source_pixels = source.pixels();
    let stride = source.width() as usize * 4;
    let target_pixels = target.pixels_mut();
    for y in rectangle.y as u32..rectangle.y as u32 + rectangle.height {
        let start = y as usize * stride + rectangle.x as usize * 4;
        let end = start + rectangle.width as usize * 4;
        target_pixels[start..end].copy_from_slice(&source_pixels[start..end]);
    }
}

fn copy_rgb_rectangle(target: &mut Canvas, source: &Canvas, rectangle: Rect) {
    let stride = source.width() as usize * 4;
    let source_pixels = source.pixels();
    let target_pixels = target.pixels_mut();
    for y in rectangle.y as u32..rectangle.y as u32 + rectangle.height {
        let start = y as usize * stride + rectangle.x as usize * 4;
        let end = start + rectangle.width as usize * 4;
        for (target, original) in target_pixels[start..end].chunks_exact_mut(4)
            .zip(source_pixels[start..end].chunks_exact(4))
        {
            target[..3].copy_from_slice(&original[..3]);
        }
    }
}

#[cfg(test)]
mod reveal_pixel_tests {
    use super::*;
    use cs2_runtime::message_object::MessageDefaults;

    // Frozen scalar arithmetic is an oracle for clipping, wraparound and
    // monotonic alpha when a reveal clock moves backwards.
    fn scalar_reveal(target: &mut Canvas, source: &Canvas, glyph: RevealGlyph,
                     phase: i32, width: u32, force: bool) -> (bool, bool) {
        let elapsed = phase.wrapping_sub(glyph.start);
        let complete = force || elapsed.wrapping_sub(width as i32) >= glyph.bounds[2];
        if !complete && elapsed < glyph.bounds[0] { return (false, false); }
        let endpoint = |value: i32, position: i32, limit: u32| {
            (value.wrapping_add(position) as u32).min(limit.saturating_sub(1))
        };
        let left = endpoint(glyph.bounds[0], glyph.position[0], target.width());
        let top = endpoint(glyph.bounds[1], glyph.position[1], target.height());
        let right = endpoint(glyph.bounds[2], glyph.position[0], target.width());
        let bottom = endpoint(glyph.bounds[3], glyph.position[1], target.height());
        for y in top..bottom {
            for x in left..right {
                let at = (y as usize * source.width() as usize + x as usize) * 4 + 3;
                let distance = elapsed.wrapping_sub((x as i32).wrapping_sub(glyph.position[0]));
                let alpha = source.pixels()[at];
                if complete || distance >= width as i32 {
                    target.pixels_mut()[at] = alpha;
                } else if distance >= 0 {
                    let index = width.wrapping_sub(distance as u32).min(width - 1);
                    let gradient = 255u32.wrapping_sub(index.wrapping_mul(255) / width) as u8;
                    let next = (((u32::from(gradient) + 1) * u32::from(alpha)) >> 8) as u8;
                    let alpha = target.pixels()[at].max(next);
                    target.pixels_mut()[at] = alpha;
                }
            }
        }
        (complete, true)
    }

    #[test]
    fn blocked_reveal_matches_scalar_pixels_at_edges_and_reversed_clocks() {
        for (width, height) in [(19, 13), (259, 9)] {
            let source = Canvas::from_rgba8(width, height,
                (0..width as usize * height as usize * 4).map(|i| i.wrapping_mul(73) as u8).collect()).unwrap();
            for (position, bounds, start) in [
                ([0, 0], [0, 0, 12, 9], 0),
                ([-3, 1], [-4, -3, 21, 17], 15),
                ([7, -5], [0, 0, 270, 4], -90),
                ([1, 1], [0, 0, 270, 7], 0),
                ([i32::MAX, i32::MIN], [-4, -3, 21, 17], i32::MAX),
            ] {
                let glyph = RevealGlyph { position, bounds, start };
                for gradient in [0, 1, 7, 60, u32::MAX] {
                    for force in [false, true] {
                        let mut expected = source.clone();
                        for (index, pixel) in expected.pixels_mut().chunks_exact_mut(4).enumerate() {
                            pixel[3] = (index * 19 % 97) as u8;
                        }
                        let mut actual = expected.clone();
                        for phase in [-100, -1, 0, 1, 5, 17, 256, 3, -7, i32::MIN, i32::MAX] {
                            let result = scalar_reveal(&mut expected, &source, glyph, phase, gradient, force);
                            assert_eq!(apply_reveal(&mut actual, &source, glyph, phase, gradient, force), result);
                            if let Some((at, (&actual, &expected))) = actual.pixels().iter()
                                .zip(expected.pixels()).enumerate().find(|(_, (actual, expected))| actual != expected)
                            {
                                panic!("{position:?} {phase} {gradient} {force}: byte {at}, actual={actual}, expected={expected}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn dirty_rgb_copy_preserves_alpha_and_every_pixel_outside_the_rectangle() {
        let source = Canvas::from_rgba8(7, 5, (0..140).map(|i| (i * 13) as u8).collect()).unwrap();
        let mut target = Canvas::from_rgba8(7, 5, (0..140).map(|i| (i * 3) as u8).collect()).unwrap();
        let before = target.pixels().to_vec();
        copy_rgb_rectangle(&mut target, &source, Rect::new(2, 1, 3, 2));
        for y in 0..5 {
            for x in 0..7 {
                let at = (y * 7 + x) * 4;
                if (2..5).contains(&x) && (1..3).contains(&y) {
                    assert_eq!(&target.pixels()[at..at + 3], &source.pixels()[at..at + 3]);
                } else {
                    assert_eq!(&target.pixels()[at..at + 3], &before[at..at + 3]);
                }
                assert_eq!(target.pixels()[at + 3], before[at + 3]);
            }
        }
    }

    #[derive(Default)]
    struct InlineLayout;
    impl MessageBackend for InlineLayout {
        fn layout(&mut self, _: &MessageConfiguration, atoms: &[MessageAtom], _: Option<&MessageLayout>) -> Result<MessageLayout> {
            Ok(MessageLayout {
                entries: (0..atoms.len()).map(|index| MessageLayoutEntry {
                    atom: Some(index), position: [2 + index as i32 * 4, 1], size: [3, 3],
                    line: 0, display_anchor: None,
                }).collect(), ..MessageLayout::default()
            })
        }
        fn decode_user_glyph(&mut self, _: &[u8], _: u32) -> Result<Option<MessageUserGlyph>> { unreachable!() }
        fn paint(&mut self, _: MessageRenderRequest<'_>) -> Result<MessagePaintResult> { unreachable!() }
    }

    #[test]
    fn reveal_rgb_keeps_successful_prefix_after_failure_and_skips_unchanged_ticks() {
        let defaults = MessageDefaults {
            font_name: Vec::new(), bold: false, shadow: 0, outline: 0,
            glyph_parameter: None, gradual: true,
        };
        let configuration = defaults.configuration(MessageEncoding::Unicode).unwrap();
        let mut message = MessageObject::new(-71, MessageEncoding::Unicode);
        let mut layout = InlineLayout;
        message.recreate(configuration.bytes(), Some(10), &mut layout).unwrap();
        let image = RgbaFrame::from_rgba8(3, 3, [37, 71, 113, 255].repeat(9)).unwrap();
        message.set_inline_image_source(Some(image.encode_hg3().unwrap())).unwrap();
        message.append(b"\\ui0;A").unwrap();
        message.prepare(Some(10), &mut layout).unwrap();
        let mut surface = MessageSurface {
            generation: message.surface_generation(), visible: Canvas::new(16, 9).unwrap(),
            upload_slot: Arc::new(()),
            source: Some(Canvas::new(16, 9).unwrap()), submitted: Canvas::new(16, 9).unwrap(),
            projection: RefCell::default(), dirty: None, glyphs: BTreeMap::new(),
            reveal_layout: None, reveal_starts: Vec::new(),
            restore_pending: false, rgb_sync_pending: false,
        };
        let mut request = MessageRenderRequest {
            object: &message, configuration: &configuration, layout: message.layout().unwrap(),
            prepare: &[0, 1], process: &[], reveal_phase: Some(0), force: false,
            copy: MessageCopy::None, surface_generation: message.surface_generation(),
        };
        let device = DesktopMessageDevice::default();
        let painted = device.paint_surface(&mut surface, &request).unwrap();
        assert_eq!(painted.prepared, [0]);
        assert!(painted.failure.is_some());
        assert_eq!(surface.visible.pixel(2, 1).unwrap(), Color::rgba(37, 71, 113, 0));
        let pixels = surface.visible.pixels().to_vec();
        let revision = surface.visible.content_revision();
        request.prepare = &[];
        device.paint_surface(&mut surface, &request).unwrap();
        assert_eq!(surface.visible.pixels(), pixels);
        assert_eq!(surface.visible.content_revision(), revision);

        surface.visible.clear(Color::rgba(99, 88, 77, 6));
        surface.rgb_sync_pending = true;
        device.paint_surface(&mut surface, &request).unwrap();
        assert_eq!(surface.visible.pixel(2, 1).unwrap(), Color::rgba(37, 71, 113, 6));
        assert_eq!(surface.visible.pixel(0, 0).unwrap(), Color::rgba(0, 0, 0, 6));
    }
}

fn message_projection_region(
    source: &Canvas, dirty: Rect, shift: [i64; 2],
) -> Option<(Rect, Vec<u8>)> {
    let left = i64::from(dirty.x).saturating_add(shift[0]);
    let top = i64::from(dirty.y).saturating_add(shift[1]);
    let right = left.saturating_add(i64::from(dirty.width)).min(i64::from(source.width()));
    let bottom = top.saturating_add(i64::from(dirty.height)).min(i64::from(source.height()));
    let left = left.max(0);
    let top = top.max(0);
    if right <= left || bottom <= top {
        return None;
    }
    let row_bytes = (right - left) as usize * 4;
    let mut pixels = Vec::with_capacity(row_bytes * (bottom - top) as usize);
    for y in top..bottom {
        let start = ((y - shift[1]) as usize * source.width() as usize + (left - shift[0]) as usize) * 4;
        pixels.extend_from_slice(&source.pixels()[start..start + row_bytes]);
    }
    Some((Rect::new(left as i32, top as i32, (right - left) as u32, (bottom - top) as u32), pixels))
}

pub(super) fn shift_message_texture(frame: &RgbaFrame, shift: [i64; 2]) -> cs2_renderer::Result<RgbaFrame> {
    let mut canvas = Canvas::new(frame.width(), frame.height())?;
    let [x, y] = shift.map(i32::try_from);
    if let (Ok(x), Ok(y)) = (x, y) {
        canvas.copy_frame(frame, &ImageDrawOptions::new(Point::new(x, y)))?;
    }
    canvas.try_into_frame()
}

#[cfg(test)]
mod projection_cache_tests {
    use super::*;

    const ID: i32 = -91;

    fn device() -> DesktopMessageDevice {
        let pixels: Vec<_> = (0..5 * 4 * 4).map(|index| (index * 37 + 19) as u8).collect();
        let mut device = DesktopMessageDevice::default();
        device.surfaces.insert(ID, MessageSurface {
            generation: 3,
            upload_slot: Arc::new(()),
            visible: Canvas::from_rgba8(5, 4, pixels.clone()).unwrap(),
            source: None,
            submitted: Canvas::from_rgba8(5, 4, pixels).unwrap(),
            projection: RefCell::default(),
            dirty: None,
            glyphs: BTreeMap::new(),
            reveal_layout: None,
            reveal_starts: Vec::new(),
            restore_pending: false,
            rgb_sync_pending: false,
        });
        device
    }

    fn direct_projection(device: &DesktopMessageDevice, tint: u32, shift: [i64; 2]) -> RgbaFrame {
        let surface = &device.surfaces[&ID];
        let mut pixels = surface.submitted.pixels().to_vec();
        if tint != u32::MAX {
            tint_message_rgba(&mut pixels, tint);
        }
        let mut frame = RgbaFrame::from_rgba8(
            surface.submitted.width(), surface.submitted.height(), pixels,
        ).unwrap();
        if shift != [0; 2] {
            frame = shift_message_texture(&frame, shift).unwrap();
        }
        frame
    }

    fn project(device: &DesktopMessageDevice, tint: u32, shift: [i64; 2]) -> RgbaFrame {
        device.projection_frame_shifted(ID, tint, shift).unwrap().unwrap()
    }

    fn dirty(device: &mut DesktopMessageDevice, rectangle: Rect, salt: Option<u8>) {
        let surface = device.surfaces.get_mut(&ID).unwrap();
        if let Some(salt) = salt {
            for y in rectangle.y as u32..rectangle.y as u32 + rectangle.height {
                for x in rectangle.x as u32..rectangle.x as u32 + rectangle.width {
                    let at = (y as usize * surface.visible.width() as usize + x as usize) * 4;
                    surface.visible.pixels_mut()[at..at + 4].copy_from_slice(&[
                        salt.wrapping_add(x as u8),
                        salt.wrapping_add(y as u8).wrapping_mul(3),
                        salt.wrapping_add((x + y) as u8).wrapping_mul(5),
                        salt.wrapping_add(201),
                    ]);
                }
            }
        }
        surface.submit_dirty(rectangle);
    }

    #[test]
    fn source_survives_tint_shift_changes_and_equal_full_submits() {
        let mut device = device();
        let snapshot = device.snapshot_pixels(ID).unwrap();
        let source = project(&device, u32::MAX, [0, 0]);
        assert_eq!(source.pixels(), direct_projection(&device, u32::MAX, [0, 0]).pixels());

        let tinted = project(&device, 0x80_ff_80_40, [0, 0]);
        assert_eq!(tinted.pixels(), direct_projection(&device, 0x80_ff_80_40, [0, 0]).pixels());
        let shifted = project(&device, 0xff_40_80_c0, [1, -1]);
        assert_eq!(shifted.pixels(), direct_projection(&device, 0xff_40_80_c0, [1, -1]).pixels());
        let shifted_again = project(&device, 0xff_40_80_c0, [1, -1]);
        assert!(shifted.pixel_identity().matches(&shifted_again));

        let source_again = project(&device, u32::MAX, [0, 0]);
        assert!(source.pixel_identity().matches(&source_again));
        device.surfaces.get_mut(&ID).unwrap().submit_full();
        let after_full = project(&device, u32::MAX, [0, 0]);
        assert!(source.pixel_identity().matches(&after_full));
        assert_eq!(device.snapshot_pixels(ID).unwrap(), snapshot);
    }

    #[test]
    fn deferred_source_dirty_union_matches_direct_rebuild_without_changing_snapshot() {
        let mut device = device();
        let first = project(&device, 0x80_ff_80_40, [1, -1]);
        dirty(&mut device, Rect::new(1, 1, 3, 2), Some(41));
        let patched = project(&device, 0x80_ff_80_40, [1, -1]);
        assert!(!first.pixel_identity().matches(&patched));
        assert_eq!(patched.pixels(), direct_projection(&device, 0x80_ff_80_40, [1, -1]).pixels());

        dirty(&mut device, Rect::new(0, 0, 2, 1), Some(113));
        let switched = project(&device, 0xff_40_80_c0, [-1, 1]);
        assert_eq!(switched.pixels(), direct_projection(&device, 0xff_40_80_c0, [-1, 1]).pixels());
        let source = project(&device, u32::MAX, [0, 0]);
        assert_eq!(source.pixels(), direct_projection(&device, u32::MAX, [0, 0]).pixels());
        let snapshot = device.snapshot_pixels(ID).unwrap();

        dirty(&mut device, Rect::new(0, 0, 2, 1), None);
        let unchanged = project(&device, u32::MAX, [0, 0]);
        assert!(source.pixel_identity().matches(&unchanged));
        let recolored = project(&device, 0x80_ff_80_40, [1, -1]);
        assert_eq!(recolored.pixels(), direct_projection(&device, 0x80_ff_80_40, [1, -1]).pixels());
        let source_after_recolor = project(&device, u32::MAX, [0, 0]);
        assert!(source.pixel_identity().matches(&source_after_recolor));
        assert_eq!(device.snapshot_pixels(ID).unwrap(), snapshot);
        assert_eq!(device.surfaces[&ID].dirty, None);
    }
}

fn be16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn be32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn sfnt_table(bytes: &[u8], face: usize, tag: &[u8; 4]) -> Option<usize> {
    let count = usize::from(be16(bytes, face.checked_add(4)?)?).min(4096);
    for index in 0..count {
        let record = face.checked_add(12)?.checked_add(index * 16)?;
        if bytes.get(record..record + 4) == Some(tag.as_slice()) {
            return Some(be32(bytes, record + 8)? as usize);
        }
    }
    None
}
fn sfnt_weight(bytes: &[u8], face: usize) -> Option<u16> {
    be16(bytes, sfnt_table(bytes, face, b"OS/2")?.checked_add(4)?)
}
fn sfnt_italic(bytes: &[u8], face: usize) -> bool {
    sfnt_table(bytes, face, b"OS/2")
        .and_then(|table| be16(bytes, table + 62))
        .is_some_and(|selection| selection & 1 != 0)
        || sfnt_table(bytes, face, b"head")
            .and_then(|table| be16(bytes, table + 44))
            .is_some_and(|style| style & 2 != 0)
}
fn sfnt_last_resort(bytes: &[u8], face: usize) -> bool {
    sfnt_table(bytes, face, b"head")
        .and_then(|table| be16(bytes, table + 16))
        .is_some_and(|flags| flags & (1 << 14) != 0)
}
fn sfnt_monospace(bytes: &[u8], face: usize) -> bool {
    sfnt_table(bytes, face, b"post")
        .and_then(|table| be32(bytes, table + 12))
        .is_some_and(|pitch| pitch != 0)
}
fn sfnt_serif(bytes: &[u8], face: usize) -> bool {
    sfnt_table(bytes, face, b"OS/2")
        .and_then(|table| be16(bytes, table + 30))
        .is_some_and(|class| matches!(class >> 8, 1..=7))
}
fn sfnt_face_name(names: &BTreeSet<String>) -> Option<String> {
    names.iter().find(|name| name.is_ascii()).or_else(|| names.iter().next()).cloned()
}
fn sfnt_names(bytes: &[u8], face: usize) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    let Some(table) = sfnt_table(bytes, face, b"name") else {
        return result;
    };
    let Some(count) = be16(bytes, table + 2) else {
        return result;
    };
    let Some(storage) = be16(bytes, table + 4).map(|offset| table + usize::from(offset)) else {
        return result;
    };
    for index in 0..usize::from(count).min(4096) {
        let record = table + 6 + index * 12;
        let (Some(platform), Some(encoding), Some(name), Some(length), Some(offset)) = (
            be16(bytes, record),
            be16(bytes, record + 2),
            be16(bytes, record + 6),
            be16(bytes, record + 8),
            be16(bytes, record + 10),
        ) else {
            continue;
        };
        if !matches!(name, 1 | 4 | 6 | 16) || length > 4096 {
            continue;
        }
        let Some(payload) = bytes.get(
            storage + usize::from(offset)..storage + usize::from(offset) + usize::from(length),
        ) else {
            continue;
        };
        let text = if platform == 0 || (platform == 3 && matches!(encoding, 0 | 1 | 10)) {
            if payload.len() % 2 != 0 {
                continue;
            }
            let units: Vec<_> = payload
                .chunks_exact(2)
                .map(|unit| u16::from_be_bytes(unit.try_into().unwrap()))
                .collect();
            String::from_utf16(&units).ok()
        } else if (platform == 3 && encoding == 2) || (platform == 1 && encoding == 1) {
            let (text, _, errors) = encoding_rs::SHIFT_JIS.decode(payload);
            (!errors).then(|| text.into_owned())
        } else if payload.is_ascii() {
            String::from_utf8(payload.to_vec()).ok()
        } else {
            None
        };
        if let Some(text) = text {
            let text = text.trim_matches('\0').trim();
            if !text.is_empty() {
                result.insert(text.to_owned());
            }
        }
    }
    result
}

#[cfg(all(test, windows))]
mod game_font_tests {
    use super::*;
    use cs2_runtime::message_object::MessageDefaults;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn warmed_font_load_keeps_session_snapshot_until_explicit_refresh() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let fixture = FontFixture(std::env::temp_dir().join(format!("cs2-font-session-{nonce}")));
        fs::create_dir_all(fixture.0.join("font")).unwrap();
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let bytes = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        let path = fixture.0.join("font/face.ttf");
        fs::write(&path, &bytes).unwrap();
        let index = ResourceIndex::scan(&fixture.0).unwrap();
        let mut device = DesktopMessageDevice::default();
        device.load_fonts(&index);
        let original = Arc::clone(&device.fonts);
        let mut replacement = bytes;
        replacement.extend_from_slice(&[0, 0, 0, 0]);
        fs::write(&path, replacement).unwrap();

        // Runtime updates use the already registered session snapshot, including
        // when the backing filesystem changes. Refresh is an explicit operation.
        let start = std::time::Instant::now();
        for _ in 0..1_000 {
            device.load_fonts(&index);
            assert!(Arc::ptr_eq(&original, &device.fonts),
                "a frame must not revalidate or replace the registered font inventory");
        }
        eprintln!("warmed_font_load calls=1000 total_us={}", start.elapsed().as_micros());

        device.initialize_fonts(&index, super::super::text::load_font(&index).into());
        assert!(!Arc::ptr_eq(&original, &device.fonts));
        let original_face = original.iter().find(|font| matches!(font.origin.as_ref(), FontOrigin::Resource(_))).unwrap();
        let refreshed_face = device.fonts.iter().find(|font| matches!(font.origin.as_ref(), FontOrigin::Resource(_))).unwrap();
        assert!(!Arc::ptr_eq(&original_face.bytes, &refreshed_face.bytes));
        assert!(original_face.rasterizer.get().unwrap().as_ref().unwrap().has_character('A'));
    }

    #[test]
    fn font_metadata_discovers_unprewarmed_real_system_style_without_decoding() {
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let path = windows.join("Fonts/arialbi.ttf");
        let mut device = DesktopMessageDevice::default();
        device.register_system_font_path(&path);
        let candidates = device.named_fonts.get("arial").unwrap();
        let face = candidates.iter().find(|face| face.weight == 700 && face.italic).unwrap();
        assert!(face.font.get().is_none(), "metadata indexing must not decode unselected rasterizers");
        assert!(face.get_if_covers(['A']).is_some());
        assert_eq!(face.weight, 700);
        assert!(face.italic);
    }

    #[test]
    fn font_registry_reloads_replaced_added_and_removed_sources_beyond_generic_limit() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let fixture = FontFixture(std::env::temp_dir().join(format!("cs2-font-full-version-{nonce}")));
        fs::create_dir_all(fixture.0.join("font")).unwrap();
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let bytes = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        for number in 0..64 { fs::write(fixture.0.join(format!("font/{number:02}.ttf")), &bytes).unwrap(); }
        fs::write(fixture.0.join("font/zz-extra.ttf"), &bytes).unwrap();
        let index = ResourceIndex::scan(&fixture.0).unwrap();
        let generic: Arc<[LoadedFont]> = super::super::text::load_font(&index).into();
        assert_eq!(generic.len(), 64);
        assert!(!generic.iter().any(|font| font.origin.name().ends_with("zz-extra.ttf")));
        let mut device = DesktopMessageDevice::default();
        device.initialize_fonts(&index, Arc::clone(&generic));
        let original = Arc::clone(&device.resource_font_files["zz-extra.ttf"].face().unwrap().font);
        let mut replacement = bytes.clone();
        replacement.extend_from_slice(&[0, 0, 0, 0]);
        fs::write(fixture.0.join("font/zz-extra.ttf"), replacement).unwrap();
        device.initialize_fonts(&index, Arc::clone(&generic));
        let replaced = &device.resource_font_files["zz-extra.ttf"].face().unwrap().font;
        assert!(!Arc::ptr_eq(&original, replaced), "65th source must invalidate its filename face");
        fs::write(fixture.0.join("font/new.ttf"), &bytes).unwrap();
        device.initialize_fonts(&ResourceIndex::scan(&fixture.0).unwrap(), Arc::clone(&generic));
        assert!(device.resource_font_files.contains_key("new.ttf"));
        fs::remove_file(fixture.0.join("font/zz-extra.ttf")).unwrap();
        device.initialize_fonts(&ResourceIndex::scan(&fixture.0).unwrap(), generic);
        assert!(!device.resource_font_files.contains_key("zz-extra.ttf"));
        assert!(original.has_character('A'));
    }

    #[test]
    fn font_cache_backend1_is_ready_and_reuses_family_face() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let fixture = FontFixture(std::env::temp_dir().join(format!("cs2-font-shared-{nonce}")));
        fs::create_dir_all(fixture.0.join("font")).unwrap();
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        fs::copy(windows.join("Fonts/arial.ttf"), fixture.0.join("font/face.ttf")).unwrap();
        let index = ResourceIndex::scan(&fixture.0).unwrap();
        let loaded: Arc<[LoadedFont]> = super::super::text::load_font(&index).into();
        let mut device = DesktopMessageDevice::default();
        device.initialize_fonts(&index, Arc::clone(&loaded));
        let file = device.resource_font_files.get("face.ttf").unwrap();
        assert!(file.prepared_face().is_some(), "filename backend must prepare its face during startup");
        let filename = device.font(&configuration("face.ttf", 1), 'A', false, false, None).unwrap();
        let family = device.font(&configuration("Arial", 0), 'A', false, false, None).unwrap();
        assert!(Arc::ptr_eq(filename.font, family.font), "filename/family backends must share decoded face and glyph cache");
        let filename_mask = filename.font.rasterize_styled_shared('A', 24, false, false).unwrap();
        let family_mask = family.font.rasterize_styled_shared('A', 24, false, false).unwrap();
        assert!(Arc::ptr_eq(&filename_mask, &family_mask), "one backend must hit glyphs cached by the other");
        let original = loaded.iter().find(|face| matches!(face.origin.as_ref(), FontOrigin::Resource(_))).unwrap();
        let named = device.named_fonts.get("arial").unwrap().iter().find(|face| face.private).unwrap();
        match named.source.as_ref() {
            FontSource::Bytes(bytes) => assert!(Arc::ptr_eq(bytes, &original.bytes), "SFNT alias discovery must reuse original bytes"),
            _ => panic!("game face source must retain shared bytes"),
        }
    }

    #[test]
    fn cached_font_rankings_refresh_when_a_family_is_registered() -> anyhow::Result<()> {
        let windows = PathBuf::from(std::env::var_os("WINDIR").ok_or_else(|| anyhow::anyhow!("missing WINDIR"))?);
        let font = fs::read(windows.join("Fonts/arial.ttf"))?;
        let mut device = DesktopMessageDevice::default();
        let configuration = configuration("test family", 0);
        assert!(device.font(&configuration, 'A', false, false, None).is_err());
        let decoded = device.requested_font_name(&configuration.font_name(), "invalid fixture font")?;
        assert!(Arc::ptr_eq(&decoded, &device.requested_font_name(&configuration.font_name(), "invalid fixture font")?));
        assert!(device.font_selection.borrow().rankings.values().any(|order| order.is_empty()));

        device.bind_font("test family", &font, 0)?;
        assert!(device.font_selection.borrow().rankings.is_empty());
        let first = device.font(&configuration, 'A', false, false, None)?;
        let second = device.font(&configuration, 'B', false, false, None)?;
        assert!(!first.missing && !second.missing && Arc::ptr_eq(first.font, second.font));
        assert_eq!(device.font_selection.borrow().rankings.len(), 1);
        Ok(())
    }

    struct FontFixture(PathBuf);

    impl Drop for FontFixture {
        fn drop(&mut self) {
            for number in 0..64 { let _ = fs::remove_file(self.0.join(format!("font/{number:02}.ttf"))); }
            for relative in [
                "inner/config/startup.xml",
                "inner/font.int",
                "inner/font/face.ttf",
                "inner/font/broken.ttf",
                "inner/other/outside.ttf",
                "font/face.ttf",
                "font/outside.ttf",
                "font/zz-extra.ttf",
                "font/new.ttf",
            ] {
                let _ = fs::remove_file(self.0.join(relative));
            }
            for relative in ["inner/config", "inner/font", "inner/other", "inner", "font"] {
                let _ = fs::remove_dir(self.0.join(relative));
            }
            let _ = fs::remove_dir(&self.0);
        }
    }

    fn configuration(name: &str, backend: u32) -> MessageConfiguration {
        let encoding = MessageEncoding::Unicode;
        let defaults = MessageDefaults {
            font_name: name.encode_utf16().collect(),
            bold: false,
            shadow: 0,
            outline: 0,
            glyph_parameter: Some(128),
            gradual: false,
        };
        let mut bytes = defaults.configuration(encoding).unwrap().bytes().to_vec();
        bytes[0x118..0x11c].copy_from_slice(&backend.to_le_bytes());
        MessageConfiguration::from_bytes(&bytes, encoding).unwrap()
    }

    #[test]
    fn relative_font_size_crosses_zero_in_layout_and_paint() {
        use cs2_runtime::message_object::MessagePlaneDisplay;

        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let font = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        let mut device = DesktopMessageDevice::default();
        device.bind_font("Arial", &font, 0).unwrap();
        let configuration = configuration("Arial", 0);
        let mut message = MessageObject::new(-1, MessageEncoding::Unicode);
        let scale = Some(5);
        message.recreate(configuration.bytes(), scale, &mut device).unwrap();
        message.append(br"A\n\f-40\w0A\f+8A\f+8A\fnA").unwrap();
        message.prepare(scale, &mut device).unwrap();

        let sizes: Vec<_> = message.layout().unwrap().entries.iter().filter_map(|entry| {
            let atom = &message.atoms()[entry.atom?];
            let MessageAtomKind::Glyph { style, .. } = atom.kind else { return None };
            assert_eq!(style.text_size as i32, entry.size[1]);
            Some(entry.size)
        }).collect();
        assert_eq!(sizes.iter().map(|size| size[1]).collect::<Vec<_>>(), [24, -16, -8, 0, 24]);
        for &[width, height] in &sizes {
            assert_eq!(width, device.measure(&configuration, 'A', height.abs()).unwrap());
        }

        let display = MessagePlaneDisplay::Visible;
        message.start(0, display, 100, scale, &mut device).unwrap();
        message.force_complete(display, scale, &mut device).unwrap();
        assert_eq!(message.remaining_all().unwrap(), 0);
    }

    #[test]
    fn uncovered_message_character_uses_glyph_zero_and_reveals_later_text() {
        use cs2_runtime::message_object::MessagePlaneDisplay;

        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let font = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        let mut device = DesktopMessageDevice::default();
        device.bind_font("Test face", &font, 0).unwrap();
        let configuration = configuration("Test face", 0);
        let missing = '\u{e71a}';
        let selected = device.font(&configuration, missing, false, false, None).unwrap();
        assert!(!selected.font.has_character(missing));
        let placeholder = selected.font.rasterize_missing_glyph(24, false, false).unwrap();
        let glyph = device.rasterize_mask(&configuration, missing, 24, false, false, None).unwrap();
        assert_eq!(glyph.metrics(), placeholder.metrics());
        assert_eq!(glyph.alpha(), placeholder.alpha());
        assert!(glyph.alpha().iter().any(|&coverage| coverage > 0));
        assert!(glyph.advance() > 0);
        assert!(!device.font(&configuration, 'B', false, false, None).unwrap().missing);

        let mut message = MessageObject::new(-1, MessageEncoding::Unicode);
        let scale = Some(5);
        let source = "A\u{e71a}B";
        message.recreate(configuration.bytes(), scale, &mut device).unwrap();
        message.append(source.as_bytes()).unwrap();
        message.prepare(scale, &mut device).unwrap();
        assert_eq!(message.source(), source);
        let entries = &message.layout().unwrap().entries;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].size[0], glyph.advance());
        let [start, top] = entries[2].position;

        let display = MessagePlaneDisplay::Visible;
        message.start(0, display, 100, scale, &mut device).unwrap();
        message.force_complete(display, scale, &mut device).unwrap();
        assert_eq!(message.remaining_all().unwrap(), 0);
        let rendered = &device.surface(message.id()).unwrap().visible;
        let width = rendered.width() as usize;
        let start = start as usize;
        let top = top as usize;
        assert!(rendered.pixels().chunks_exact(width * 4).skip(top).take(24).any(|row| {
            row[start * 4..].chunks_exact(4).any(|pixel| pixel[3] > 0)
        }));

        let font = Arc::new(font);
        let file = GameFontFile::Archived(GameFontFace::decode(&font, "font/face.ttf"));
        let file_font = Arc::clone(&file.face().unwrap().font);
        device.resource_font_files.insert("face.ttf".into(), file);
        let file_configuration = self::configuration("face.ttf", 1);
        let glyph = device.rasterize_mask(&file_configuration, missing, 24, false, false, None).unwrap();
        let placeholder = file_font.rasterize_missing_glyph(24, false, false).unwrap();
        assert_eq!(glyph.metrics(), placeholder.metrics());
        assert_eq!(glyph.alpha(), placeholder.alpha());

        let invalid = GameFontFile::Archived(GameFontFace::decode(&Arc::new(Vec::new()), "font/invalid.ttf"));
        device.resource_font_files.insert("invalid.ttf".into(), invalid);
        let invalid_configuration = self::configuration("invalid.ttf", 1);
        let error = device.measure(&invalid_configuration, missing, 24).unwrap_err();
        assert!(error.to_string().contains("could not be decoded"));

        let file_configuration = self::configuration("missing-font.ttf", 1);
        let error = device.measure(&file_configuration, missing, 24).unwrap_err();
        assert!(error.to_string().contains("not found"));

        let device = DesktopMessageDevice {
            fonts: vec![LoadedFont {
                origin: Arc::new(FontOrigin::Resource("font/unnamed.ttf".into())),
                index: 0,
                bytes: Arc::clone(&font),
                rasterizer: Arc::default(),
            }].into(),
            ..DesktopMessageDevice::default()
        };
        let unnamed = self::configuration("", 0);
        let glyph = device.rasterize_mask(&unnamed, missing, 24, false, false, None).unwrap();
        assert_eq!(glyph.metrics(), placeholder.metrics());
        assert_eq!(glyph.alpha(), placeholder.alpha());
    }

    #[test]
    fn ansi_record_separator_preserves_source_and_paints_missing_glyph() {
        use cs2_runtime::message_object::MessagePlaneDisplay;

        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let font = fs::read(windows.join("Fonts/msgothic.ttc")).unwrap();
        let mut device = DesktopMessageDevice::default();
        device.bind_font("MS Gothic", &font, 0).unwrap();
        let encoding = MessageEncoding::Cp932;
        let defaults = MessageDefaults {
            font_name: "MS Gothic".encode_utf16().collect(),
            bold: false,
            shadow: 0,
            outline: 0,
            glyph_parameter: Some(128),
            gradual: false,
        };
        let proportional = defaults.configuration(encoding).unwrap();
        assert_eq!(device.measure(&proportional, '\u{001e}', 24).unwrap(), 0);
        let mut fixed_bytes = proportional.bytes().to_vec();
        fixed_bytes[0x80..0x84].copy_from_slice(&1u32.to_le_bytes());
        let fixed = MessageConfiguration::from_bytes(&fixed_bytes, encoding).unwrap();
        assert_eq!(device.measure(&fixed, '\u{001e}', 25).unwrap(), 13);
        let glyph = device.rasterize_mask(&proportional, '\u{001e}', 24, false, false, None).unwrap();
        assert!(glyph.alpha().iter().any(|&value| value > 0));

        let mut message = MessageObject::new(-1, encoding);
        let scale = Some(5);
        message.recreate(proportional.bytes(), scale, &mut device).unwrap();
        let source = b"\xc4\xd8\x1e\xa1\xad\xa1\xad\xa1\xa3";
        let text = "\u{5462}\u{001e}\u{2026}\u{2026}\u{3002}";
        message.append_decoded(source, text).unwrap();
        assert_eq!(message.source(), text);
        message.prepare(scale, &mut device).unwrap();
        let layout = message.layout().unwrap();
        assert_eq!(layout.entries[1].size[0], 0);
        assert_eq!(layout.entries[1].position[0], layout.entries[2].position[0]);
        let display = MessagePlaneDisplay::Visible;
        message.start(0, display, 100, scale, &mut device).unwrap();
        message.force_complete(display, scale, &mut device).unwrap();
        assert_eq!(message.remaining_all().unwrap(), 0);
        let unicode = configuration("MS Gothic", 0);
        assert!(device.measure(&unicode, '\u{001e}', 24).is_err());
        assert!(device.measure(&proportional, '\u{001d}', 24).is_err());
    }

    #[test]
    fn message_reveal_submits_new_pixels_only_when_enabled() {
        use cs2_runtime::message_object::MessagePlaneDisplay;

        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let font = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        let mut device = DesktopMessageDevice::default();
        device.bind_font("Arial", &font, 0).unwrap();

        let scale = Some(5);
        let mut bytes = configuration("Arial", 0).bytes().to_vec();
        bytes[8..12].copy_from_slice(&128u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&64u32.to_le_bytes());
        bytes[0x74..0x78].copy_from_slice(&7u32.to_le_bytes());
        let mut skipped_pixels = Vec::new();
        for (id, submit, force) in [(-1, true, true), (-2, true, false), (-3, false, false)] {
            bytes[0x128..0x12c].copy_from_slice(&u32::from(submit).to_le_bytes());
            let mut message = MessageObject::new(id, MessageEncoding::Unicode);
            message.recreate(&bytes, scale, &mut device).unwrap();
            message.append(b"ABC").unwrap();
            message.start(0, MessagePlaneDisplay::Visible, 100, scale, &mut device).unwrap();
            let start = device.snapshot_pixels(id).unwrap().submitted_rgba;
            assert!(start.chunks_exact(4).any(|pixel| pixel[3] != 0));
            if force {
                message.force_complete(MessagePlaneDisplay::Visible, scale, &mut device).unwrap();
                skipped_pixels = device.snapshot_pixels(id).unwrap().submitted_rgba;
                assert_ne!(skipped_pixels, start);
                continue;
            }
            message.frame_update(103, scale, &mut device).unwrap();
            assert_eq!(device.surface(id).unwrap().submitted.pixels(), start);
            message.frame_update(104, scale, &mut device).unwrap();
            if submit {
                assert_ne!(device.surface(id).unwrap().submitted.pixels(), start);
                assert_ne!(device.surface(id).unwrap().submitted.pixels(), skipped_pixels);
            }
            message.frame_update(107, scale, &mut device).unwrap();
            message.frame_update(108, scale, &mut device).unwrap();
            assert_eq!(message.remaining_all().unwrap(), 0);
            let surface = device.surface(id).unwrap();
            assert_eq!(surface.visible.pixels(), skipped_pixels);
            if submit {
                assert_eq!(surface.submitted.pixels(), skipped_pixels);
                assert!(surface.dirty.is_none());
            } else {
                assert_eq!(surface.submitted.pixels(), start);
                assert!(surface.dirty.is_some());
            }
        }
    }

    #[test]
    fn registered_face_reuses_only_the_matching_preloaded_rasterizer() {
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let bytes = Arc::new(fs::read(windows.join("Fonts/arial.ttf")).unwrap());
        let rasterizer = Arc::new(FontRasterizer::from_bytes(&bytes, 0).unwrap());
        let origin = Arc::new(FontOrigin::Resource("font/face.ttf".into()));
        let mut device = DesktopMessageDevice::default();
        device.fonts = vec![LoadedFont {
            origin: Arc::clone(&origin),
            index: 0,
            bytes: Arc::clone(&bytes),
            rasterizer: Arc::new(OnceLock::from(Some(Arc::clone(&rasterizer)))),
        }].into();

        let source = Arc::new(FontSource::Bytes(Arc::clone(&bytes)));
        device.register_sfnt(&bytes, Arc::clone(&source), &origin);
        device.register_sfnt(&bytes, source, &FontOrigin::Resource("other/face.ttf".into()));
        let selected = device.font(&configuration("Arial", 0), 'A', false, false, None).unwrap().font;
        assert!(Arc::ptr_eq(selected, &rasterizer));
        assert!(device.fallback_faces[1].font.get().is_none());
    }

    #[test]
    fn message_family_substitutes_a_real_face_for_punctuation_outside_cjk_blocks() {
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let font = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        let mut device = DesktopMessageDevice::default();
        device.bind_font("Fixture fallback", &font, 0).unwrap();
        let requested = configuration("Uninstalled game family", 0);
        let glyph = device.mask(&requested, '\u{2014}', 24, false, false).unwrap();
        assert!(glyph.alpha().iter().any(|&alpha| alpha != 0));
        assert!(!device.font(&requested, '\u{2014}', false, false, None).unwrap().missing);
        assert!(device.font_substitutions()[0].selected_name.to_lowercase().contains("arial"));
        let selected = device.font(&requested, '\u{10ffff}', false, false, None).unwrap();
        assert!(selected.missing);
        let glyph = device.mask(&requested, '\u{10ffff}', 24, false, false).unwrap();
        let placeholder = selected.font.rasterize_missing_glyph(24, false, false).unwrap();
        assert_eq!(glyph.alpha(), placeholder.alpha());
        let error = DesktopMessageDevice::default()
            .mask(&requested, '\u{10ffff}', 24, false, false).unwrap_err().to_string();
        assert!(error.contains("codepoint=U+10FFFF"));
        assert!(error.contains("requested_font=\"Uninstalled game family\""));
        assert!(error.contains("actual_font=\"<none>\""));
    }

    #[test]
    fn message_backend1_routes_active_loose_and_archived_game_fonts() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let fixture = FontFixture(std::env::temp_dir().join(format!("cs2-font-route-{nonce}")));
        for relative in ["inner/config", "inner/font", "inner/other", "font"] {
            fs::create_dir_all(fixture.0.join(relative)).unwrap();
        }
        fs::write(
            fixture.0.join("inner/config/startup.xml"),
            br#"<?xml version="1.0" encoding="UTF-8"?><document><INT><int00><int>font.int</int><dir>font</dir></int00></INT></document>"#,
        ).unwrap();
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let font = fs::read(windows.join("Fonts/arial.ttf")).unwrap();
        fs::write(fixture.0.join("inner/font/face.ttf"), &font).unwrap();
        fs::write(fixture.0.join("inner/font/ambiguous.ttf"), &font).unwrap();
        fs::write(fixture.0.join("inner/font/ambiguous.otf"), &font).unwrap();
        fs::write(fixture.0.join("inner/font/broken.ttf"), b"bad font").unwrap();
        fs::write(fixture.0.join("inner/other/outside.ttf"), &font).unwrap();
        fs::write(fixture.0.join("font/face.ttf"), b"outer decoy").unwrap();
        fs::write(fixture.0.join("font/outside.ttf"), &font).unwrap();
        let archive_entries = [
            (b"archived.ttf".as_slice(), font.as_slice()),
            (b"face.ttf".as_slice(), b"bad archive font".as_slice()),
        ];
        let mut archive = vec![0u8; 8 + 72 * archive_entries.len()];
        archive[..4].copy_from_slice(b"KIF\0");
        archive[4..8].copy_from_slice(&(archive_entries.len() as u32).to_le_bytes());
        for (index, (name, payload)) in archive_entries.into_iter().enumerate() {
            let entry = 8 + 72 * index;
            let offset = archive.len() as u32;
            archive[entry..entry + name.len()].copy_from_slice(name);
            archive[entry + 64..entry + 68].copy_from_slice(&offset.to_le_bytes());
            archive[entry + 68..entry + 72].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            archive.extend_from_slice(payload);
        }
        fs::write(fixture.0.join("inner/font.int"), archive).unwrap();

        let index = ResourceIndex::scan(&fixture.0).unwrap();
        assert!(index.startup_configuration().unwrap().is_some());
        let mut device = DesktopMessageDevice::default();
        device.load_game_font_files(&index);
        device.bind_font("Test family", &font, 0).unwrap();

        let by_file = device.mask(&configuration("FACE.TTF", 1), 'A', 24, false, false).unwrap();
        let by_family = device.mask(&configuration("TEST FAMILY", 0), 'A', 24, false, false).unwrap();
        let by_archive = device.mask(&configuration("ARCHIVED.TTF", 1), 'A', 24, false, false).unwrap();
        let by_archive_stem = device.mask(&configuration("Archived", 1), 'A', 24, false, false).unwrap();
        let by_loose_stem = device.mask(&configuration("Face", 1), 'A', 24, false, false).unwrap();
        assert!(by_file.alpha().iter().any(|&alpha| alpha != 0));
        assert_eq!(by_file.alpha(), by_family.alpha());
        assert_eq!(by_archive.alpha(), by_family.alpha());
        assert_eq!(by_archive_stem.alpha(), by_archive.alpha());
        assert_eq!(by_loose_stem.alpha(), by_file.alpha());
        let error = |name, character| {
            device.mask(&configuration(name, 1), character, 24, false, false).unwrap_err().to_string()
        };
        assert!(error("outside.ttf", 'A').contains("not found"));
        assert!(error("archived.otf", 'A').contains("not found"));
        assert!(error("ambiguous", 'A').contains("not found"));
        assert!(error("Test family", 'A').contains("not found"));
        assert!(error("broken.ttf", 'A').contains("could not be decoded"));
        let missing = '\u{10ffff}';
        let by_file = configuration("face.ttf", 1);
        let selected = device.font(&by_file, missing, false, false, None).unwrap();
        assert!(selected.missing);
        let glyph = device.mask(&by_file, missing, 24, false, false).unwrap();
        let placeholder = selected.font.rasterize_missing_glyph(24, false, false).unwrap();
        assert_eq!(glyph.alpha(), placeholder.alpha());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CompositedGlyphKey {
    mask: usize,
    compact_shadow: bool,
    doubled: bool,
    color: u32,
    shadow_color: u32,
    outline: bool,
    shadow: bool,
    shadow_offset: [i32; 2],
}

#[derive(Debug, Default)]
struct CompositedGlyphCache {
    frames: BTreeMap<CompositedGlyphKey, (GlyphMask, RgbaFrame, u64)>,
    order: BTreeMap<u64, CompositedGlyphKey>,
    newest: u64,
    bytes: usize,
    host_budget: Option<usize>,
}

const MAX_GLYPH_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_GLYPH_CACHE_ENTRIES: usize = 1024;

impl CompositedGlyphCache {
    fn trim(&mut self, bytes: usize, entries: usize) {
        while self.bytes > bytes || self.frames.len() > entries {
            let Some((_, old)) = self.order.pop_first() else { break; };
            if let Some((mask, frame, _)) = self.frames.remove(&old) {
                self.bytes -= mask.alpha().len() + frame.pixels().len();
            }
        }
    }

    fn get(&mut self, key: CompositedGlyphKey) -> Option<RgbaFrame> {
        let (_, frame, last_used) = self.frames.get_mut(&key)?;
        if *last_used != self.newest {
            self.order.remove(last_used);
            self.newest += 1;
            *last_used = self.newest;
            self.order.insert(self.newest, key);
        }
        Some(frame.clone())
    }

    fn insert(&mut self, key: CompositedGlyphKey, glyph: &GlyphMask, frame: &RgbaFrame) {
        let budget = self.host_budget.unwrap_or(MAX_GLYPH_CACHE_BYTES).min(MAX_GLYPH_CACHE_BYTES);
        let size = glyph.alpha().len().saturating_add(frame.pixels().len());
        if size > budget || budget == 0 { return; }
        self.trim(budget - size, MAX_GLYPH_CACHE_ENTRIES - 1);
        // Retaining the underlying alpha allocation keeps its address unique
        // even after the original font's mask cache has evicted this glyph.
        self.newest += 1;
        self.frames.insert(key, (glyph.clone(), frame.clone(), self.newest));
        self.order.insert(self.newest, key);
        self.bytes += size;
    }
}

#[test]
fn composited_glyph_hits_protect_recent_entries_from_eviction() -> anyhow::Result<()> {
    let glyph = GlyphMask::from_alpha(1, 1, vec![255])?;
    let frame = RgbaFrame::from_rgba8(1, 1, vec![255; 4])?;
    let key = |color| CompositedGlyphKey {
        mask: glyph.alpha().as_ptr() as usize,
        compact_shadow: false,
        doubled: false,
        color,
        shadow_color: 0,
        outline: false,
        shadow: false,
        shadow_offset: [0; 2],
    };
    let mut cache = CompositedGlyphCache::default();
    for color in 0..1024 { cache.insert(key(color), &glyph, &frame); }
    assert!(cache.get(key(0)).is_some());
    cache.insert(key(1024), &glyph, &frame);
    assert!(cache.get(key(1)).is_none());
    assert!(cache.get(key(0)).is_some());
    assert!(cache.get(key(1024)).is_some());
    assert_eq!(cache.bytes, 1024 * 5);
    Ok(())
}

/// Message-specific effect path. Canvas's generic outline uses a maximum;
/// this documented legacy path accumulates three horizontal and then three
/// vertical Alpha samples, saturating after each pass.
pub(super) fn paint_message_user_glyph(
    target: &mut Canvas,
    mapped: &MessageUserGlyph,
    position: [i32; 2],
    size: u32,
    shadow_color: u32,
    effects: GlyphEffects,
) -> Result<[i32; 4]> {
    if size == 0 {
        return Ok([0; 4]);
    }
    let glyph = scale_user_glyph(mapped, size)?;
    paint_glyph_pixels(
        target,
        position,
        [1, 1, size as i32, size as i32],
        size,
        shadow_color,
        effects,
        None,
        |foreground, width, height| {
            let size = size as usize;
            for y in 0..size.min(height - 1) {
                for x in 0..size.min(width - 1) {
                    let from = (y * size + x) * 4;
                    let to = ((y + 1) * width + x + 1) * 4;
                    let pixel = &glyph.bgra[from..from + 4];
                    foreground[to..to + 4].copy_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
            }
        },
    )
}

pub(super) fn paint_message_mask(
    device: &DesktopMessageDevice,
    target: &mut Canvas,
    glyph: &GlyphMask,
    position: [i32; 2],
    size: u32,
    color: u32,
    shadow_color: u32,
    effects: GlyphEffects,
) -> Result<[i32; 4]> {
    paint_font_glyph(
        target,
        glyph,
        position,
        size,
        color,
        shadow_color,
        effects,
        false,
        Some(&device.composited_glyphs),
    )
}

fn paint_font_glyph(
    target: &mut Canvas,
    glyph: &GlyphMask,
    position: [i32; 2],
    size: u32,
    color: u32,
    shadow_color: u32,
    effects: GlyphEffects,
    doubled: bool,
    cache: Option<&RefCell<CompositedGlyphCache>>,
) -> Result<[i32; 4]> {
    if glyph.width() == 0 || glyph.height() == 0 {
        return Ok([0; 4]);
    }
    let rgb = [color as u8, (color >> 8) as u8, (color >> 16) as u8];
    let offset = [glyph.metrics().bearing_x, glyph.metrics().bearing_y];
    let cached = cache.map(|cache| (cache, CompositedGlyphKey {
        mask: glyph.alpha().as_ptr() as usize,
        compact_shadow: size < 20,
        doubled,
        color: color & 0x00ff_ffff,
        shadow_color: shadow_color & 0x00ff_ffff,
        outline: effects.outline,
        shadow: effects.shadow,
        shadow_offset: effects.shadow_offset,
    }, glyph));
    paint_glyph_pixels(
        target,
        position,
        [
            offset[0],
            offset[1],
            glyph.width() as i32,
            glyph.height() as i32,
        ],
        size,
        shadow_color,
        effects,
        cached,
        |pixels, width, height| {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[..3].copy_from_slice(&rgb);
            }
            for y in 0..glyph.height() {
                let dy = i64::from(offset[1]) + i64::from(y);
                if dy < 0 || dy >= height as i64 {
                    continue;
                }
                for x in 0..glyph.width() {
                    let dx = i64::from(offset[0]) + i64::from(x);
                    if dx < 0 || dx >= width as i64 {
                        continue;
                    }
                    let source = y as usize * glyph.width() as usize + x as usize;
                    let alpha = glyph.alpha()[source];
                    let alpha = if doubled { alpha.saturating_mul(2) } else { alpha };
                    pixels[(dy as usize * width + dx as usize) * 4 + 3] = alpha;
                }
            }
        },
    )
}

fn paint_glyph_pixels(
    target: &mut Canvas,
    position: [i32; 2],
    extent: [i32; 4],
    font_size: u32,
    shadow_color: u32,
    effects: GlyphEffects,
    cached: Option<(&RefCell<CompositedGlyphCache>, CompositedGlyphKey, &GlyphMask)>,
    write_foreground: impl FnOnce(&mut [u8], usize, usize),
) -> Result<[i32; 4]> {
    let shadow = if effects.shadow {
        let offset = effects.shadow_offset.map(|value| {
            if font_size < 20 {
                value.wrapping_add(1) >> 1
            } else {
                value
            }
        });
        if offset.iter().any(|&value| value < 0) {
            return Err(invalid(
                "message shadow offset would access before its glyph surface",
            ));
        }
        Some(offset.map(|value| value as usize))
    } else {
        None
    };
    // Paint bounds use raw shadow offsets, including disabled effects and
    // small fonts whose effective shadow processing uses halved offsets.
    let right = extent[0]
        .wrapping_add(extent[2])
        .wrapping_add(effects.shadow_offset[0])
        .wrapping_add(2);
    let bottom = extent[1]
        .wrapping_add(extent[3])
        .wrapping_add(effects.shadow_offset[1])
        .wrapping_add(2);
    let bounds = [0, 0, right, bottom];
    let Some(clip) = clipped_bounds(target, position, bounds) else {
        return Ok(bounds);
    };
    let frame = match cached.and_then(|(cache, key, _)| {
        cache.borrow_mut().get(key)
    }) {
        Some(frame) => frame,
        None => {
            let frame = bake_glyph_pixels(right, bottom, shadow_color, effects.outline, shadow, write_foreground)?;
            if let Some((cache, key, mask)) = cached {
                cache.borrow_mut().insert(key, mask, &frame);
            }
            frame
        }
    };
    let mut options = ImageDrawOptions::new(Point::new(position[0], position[1]));
    options.clip = Some(clip);
    target
        .draw_frame(&frame, &options)
        .map_err(|_| invalid("message composited glyph pixel submission failed"))?;
    Ok(bounds)
}

fn bake_glyph_pixels(
    right: i32,
    bottom: i32,
    shadow_color: u32,
    outline: bool,
    shadow: Option<[usize; 2]>,
    write_foreground: impl FnOnce(&mut [u8], usize, usize),
) -> Result<RgbaFrame> {
    let _effect = TextTimer::new(TextStage::GlyphEffects);
    // The outline reads one pixel past the submitted right and bottom edges.
    // Shadow reads only from above or to the left, including same-row overlap.
    let padding = usize::from(outline);
    let width = (right as usize + padding).min(GLYPH_SIDE);
    let height = (bottom as usize + padding).min(GLYPH_SIDE);
    let mut foreground = vec![0; width * height * 4];
    write_foreground(&mut foreground, width, height);
    if outline || shadow.is_some() {
        let mut result = vec![0; width * height * 4];
        // AABBGGRR's low bytes enter BGRA without swapping for the effect
        // plane. In RGBA storage this deliberately reverses shadow red/blue.
        let shadow_rgb = [
            (shadow_color >> 16) as u8,
            (shadow_color >> 8) as u8,
            shadow_color as u8,
        ];
        for pixel in result.chunks_exact_mut(4) {
            pixel[..3].copy_from_slice(&shadow_rgb);
        }
        if outline {
            let mut horizontal = vec![0u8; width * height];
            for y in 0..height {
                for x in 0..width {
                    let alpha = |column: usize| u16::from(foreground[(y * width + column) * 4 + 3]);
                    let sum = alpha(x)
                        + if x > 0 { alpha(x - 1) } else { 0 }
                        + if x + 1 < width { alpha(x + 1) } else { 0 };
                    horizontal[y * width + x] = sum.min(255) as u8;
                }
            }
            for y in 0..height {
                for x in 0..width {
                    let alpha = |row: usize| u16::from(horizontal[row * width + x]);
                    let sum = alpha(y)
                        + if y > 0 { alpha(y - 1) } else { 0 }
                        + if y + 1 < height { alpha(y + 1) } else { 0 };
                    result[(y * width + x) * 4 + 3] = sum.min(255) as u8;
                }
            }
        }
        if let Some([dx, dy]) = shadow {
            if dx < width && dy < height {
                for y in (0..height - dy).rev() {
                    for x in 0..width - dx {
                        let from = (y * width + x) * 4 + 3;
                        let to = ((y + dy) * width + x + dx) * 4 + 3;
                        // Reads result[from] at this instant: horizontal
                        // overlap intentionally observes earlier writes.
                        result[to] = (u16::from(result[to])
                            + u16::from(result[from])
                            + u16::from(foreground[from]))
                        .min(255) as u8;
                    }
                }
            }
        }
        let foreground = RgbaFrame::from_rgba8(width as u32, height as u32, foreground)
            .map_err(|_| invalid("message foreground surface construction failed"))?;
        let mut effects_canvas = Canvas::from_rgba8(width as u32, height as u32, result)
            .map_err(|_| invalid("message effect surface construction failed"))?;
        effects_canvas
            .draw_frame(&foreground, &ImageDrawOptions::new(Point::default()))
            .map_err(|_| invalid("message foreground/effect composition failed"))?;
        Ok(effects_canvas.into_frame())
    } else {
        RgbaFrame::from_rgba8(width as u32, height as u32, foreground)
            .map_err(|_| invalid("message composited glyph frame construction failed"))
    }
}

fn tint_message_rgba(pixels: &mut [u8], tint: u32) {
    let [alpha, red, green, blue] = tint.to_be_bytes();
    let channels = [red, green, blue, alpha].map(u16::from);
    for pixel in pixels.chunks_exact_mut(4) {
        for (value, channel) in pixel.iter_mut().zip(channels) {
            *value = ((u16::from(*value) * channel + 127) / 255) as u8;
        }
    }
}

/// Shared by old and new text planes. ARGB plane color modulates sampled RGBA;
/// the optional overlay is the ordinary command59 vertex-color override, not
/// an additive text recoloring operation. The retained source stays untouched.
pub(super) struct MessagePlaneSnapshot {
    pub(super) frame: RgbaFrame,
    pub(super) node: super::SceneNode,
    pub(super) offset: [i32; 2],
    pub(super) registered_size: [u32; 2],
    pub(super) tint: u32,
}

impl MessagePlaneSnapshot {
    pub(super) fn draw(&self, target: &mut Canvas) -> anyhow::Result<()> {
        draw_message_plane_with_tint(target, self.frame.clone(), &self.node,
            self.offset, self.registered_size, self.tint)
    }
}

#[cfg(test)]
mod message_snapshot_tests {
    use super::*;

    #[test]
    fn submitted_message_snapshot_renders_identically_on_an_independent_worker() -> anyhow::Result<()> {
        let mut node = crate::SceneNode::new(41, 48, 0, "message".into());
        node.visible = true;
        node.initialized = true;
        node.size = [6.0, 4.0];
        node.position = [4.0, 1.0, 9.0];
        node.scale = [-1.0, 1.0, 1.0];
        let frame = RgbaFrame::from_rgba8(3, 2,
            vec![255, 0, 0, 255, 0, 255, 0, 127, 0, 0, 255, 91,
                 9, 8, 7, 0, 111, 57, 3, 211, 71, 81, 91, 255])?;
        let snapshot = MessagePlaneSnapshot {
            frame: frame.clone(), node: node.clone(), offset: [-1, 2],
            registered_size: [3, 2], tint: 0xc0a0e080,
        };
        let mut expected = Canvas::new(11, 8)?;
        draw_message_plane_with_tint(&mut expected, frame, &node, [-1, 2], [3, 2], 0xc0a0e080)?;
        node.visible = false;
        node.position = [100.0; 3];
        let actual = std::thread::spawn(move || -> anyhow::Result<Canvas> {
            let mut canvas = Canvas::new(11, 8)?;
            snapshot.draw(&mut canvas)?;
            Ok(canvas)
        }).join().expect("message worker")?;
        assert_eq!(actual.pixels(), expected.pixels());
        assert!(actual.pixels().iter().any(|&byte| byte != 0));
        Ok(())
    }
}

pub(super) fn draw_message_plane(
    target: &mut Canvas,
    frame: RgbaFrame,
    node: &super::SceneNode,
    offset: [i32; 2],
    registered_size: [u32; 2],
) -> Result<()> {
    draw_message_plane_with_tint(target, frame, node, offset, registered_size, message_plane_tint(node))
        .map_err(|error| error.downcast::<ScriptError>()
            .unwrap_or_else(|_| invalid("message plane scaled/color pixel composition failed")))
}

pub(super) fn message_plane_tint(node: &super::SceneNode) -> u32 {
    if node.overlay_color != 0 { node.overlay_color } else { node.color }
}

pub(super) fn draw_message_plane_with_tint(
    target: &mut Canvas,
    frame: RgbaFrame,
    node: &super::SceneNode,
    offset: [i32; 2],
    registered_size: [u32; 2],
    color: u32,
) -> anyhow::Result<()> {
    if !node.visible {
        return Ok(());
    }
    if node
        .position
        .iter()
        .chain(node.scale.iter())
        .chain(node.size.iter())
        .any(|value| !value.is_finite())
    {
        return Err(invalid(
            "message plane transform contains nonfinite coordinates",
        ).into());
    }
    if frame.width() == 0 || frame.height() == 0 || node.scale[0] == 0.0 || node.scale[1] == 0.0 {
        // Degenerate geometry draws no pixels but retains text/reveal state.
        return Ok(());
    }
    let geometry = if node.initialized {
        node.size
    } else {
        [registered_size[0] as f32, registered_size[1] as f32]
    };
    if geometry[0] == 0.0 || geometry[1] == 0.0 {
        return Ok(());
    }
    let scale = [
        node.scale[0] * geometry[0] / frame.width() as f32,
        node.scale[1] * geometry[1] / frame.height() as f32,
    ];
    let mut options = ImageDrawOptions::new(Point::new(
        (node.position[0] as i32).wrapping_add(offset[0]),
        (node.position[1] as i32).wrapping_add(offset[1]),
    ));
    options.scale_x = scale[0];
    options.scale_y = scale[1];
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    if super::gpu_raster::draw_image_with_tint(target, &frame, &options, color) {
        return Ok(());
    }
    let tinted = if color == u32::MAX {
        frame
    } else {
        let mut pixels = frame.pixels().to_vec();
        tint_message_rgba(&mut pixels, color);
        RgbaFrame::from_rgba8(frame.width(), frame.height(), pixels)
            .map_err(|_| invalid("message plane tinted frame allocation failed"))?
    };
    target.try_pixels()?;
    // Canvas already supports signed/mirrored scales and clips to the viewport.
    // An unscaled registration rectangle would incorrectly cut enlarged text.
    target
        .draw_frame(&tinted, &options)
        .map_err(|_| invalid("message plane scaled/color pixel composition failed").into())
}
