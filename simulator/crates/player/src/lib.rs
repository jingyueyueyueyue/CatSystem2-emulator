use anyhow::{Context, Result, bail};
use cs2_formats::{
    AnmFile, ConfigXml, CssFile, CstlTable, HgFile,
};
use cs2_renderer::FrameSnapshot;
use cs2_renderer::{
    Canvas, Color, FrameFilter, FrameMetadata, HgFrameAttributes, ImageDrawOptions,
    ParticlePoint, Point, Rect, RenderCommand, RenderNode, RenderQueue, RgbaFrame,
};
use cs2_runtime::{
    AudioChannel, AudioHost, AudioRequest, FileSaveStore, GameRoot, GameScan, InputEvent,
    InputHost, InputKey,
    ResourceIndex, RuntimeError, RuntimeState, SaveHost, ScanDiagnosticLevel, ScriptState,
};
use cs2_script::{
    CstDocument, DisplayState, FesDocument, Host, ImageAnimation, KcsProgram, NativeReturn, Step, Vm,
};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

mod text;
use text::load_font;
mod audio;
mod audio_workers;
mod audio_decode;
mod wav_decode;
mod audio_control;
#[cfg(target_os = "android")]
mod audio_android;
pub use audio_decode::{AudioCodec, AudioProbe, DecodedAudio};
pub use audio_control::{set_playback_properties, set_playback_repeat_count};
mod sound_native;
mod sound_control;
mod sound_async;
mod sound_task;
mod reserved_native;
mod sound_legacy;
mod sound_loop_table;
mod sound_media;
mod sound_sidecar;
mod sound_signal;
mod sound_queries;
mod sound_speech;
mod sound_speech_load;
mod speech_openjtalk;
mod speech_table;
mod media_wrapper_native;
pub use sound_speech::{
    SpeechConfiguration, SpeechConfigurationHost, SpeechPcm, SpeechSynthesisParameters,
};
mod resource_category_native;
mod resource_direct_native;
pub use resource_direct_native::ImageRecordPolicy;
mod media_clock;
mod media_process;
mod media_input;
mod movie;
#[cfg(target_os = "android")]
mod movie_android;
mod movie_audio;
mod movie_native;
mod movie_plane;
mod movie_plane_native;
mod movie_plane_render;
pub use movie_plane_render::MoviePlaneProjection;
mod scene_render_jobs;
mod data_services;
mod compatibility_policy;
mod declared_compatibility;
mod compatibility_digest;
mod language_native;
mod language_platform;
mod language_adapters;
mod message_native;
mod message_backend;
mod message_platform;
mod legacy_text_native;
mod ordinary_native;
mod ordinary_pair_table;
mod resource_preload;
mod resource_memory;
mod script_prefetch;
mod name_table_format;
mod image_native;
mod image_export_native;
mod image_import;
pub use image_import::HostImageImportRequest;
mod image_manager;
mod image_pixels;
mod image_blit;
mod image_transform_native;
mod image_resample;
mod database_native;
mod image_global_blit;
mod emote_native;
mod effekseer_native;
mod emocon_native;
mod string_native;
mod file_native;
mod portable_host;
pub use portable_host::{HostFrameTiming, HostPresentationFrame, HostPresentationTracker, HOST_ABI_SIGNATURE, HOST_FRAME_TIMING_PHASES};
mod perf_detail;
mod visual_progress;
mod host_work_budget;
pub mod host_pacing;
pub use perf_detail::HostPerfDetails;
use portable_host::{HostPhase, measure_host_operation, measure_host_phase, measure_script_detail};
#[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
mod gpu_raster;
mod vm_context_native;
mod achievement_native;
pub use achievement_native::LocalAchievement;
mod window_control;
pub use window_control::HostWindowRequest;
mod fes_window;
pub use fes_window::{HostCursorImage, HostTextEntry};
mod ui_resources;
mod settings_menu_native;
pub use settings_menu_native::{HostEffectSettings, HostGameMenu, HostInputPanel, HostMenuConfirmation, HostMenuItem, HostSettingControl, HostSettingKind, HostSettingsEdit, HostSettingsPage};
mod legacy_utate_native90;
mod plane_native;
mod native_tasks;
pub(crate) use native_tasks::render_tasks;
use native_tasks::OwnedTaskBuffers;
pub use native_tasks::{MessageListSnapshot, MessageListView, SceneToolSnapshot, SceneToolView};
mod javascript_native;
mod host_adapter;
mod fes_driver;
mod fes_common;
mod fes_tasks;
mod fes_image_cache;
mod resource_workers;
mod fes_task_platform;
mod fes_media;
mod fes_motion;
mod fes_controls;
mod fes_text;
mod fes_sound;
mod fes_globals;
mod fes_gallery;
mod fes_settings;
mod configuration;
mod save_native;
mod css_task_native;
mod css_dae;
mod css_model;
mod css_model_render;
mod css_model_shader;
mod backlog_native;
mod cst_context_native;
mod cst_legacy_choice;
mod story_semantics;
#[cfg(feature = "diagnostics")]
mod story_trace;
#[cfg(feature = "diagnostics")]
pub use story_trace::story_trace_08::Eye08Body;
#[cfg(feature = "diagnostics")]
pub use story_trace::story_trace_14::Grisaia14Body;
#[cfg(feature = "diagnostics")]
pub use story_trace::story_trace_18::CampanellaWait;
#[cfg(feature = "diagnostics")]
pub use story_trace::story_trace_12::HatsumiraPage;
mod cst_window_native;
mod cst_state;
mod system_open_native;
mod dialog_native;
pub use dialog_native::HostDialogRequest;
pub use system_open_native::{PendingSystemOpen, SystemOpenHandler, SystemOpenRequest};
mod wallpaper_native;
mod tweet_native;
mod tweet_worker;
mod tweet_protocol;
mod tweet_platform;
mod tweet_host;
pub use tweet_host::tweet_character_count;
pub use wallpaper_native::{WallpaperApplyHandler, WallpaperExportPrompt,
    WallpaperExportRequest, WallpaperExportSelection};
mod calendar_native;
mod clipboard_native;
mod frame_capture;
mod scene_compositor;
mod scene_snapshot;
mod dictionary_native;
mod task_wrapper_native;
mod top_task_native;
mod coordinate_native;
mod word_pair_native;
mod fes_draw;
mod list_native;
mod canvas_native;
mod transition_native;
mod fes_services;
mod fes_particle;
mod fes_save_panel;
mod motion_vm;
mod mt19937;
mod particle_vm;
mod particle_plugin;
mod particle_plugin_digest;
mod particle_rain_field;
mod particle_burst;
mod particle_native;
mod particle_external;
mod campanella_canvas;
mod campanella_canvas_native;
mod particle_render;

pub use cs2_runtime::message_object::ScriptTextEncoding;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicEvent {
    pub frame: u64,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedEntry {
    pub name: String,
    pub kind: String,
    pub byte_length: usize,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SceneNode {
    pub id: u32,
    pub kind: u32,
    pub parent: u32,
    pub name: String,
    pub size: [f32; 2],
    pub position: [f32; 3],
    pub scale: [f32; 3],
    pub color: u32,
    pub overlay_color: u32,
    pub visible: bool,
    pub initialized: bool,
    fes_block_name: Vec<u8>,
    fes_object_prefix: Vec<u8>,
    fes_bank: u32,
    fes_parameters: Arc<[i32; 512]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParticleSnapshot {
    pub frame: u64,
    pub objects: usize,
    pub points: Vec<ParticlePoint>,
}

#[derive(Clone, Debug, Default)]
enum ParticlePoints {
    #[default]
    Empty,
    Explicit(Arc<[ParticlePoint]>),
    Rendered(Arc<particle_vm::ParticleRenderSnapshot>),
}

impl ParticlePoints {
    fn append_to(&self, points: &mut Vec<ParticlePoint>) -> Result<()> {
        match self {
            Self::Empty => {}
            Self::Explicit(source) => points.extend_from_slice(source),
            Self::Rendered(source) => points.extend(particle_native::snapshot_points(source)?),
        }
        Ok(())
    }
}

#[derive(Default)]
struct PublishedParticles {
    frame: u64,
    objects: usize,
    points: Vec<ParticlePoints>,
}

impl PublishedParticles {
    fn report(&self) -> Result<ParticleSnapshot> {
        let mut points = Vec::new();
        for source in &self.points { source.append_to(&mut points)?; }
        Ok(ParticleSnapshot { frame: self.frame, objects: self.objects, points })
    }
}

#[derive(Debug)]
struct ParticleObjectState {
    program_name: String,
    image_name: String,
    grid_count: u32,
    position: Point,
    color: Color,
    depth_bits: u32,
    opacity: u32,
    enabled: bool,
    parameters: [u8; 128],
    transform_source: u32,
    coordinate_group: u32,
    elapsed: u32,
    points: ParticlePoints,
    runner: Option<particle_vm::ParticleVm>,
    plugin: Option<particle_plugin::ParticlePlugin>,
    texture: Option<RgbaFrame>,
    rendered: Option<Arc<particle_vm::ParticleRenderSnapshot>>,
    external_draw: u32,
    creation_config: Vec<u8>,
    external_extent_bound: bool,
}

impl ParticleObjectState {
    fn new(
        program_name: String,
        image_name: String,
        grid_count: u32,
        parameters: [u8; 128],
    ) -> Self {
        Self {
            program_name,
            image_name,
            grid_count,
            position: Point::default(),
            color: Color::rgba(255, 255, 255, 255),
            depth_bits: 0,
            opacity: 256,
            enabled: false,
            parameters,
            transform_source: u32::MAX,
            coordinate_group: 0,
            elapsed: 0,
            points: ParticlePoints::Empty,
            runner: None,
            plugin: None,
            texture: None,
            rendered: None,
            external_draw: 0,
            creation_config: Vec::new(),
            external_extent_bound: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct SoundChannelState {
    #[serde(skip)]
    pending_start: Option<sound_async::PendingSoundStart>,
    resource: Option<String>,
    handle: Option<u64>,
    looped: bool,
    paused: bool,
    selector: u32,
    duration_frames: u32,
    repeat_remaining: u32,
    volume: u32,
    pan: i32,
    volume_fade: Option<audio_control::AudioFade>,
    pan_fade: Option<audio_control::AudioFade>,
    fade_clock: u32,
    #[serde(with = "audio_decode::checkpoint::optional")]
    prepared_audio: Option<Arc<audio_decode::PreparedAudio>>,
    task: sound_task::SoundTaskChannel,
}

#[derive(Debug, Clone, PartialEq, Eq, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct SoundGroup {
    key: u32,
    id: u32,
    label: Vec<u8>,
    range: [i32; 2],
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct DesktopSoundPart {
    xml_key: Vec<u8>,
    name: Vec<u8>,
    type_name: Vec<u8>,
    file_prefix: Vec<u8>,
    archive: Vec<u8>,
    id: i32,
    same_id: i32,
    master_volume: i32,
    volume: i32,
    voice_volume: i32,
    skip_volume: i32,
    system_voice: i32,
    play_enabled: i32,
    mute: i32,
    voice_mute: i32,
    defaults: DesktopSoundDefaults,
    children: Vec<DesktopSoundPart>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DesktopSoundDefaults {
    volume: Option<i32>,
    play: Option<i32>,
    system_voice: Option<i32>,
    voice_volume: Option<i32>,
    mute: Option<i32>,
    voice_mute: Option<i32>,
}

#[derive(Debug, Clone, Default)]
struct DesktopSoundConfig {
    source_loaded: bool,
    parts: Vec<DesktopSoundPart>,
    master_volume: Option<i32>,
    master_play_enabled: Option<i32>,
    master_system_voice: Option<i32>,
    master_voice_volume: Option<i32>,
    master_skip_volume: Option<i32>,
    master_mute: i32,
    master_voice_mute: i32,
    defaults: DesktopSoundDefaults,
    user_overrides: BTreeMap<Vec<u8>, DesktopSoundOverride>,
}

#[derive(Debug, Clone, Copy, Default)]
struct DesktopSoundOverride {
    volume: Option<i32>,
    voice_volume: Option<i32>,
    mute: Option<i32>,
}

#[derive(Debug, Clone)]
struct SoundXmlNode {
    name: Vec<u8>,
    text: Vec<u8>,
    children: Vec<SoundXmlNode>,
}

#[derive(Debug, Clone)]
struct DesktopImageResource {
    image: RgbaFrame,
    geometry: image_manager::ResourceGeometry,
    owner: Option<u32>,
    references: usize,
    has_source_layer: bool,
    updated: bool,
    uses_alpha: bool,
    auxiliary: u32,
    attributes: BTreeMap<u32, [u32; 5]>,
}

use cs2_runtime::backlog::Backlog as DesktopBacklog;

#[derive(Debug, Clone)]
struct DesktopRecordStack {
    stride: u32,
    count: u32,
    growth: u32,
    capacity: u32,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputRegionState {
    words: [u32; 15],
}

impl InputRegionState {
    fn id(self) -> u32 {
        self.words[0]
    }

    fn bounds(self) -> [i32; 4] {
        self.words[3..7]
            .iter()
            .map(|value| *value as i32)
            .collect::<Vec<_>>()
            .try_into()
            .expect("input region bounds contain four values")
    }

    fn contains(self, point: [i32; 2]) -> bool {
        let [left, top, right, bottom] = self.bounds();
        left <= point[0] && point[0] < right && top <= point[1] && point[1] < bottom
    }
}

#[derive(Debug, Clone)]
struct DesktopInputTask {
    owner_id: Option<u32>,
    alive: bool,
    regions: Vec<InputRegionState>,
    key_masks: [[u32; 4]; 80],
    key_enabled: [bool; 80],
    pointer_position: [i32; 2],
    cursor_requested: u32,
    auto_hide: u32,
    idle_limit: u32,
    wheel_repeat: u32,
    selected_region: Option<u32>,
}

impl Default for DesktopInputTask {
    fn default() -> Self {
        Self {
            owner_id: None,
            alive: true,
            regions: Vec::new(),
            key_masks: [[0; 4]; 80],
            key_enabled: [true; 80],
            pointer_position: [0; 2],
            cursor_requested: 1,
            auto_hide: 0,
            idle_limit: 0,
            wheel_repeat: 0,
            selected_region: None,
        }
    }
}

impl Default for SoundChannelState {
    fn default() -> Self {
        Self {
            pending_start: None,
            resource: None,
            handle: None,
            looped: false,
            paused: false,
            selector: 1,
            duration_frames: 0,
            repeat_remaining: 0,
            volume: 100,
            pan: 0,
            volume_fade: None,
            pan_fade: None,
            fade_clock: 0,
            prepared_audio: None,
            task: sound_task::SoundTaskChannel::default(),
        }
    }
}

impl DesktopSoundConfig {
    fn system_voice_enabled(&self, path: &[i32]) -> i32 {
        self.path_value(path, 1, |part| part.system_voice)
    }

    fn play_enabled(&self, path: &[i32]) -> i32 {
        self.path_value(path, 1, |part| part.play_enabled)
    }

    fn volume(&self, path: &[i32]) -> i32 {
        self.path_value(path, 100, |part| part.volume)
    }

    fn group_part(&self, name: &[u8]) -> Option<&DesktopSoundPart> {
        self.find_path(name, SoundMatch::Name).last().copied()
    }

    fn type_part(&self, name: &[u8]) -> Option<&DesktopSoundPart> {
        self.find_path(name, SoundMatch::Type).last().copied()
    }

    fn file_part(&self, name: &[u8]) -> Option<&DesktopSoundPart> {
        self.find_path(name, SoundMatch::Prefix).last().copied()
    }

    fn group_volume(&self, name: &[u8]) -> i32 {
        self.group_part(name).map_or(100, |part| part.volume)
    }

    fn group_voice_volume(&self, name: &[u8]) -> i32 {
        self.group_part(name).map_or(100, |part| part.voice_volume)
    }

    fn effective_file_volume(&self, name: &[u8], voice: bool) -> Option<i32> {
        if self.master_mute != 0 && self.master_mute != -1 {
            return Some(0);
        }
        let mut volume = 100_i32;
        for part in self.find_path(name, SoundMatch::Prefix).iter().rev() {
            volume = if part.mute == 0 && (!voice || part.voice_mute == 0) {
                let value = if voice {
                    part.voice_volume
                } else {
                    part.volume
                };
                value.wrapping_mul(volume) / 100
            } else {
                0
            };
            volume = part.master_volume.wrapping_mul(volume) / 100;
        }
        let volume = self
            .user_overrides
            .get(&normalize_sound_name(name))
            .and_then(|override_value| {
                if voice {
                    override_value.voice_volume
                } else {
                    override_value.volume
                }
            })
            .unwrap_or(volume);
        self.master_volume
            .map(|master| master.wrapping_mul(volume) / 100)
    }

    fn override_value(&self, name: &[u8], field: u32) -> Option<i32> {
        let value = self.user_overrides.get(&normalize_sound_name(name))?;
        match field {
            0 => value.volume,
            1 => value.voice_volume,
            2 => value.mute,
            _ => None,
        }
    }

    fn set_override(&mut self, name: &[u8], field: u32, value: i32) {
        let entry = self
            .user_overrides
            .entry(normalize_sound_name(name))
            .or_default();
        match field {
            0 => entry.volume = Some(value),
            1 => entry.voice_volume = Some(value),
            2 => entry.mute = Some(value),
            _ => {}
        }
    }

    fn load_overrides(&mut self, root: &Path) {
        let Ok(bytes) = fs::read(root.join("soundconf.override")) else {
            return;
        };
        if bytes.get(..8) != Some(b"CS2SOVR\0") || bytes.len() < 12 {
            return;
        }
        let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut cursor = 12usize;
        for _ in 0..count {
            let Some(length_bytes) = bytes.get(cursor..cursor + 4) else {
                break;
            };
            let length = u32::from_le_bytes(length_bytes.try_into().unwrap()) as usize;
            cursor += 4;
            let Some(name) = bytes.get(cursor..cursor + length) else {
                break;
            };
            cursor += length;
            let Some(fields) = bytes.get(cursor..cursor + 12) else {
                break;
            };
            cursor += 12;
            let mut override_value = DesktopSoundOverride::default();
            for (slot, target) in [
                (0, &mut override_value.volume),
                (1, &mut override_value.voice_volume),
                (2, &mut override_value.mute),
            ] {
                let value = i32::from_le_bytes(
                    fields[slot * 4..slot * 4 + 4]
                        .try_into()
                        .expect("sound override field has four bytes"),
                );
                if value != i32::MIN {
                    *target = Some(value);
                }
            }
            self.user_overrides
                .insert(normalize_sound_name(name), override_value);
        }
    }

    fn save_overrides(&self, root: &Path) -> Result<()> {
        let mut bytes = Vec::from(&b"CS2SOVR\0"[..]);
        bytes.extend_from_slice(
            &u32::try_from(self.user_overrides.len())
                .map_err(|_| anyhow::anyhow!("sound override count exceeds DWORD"))?
                .to_le_bytes(),
        );
        for (name, value) in &self.user_overrides {
            bytes.extend_from_slice(
                &u32::try_from(name.len())
                    .map_err(|_| anyhow::anyhow!("sound override name exceeds DWORD"))?
                    .to_le_bytes(),
            );
            bytes.extend_from_slice(name);
            for field in [value.volume, value.voice_volume, value.mute] {
                bytes.extend_from_slice(&field.unwrap_or(i32::MIN).to_le_bytes());
            }
        }
        fs::create_dir_all(root)?;
        cs2_runtime::write_private_file(&root.join("soundconf.override"), &bytes)?;
        Ok(())
    }

    fn path_value(&self, path: &[i32], default: i32, value: fn(&DesktopSoundPart) -> i32) -> i32 {
        let mut parts = self.parts.as_slice();
        let mut result = default;
        for id in path {
            result = default;
            if let Some(part) = parts.iter().find(|part| part.id == *id) {
                result = value(part);
                parts = &part.children;
            }
        }
        result
    }

    fn find_path(&self, name: &[u8], mode: SoundMatch) -> Vec<&DesktopSoundPart> {
        let name = trim_nul(name);
        let name = normalize_sound_name(name);
        let mut stack = self
            .parts
            .iter()
            .rev()
            .map(|part| (part, 0usize))
            .collect::<Vec<_>>();
        let mut path = Vec::new();
        while let Some((part, depth)) = stack.pop() {
            path.truncate(depth);
            path.push(part);
            let key = normalize_sound_name(match mode {
                SoundMatch::Name => &part.name,
                SoundMatch::Type => &part.type_name,
                SoundMatch::Prefix => &part.file_prefix,
            });
            let matched = if matches!(mode, SoundMatch::Prefix) {
                !key.is_empty() && name.starts_with(&key)
            } else {
                name == key
            };
            if matched {
                return path;
            }
            stack.extend(part.children.iter().rev().map(|part| (part, depth + 1)));
        }
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy)]
enum SoundMatch {
    Name,
    Type,
    Prefix,
}

impl SoundChannelState {
    fn is_playing(&self) -> bool {
        self.handle.is_some() && !self.paused
    }

    fn release(&mut self) {
        self.pending_start = None;
        self.handle = None;
        self.paused = false;
        self.resource = None;
        self.looped = false;
        self.duration_frames = 0;
        self.repeat_remaining = 0;
        self.volume_fade = None;
        self.pan_fade = None;
        self.prepared_audio = None;
        let requested_volume = self.task.requested_volume;
        self.task = sound_task::SoundTaskChannel::default();
        self.task.requested_volume = requested_volume;
    }

    fn request_volume(&self) -> f32 {
        (self.volume as i32 as f32 / 100.0).clamp(0.0, 1.0)
    }

    fn request_pan(&self) -> f32 {
        (self.pan as f32 / 100.0).clamp(-1.0, 1.0)
    }
}

#[derive(Debug, Clone)]
struct FesRuntime {
    driver: Option<fes_driver::FesScriptDriver>,
    document: std::sync::Arc<FesDocument>,
    section: usize,
    line: usize,
    wait_frames: u32,
    exit_code: Option<i32>,
    values: BTreeMap<i32, i32>,
    named: BTreeMap<String, i32>,
    input_mode: bool,
    continuous_input: bool,
    media: BTreeMap<String, FesMediaLayer>,
    planes: BTreeMap<String, FesPlaneLayer>,
    animation_random_state: u32,
    focused_object: Option<String>,
    event_return: Option<(usize, usize, u32)>,
    event_target: Option<String>,
    event_bank: Option<i32>,
}

#[derive(Debug, Clone)]
struct FesMediaLayer {
    navigation: fes_driver::main_flow::ImageNavigation,
    metadata: fes_driver::main_flow::GeometryMetadata,
    motion: Option<[u32; 36]>,
    name: String,
    kind: String,
    file: Option<String>,
    source: fes_media::ImageSourceState,
    frame_ids: Vec<u32>,
    selected_id: usize,
    plane: Option<String>,
    position: Point,
    priority: i32,
    clip: Option<Rect>,
    color: Color,
    visible: bool,
    enabled: bool,
    opacity: u8,
    image: Option<RgbaFrame>,
    image_offset: [i32; 2],
    image_base: [i32; 2],
    animation: Option<ImageAnimation>,
    animation_request: fes_media::ImageAnimationRequest,
    animation_display: Option<DisplayState>,
    fade: Option<(i32, i32, i32, i32)>,
}

impl FesMediaLayer {
    fn blank(name: String, kind: String) -> Self {
        let clip = (kind == "CIMAGE").then(|| Rect::new(0, 0, 0, 0));
        Self {
            navigation: Default::default(),
            metadata: Default::default(),
            motion: None,
            name,
            kind,
            file: None,
            source: Default::default(),
            frame_ids: Vec::new(),
            selected_id: 0,
            plane: None,
            position: Point::default(),
            priority: 0,
            clip,
            color: Color::TRANSPARENT,
            visible: false,
            enabled: true,
            opacity: 255,
            image: None,
            image_offset: [0; 2],
            image_base: [0; 2],
            animation: None,
            animation_request: Default::default(),
            animation_display: None,
            fade: None,
        }
    }

    fn is_drawable(&self) -> bool {
        self.file.is_some() || self.color.a != 0
    }

    fn draw_position(&self, planes: &BTreeMap<String, FesPlaneLayer>) -> Point {
        let (plane_position, plane_vram) = self
            .plane
            .as_ref()
            .and_then(|name| planes.get(name))
            .map(|plane| (plane.position, plane.vram))
            .unwrap_or_default();
        let animation_position = self
            .animation_display
            .map(|display| Point::new(display.x, display.y))
            .unwrap_or_default();
        Point::new(
            plane_position
                .x
                .saturating_add(self.position.x)
                .saturating_add(animation_position.x)
                .saturating_add(self.image_offset[0])
                .saturating_sub(self.image_base[0])
                .saturating_sub(plane_vram[0]),
            plane_position
                .y
                .saturating_add(self.position.y)
                .saturating_add(animation_position.y)
                .saturating_add(self.image_offset[1])
                .saturating_sub(self.image_base[1])
                .saturating_sub(plane_vram[1]),
        )
    }
}

#[derive(Debug, Clone)]
struct FesPlaneLayer {
    expose: u32,
    metadata: fes_driver::main_flow::GeometryMetadata,
    motion: Option<[u32; 36]>,
    priority: i32,
    position: Point,
    size: [u32; 2],
    vram: [i32; 2],
    visible: bool,
    opacity: u8,
}

impl Default for FesPlaneLayer {
    fn default() -> Self {
        Self {
            expose: 0,
            metadata: Default::default(),
            motion: None,
            priority: 0,
            position: Point::default(),
            size: [0; 2],
            vram: [0; 2],
            visible: false,
            opacity: 255,
        }
    }
}

#[derive(Debug, Clone)]
struct CstRuntime {
    document: CstDocument,
    scene_name: String,
    input: usize,
    record: usize,
    waiting: bool,
    advance_input_on_resume: bool,
    finished: bool,
    wait_frames: u32,
    choices: Option<Vec<CstChoice>>,
    pending_choice: Option<usize>,
    pending_scene: Option<String>,
    speaker: Vec<u8>,
    text: Vec<u8>,
    encoding: ScriptTextEncoding,
    call_stack: Vec<CstCallFrame>,
    strings: BTreeMap<i32, Vec<u8>>,
    localization: Option<CstlTable>,
    language: String,
    message_fragment: usize,
}

#[derive(Debug, Clone)]
struct CstCallFrame {
    document: CstDocument,
    scene_name: String,
    input: usize,
    record: usize,
    speaker: Vec<u8>,
    text: Vec<u8>,
    localization: Option<CstlTable>,
    language: String,
    message_fragment: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CstChoice {
    id: i32,
    target: String,
    text: String,
    source_text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CstImageKind {
    Background,
    Cg,
    Effect,
    Foreground,
    FrontWindow,
    Particle,
}

impl CstImageKind {
    fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "bg" => Some(Self::Background),
            "cg" => Some(Self::Cg),
            "eg" => Some(Self::Effect),
            "fg" => Some(Self::Foreground),
            "fw" => Some(Self::FrontWindow),
            "pl" => Some(Self::Particle),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Background => "bg",
            Self::Cg => "cg",
            Self::Effect => "eg",
            Self::Foreground => "fg",
            Self::FrontWindow => "fw",
            Self::Particle => "pl",
        }
    }
}

#[derive(Debug, Clone)]
struct CstImageLayer {
    image: RgbaFrame,
    position: Point,
    offset: [i32; 2],
    base: [i32; 2],
    canvas_size: [u32; 2],
    opacity: u8,
}

impl CstImageLayer {
    fn draw_position(&self) -> Point {
        Point::new(
            self.position
                .x
                .saturating_add(self.offset[0])
                .saturating_sub(self.base[0]),
            self.position
                .y
                .saturating_add(self.offset[1])
                .saturating_sub(self.base[1]),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CstRegistration {
    name: [u8; 32],
    value: u32,
    attachments: Vec<[u8; 72]>,
    data: cs2_script::cst_history::HistoryAttachment,
}

#[derive(Debug, Clone, Default)]
struct CstContextState {
    document: Option<CstDocument>,
    command_repairs: Vec<usize>,
    position: [i32; 2],
    registrations: Vec<CstRegistration>,
    history: Vec<CstRegistration>,
    languages: Vec<Vec<u8>>,
    localization: Option<cs2_formats::CstlTable>,
    localization_lookup: cst_context_native::CstlLookup,
    encoding: ScriptTextEncoding,
    source_name: Vec<u8>,
    source_line: u32,
    story: story_semantics::CstStoryPosition,
}

impl CstContextState {
    fn set_localization(&mut self, table: Option<cs2_formats::CstlTable>) {
        self.localization_lookup = table.as_ref().map_or_else(Default::default, |table| {
            cst_context_native::CstlLookup::new(table, self.document.as_ref())
        });
        self.localization = table;
    }

    fn localization_column(&self, language: &[u8]) -> Option<(&cs2_formats::CstlTable, usize)> {
        let table = self.localization.as_ref()?;
        self.languages.binary_search_by(|name| name.as_slice().cmp(language)).ok()?;
        let column = self.localization_lookup.column(table, language)?;
        Some((table, column))
    }

    fn table(&self, index: u32) -> &[CstRegistration] {
        if index == 0 {
            &self.registrations
        } else {
            &self.history
        }
    }

    fn replace_table(&mut self, index: u32, entries: Vec<CstRegistration>) {
        if index == 0 {
            self.registrations = entries;
        } else {
            self.history = entries;
        }
    }
}

struct MotionTaskState {
    name: Vec<u8>,
    group: i32,
    parameters: [u32; 256],
    saved_data: Vec<u8>,
    snapshot_flags: u32,
    external_value: u32,
    origin: u32,
    elapsed: u32,
    running: i32,
    finishing: i32,
    runner: motion_vm::MotionRunner,
}

struct MotionControllerUpdate {
    now: u32,
    skip_unstarted: bool,
    finishing: bool,
    ids: Vec<u32>,
    cursor: usize,
    updated: bool,
    speed_bits: u32,
    step_done: bool,
}

struct MotionControllerState {
    base_properties: [u32; 36],
    properties: [u32; 36],
    speed_bits: u32,
    external_value: u32,
    next_task_id: u32,
    tasks: BTreeMap<u32, MotionTaskState>,
    pending: Option<MotionControllerUpdate>,
}

impl Default for MotionControllerState {
    fn default() -> Self {
        let mut properties = [0_u32; 36];
        for index in [9, 14, 19, 24, 25, 26, 27] {
            properties[index] = 1.0_f32.to_bits();
        }
        properties[28] = u32::MAX;
        properties[35] = 1;
        Self {
            base_properties: properties,
            properties,
            speed_bits: 1.0_f32.to_bits(),
            external_value: 0,
            next_task_id: 1,
            tasks: BTreeMap::new(),
            pending: None,
        }
    }
}

#[derive(Debug, Clone)]
struct MotionSnapshotState {
    controller: u32,
    storage: Vec<u8>,
    size: usize,
}

impl SceneNode {
    fn new(id: u32, kind: u32, parent: u32, name: String) -> Self {
        Self {
            id,
            kind,
            parent,
            name,
            size: [0.0; 2],
            position: [0.0; 3],
            scale: [1.0; 3],
            color: 0xffff_ffff,
            overlay_color: 0,
            visible: false,
            initialized: false,
            fes_block_name: Vec::new(),
            fes_object_prefix: Vec::new(),
            fes_bank: 0,
            fes_parameters: Self::empty_fes_parameters(),
        }
    }

    fn empty_fes_parameters() -> Arc<[i32; 512]> {
        static EMPTY: OnceLock<Arc<[i32; 512]>> = OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| Arc::new([0; 512])))
    }

    fn set_fes_parameters(&mut self, values: &[i32]) {
        if let Some(parameters) = Arc::get_mut(&mut self.fes_parameters) {
            parameters.copy_from_slice(values);
        } else if self.fes_parameters.as_slice() != values {
            self.fes_parameters_mut().copy_from_slice(values);
        }
    }

    fn fes_parameters_mut(&mut self) -> &mut [i32; 512] {
        Arc::make_mut(&mut self.fes_parameters)
    }
}

#[derive(Debug, Clone)]
pub struct HeadlessReport {
    pub root: PathBuf,
    pub scan: GameScan,
    pub compatibility: CompatibilityReport,
    pub engine_profile: cs2_runtime::engine_profile::EngineProfile,
    pub native_call_observations: cs2_runtime::engine_profile::NativeCallObservations,
    pub compatibility_mode: cs2_runtime::compatibility_policy::CompatibilityMode,
    pub compatibility_diagnostics: Vec<cs2_runtime::compatibility_policy::CompatibilityDiagnostic>,
    pub compatibility_diagnostics_dropped: u64,
    pub loaded: Option<LoadedEntry>,
    pub state: RuntimeState,
    pub current_task_id: u32,
    pub scene_nodes: Vec<SceneNode>,
    pub particle_snapshot: ParticleSnapshot,
    pub menu_item_requests: Vec<(u32, u32)>,
    pub debug_mode: u32,
    pub sound_config_enabled: u32,
    pub frame_hash: u64,
    pub frame_size: [u32; 2],
    pub frame_in_progress: bool,
    pub frame_rgba: Vec<u8>,
    pub fes_exit_code: Option<i32>,
    pub events: Vec<LogicEvent>,
    pub log: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCapability {
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibilityReport {
    pub engine_family: String,
    pub detected_variant: String,
    pub primary_executable: Option<String>,
    pub pe_architecture: Option<String>,
    pub imported_modules: Vec<String>,
    pub runtime_profiles: Vec<String>,
    pub resource_extensions: BTreeMap<String, usize>,
    pub script_formats: Vec<String>,
    pub audio_formats: Vec<String>,
    pub video_formats: Vec<String>,
    pub save_formats: Vec<String>,
    pub archive_count: usize,
    pub indexed_archives: usize,
    pub encrypted_archives: usize,
    pub malformed_archives: usize,
    pub configuration_resources: Vec<String>,
    pub window: HostCapability,
    pub input: HostCapability,
    pub audio: HostCapability,
    pub video: HostCapability,
    pub saves: HostCapability,
    pub boundaries: Vec<String>,
}

#[derive(Debug, Clone)]
struct PeSummary {
    architecture: String,
    imports: Vec<String>,
}

/// Queued desktop input that can be consumed by a runtime scheduler.
///
/// The Windows window loop uses the same event shape directly, while this
/// adapter is useful to hosts that poll input outside of winit.
#[derive(Debug, Default)]
pub struct DesktopInputHost {
    events: VecDeque<InputEvent>,
    cursor_visible: bool,
}

impl DesktopInputHost {
    pub fn new() -> Self {
        Self {
            events: VecDeque::new(),
            cursor_visible: true,
        }
    }

    pub fn push(&mut self, event: InputEvent) {
        self.events.push_back(event);
    }

    pub fn extend(&mut self, events: impl IntoIterator<Item = InputEvent>) {
        self.events.extend(events);
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl InputHost for DesktopInputHost {
    fn poll_events(&mut self) -> cs2_runtime::RuntimeResult<Vec<InputEvent>> {
        Ok(self.events.drain(..).collect())
    }

    fn set_cursor_visible(&mut self, visible: bool) -> cs2_runtime::RuntimeResult<()> {
        self.cursor_visible = visible;
        Ok(())
    }
}

pub use audio::{DesktopAudioHost, WavAudioHost, audio_host_for_resources};
pub use movie::{CallbackMoviePresenter, MovieAudioFactory, MovieAudioOutput, MovieFormat, MovieFrame, MovieFramePresenter, MovieFrameSurface, MpegMovieHost};

pub struct DesktopSaveHost {
    store: FileSaveStore,
}

impl DesktopSaveHost {
    pub fn open(root: impl AsRef<Path>) -> cs2_runtime::RuntimeResult<Self> {
        Ok(Self {
            store: FileSaveStore::open(root)?,
        })
    }

    pub fn root(&self) -> &Path {
        self.store.root()
    }

    pub fn save_kind(
        &mut self,
        kind: cs2_runtime::SaveKind,
        state: &RuntimeState,
    ) -> cs2_runtime::RuntimeResult<()> {
        self.store.save(kind, state)
    }

    pub fn load_kind(
        &mut self,
        kind: cs2_runtime::SaveKind,
    ) -> cs2_runtime::RuntimeResult<Option<RuntimeState>> {
        self.store.load(kind)
    }

    pub fn load_kind_for_restart(
        &mut self,
        kind: cs2_runtime::SaveKind,
    ) -> cs2_runtime::RuntimeResult<Option<RuntimeState>> {
        self.store.load_for_restart(kind)
    }

    pub fn save_ordinary(
        &mut self,
        slot: u32,
        state: &RuntimeState,
    ) -> cs2_runtime::RuntimeResult<()> {
        self.store
            .save(cs2_runtime::SaveKind::Ordinary(slot), state)
    }

    pub fn load_ordinary(&mut self, slot: u32) -> cs2_runtime::RuntimeResult<Option<RuntimeState>> {
        self.store.load(cs2_runtime::SaveKind::Ordinary(slot))
    }

    pub fn delete_ordinary(&mut self, slot: u32) -> cs2_runtime::RuntimeResult<()> {
        self.store.delete(cs2_runtime::SaveKind::Ordinary(slot))
    }

    pub fn ordinary_slots(&mut self) -> cs2_runtime::RuntimeResult<Vec<u32>> {
        self.store.list_slots()
    }

    pub fn delete_kind(&mut self, kind: cs2_runtime::SaveKind) -> cs2_runtime::RuntimeResult<()> {
        self.store.delete(kind)
    }

    pub fn list_ordinary_slots(&mut self) -> cs2_runtime::RuntimeResult<Vec<u32>> {
        self.store.list_slots()
    }
}

impl SaveHost for DesktopSaveHost {
    fn save(&mut self, slot: u32, state: &RuntimeState) -> cs2_runtime::RuntimeResult<()> {
        self.store
            .save(cs2_runtime::SaveKind::Ordinary(slot), state)
    }

    fn load(&mut self, slot: u32) -> cs2_runtime::RuntimeResult<Option<RuntimeState>> {
        self.store.load(cs2_runtime::SaveKind::Ordinary(slot))
    }

    fn delete(&mut self, slot: u32) -> cs2_runtime::RuntimeResult<()> {
        self.store.delete(cs2_runtime::SaveKind::Ordinary(slot))
    }

    fn list_slots(&mut self) -> cs2_runtime::RuntimeResult<Vec<u32>> {
        self.store.list_slots()
    }
}

mod host_services;
use host_services::LoggingHost;

#[derive(Clone)]
struct ScriptRandom {
    integer: RandomStream,
    floating: RandomStream,
}

#[derive(Clone)]
struct RandomStream {
    values: [u32; 624],
    index: usize,
}

impl Default for ScriptRandom {
    fn default() -> Self {
        Self::seeded(4357)
    }
}

impl ScriptRandom {
    fn for_session() -> Self {
        calendar_native::script_random_seed()
            .map(Self::seeded)
            .unwrap_or_default()
    }

    fn seeded(seed: u32) -> Self {
        Self {
            integer: RandomStream::seeded(seed),
            floating: RandomStream::seeded(seed),
        }
    }

    fn next_integer(&mut self) -> u32 {
        self.integer.next()
    }

    fn next_float_bits(&mut self) -> u32 {
        ((self.floating.next() as f64 * (1.0 / 4_294_967_295.0)) as f32).to_bits()
    }
}

impl particle_vm::ParticleRandomSource for ScriptRandom {
    fn next_integer(&mut self) -> u32 { ScriptRandom::next_integer(self) }
    fn next_float_bits(&mut self) -> u32 { ScriptRandom::next_float_bits(self) }
}

impl RandomStream {
    fn seeded(mut seed: u32) -> Self {
        let mut values = [0_u32; 624];
        for value in &mut values {
            let high = seed & 0xffff_0000;
            seed = seed.wrapping_mul(69069).wrapping_add(1);
            *value = high | (seed >> 16);
            seed = seed.wrapping_mul(69069).wrapping_add(1);
        }
        Self { values, index: 624 }
    }

    fn next(&mut self) -> u32 {
        if self.index == 624 {
            for index in 0..624 {
                let y = (self.values[index] & 0x8000_0000)
                    | (self.values[(index + 1) % 624] & 0x7fff_ffff);
                self.values[index] = self.values[(index + 397) % 624]
                    ^ (y >> 1)
                    ^ if y & 1 != 0 { 0x9908_b0df } else { 0 };
            }
            self.index = 0;
        }
        let mut value = self.values[self.index];
        self.index += 1;
        value ^= value >> 11;
        value ^= (value << 7) & 0x9d2c_5680;
        value ^= (value << 15) & 0xefc6_0000;
        value ^ (value >> 18)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PlayerFramePhase {
    #[default]
    Start,
    Input,
    Children,
    Root,
    Fes,
    Particles,
    Messages,
    Configuration,
    Render,
}

#[derive(Clone)]
struct PendingFesInput {
    code: u32,
    physical: Option<InputEvent>,
}

pub struct HeadlessPlayer {
    root: GameRoot,
    scan: GameScan,
    compatibility: OnceLock<CompatibilityReport>,
    current_task_id: u32,
    save_root: PathBuf,
    default_entry: Option<String>,
    frame_phase: PlayerFramePhase,
    visual_progress: visual_progress::VisualProgress,
    host_work_budget: Option<std::time::Duration>,
    host_frame_budget_yielded: bool,
    host_tick_pacer: Option<host_pacing::TickPacer>,
    fast_forward_presented_at: Option<std::time::Instant>,
    fast_forward_preview_skipped: bool,
    particle_frame_cursor: Option<i32>,
    external_size: usize,
    configured_shared_slots: usize,
    shared_values: Vec<u32>,
    current_parameter: u32,
    menu_item_requests: Vec<(u32, u32)>,
    debug_mode: u32,
    sound_config_enabled: u32,
    auto_select: u32,
    string_values: BTreeMap<u32, Vec<u8>>,
    next_task_id: u32,
    task_parents: native_tasks::TaskParentLinks,
    scene_nodes: BTreeMap<u32, SceneNode>,
    image_handles: BTreeMap<u32, RgbaFrame>,
    image_resources: BTreeMap<u32, DesktopImageResource>,
    backlogs: BTreeMap<u32, DesktopBacklog>,
    script_replacements: BTreeMap<Vec<u8>, Vec<u8>>,
    particles: BTreeMap<u32, ParticleObjectState>,
    record_stacks: BTreeMap<u32, DesktopRecordStack>,
    input_task: DesktopInputTask,
    task_vms: BTreeMap<u32, Vm>,
    system_config_blocks: [Vec<u8>; 4],
    css_handles: BTreeMap<u32, CssFile>,
    integer_maps: BTreeMap<u32, BTreeMap<Vec<u8>, u32>>,
    data_services: data_services::DataServices,
    cst_contexts: BTreeMap<u32, CstContextState>,
    motion_controllers: BTreeMap<u32, MotionControllerState>,
    motion_snapshots: BTreeMap<u32, MotionSnapshotState>,
    message_wait_address: Option<u32>,
    pending_messages: VecDeque<[u32; 4]>,
    pending_fes_events: VecDeque<PendingFesInput>,
    audio_input_deferred: bool,
    audio_configuration_deferred: bool,
    canvas: Canvas,
    graphics_canvas: Canvas,
    scene_compositor: scene_compositor::SceneCompositor,
    scene_render_jobs: Option<scene_render_jobs::SceneRenderJobs>,
    #[cfg(all(feature = "gpu-raster", any(windows, target_os = "android")))]
    gpu_context: gpu_raster::RasterContext,
    image_frame: Option<RgbaFrame>,
    cst_images: BTreeMap<(CstImageKind, i32), Vec<CstImageLayer>>,
    cst: Option<CstRuntime>,
    xml_handles: BTreeMap<u32, ConfigXml>,
    next_xml_handle: u32,
    state: RuntimeState,
    capture_script_evidence: bool,
    loaded: Option<LoadedEntry>,
    vm: Option<Vm>,
    audio_host: DesktopAudioHost,
    movie_host: MpegMovieHost,
    movie_playbacks: BTreeMap<u32, u64>,
    movie_resources: BTreeMap<u32, String>,
    sound_channels: BTreeMap<u32, SoundChannelState>,
    sound_groups: Vec<SoundGroup>,
    sound_config: DesktopSoundConfig,
    script_random: ScriptRandom,
    script_encoding: ScriptTextEncoding,
    font: Arc<[text::LoadedFont]>,
    events: Vec<LogicEvent>,
    log: Vec<String>,
    particle_snapshot: PublishedParticles,
}

enum CstTableLayout {
    Legacy,
    Current { include_data: bool },
}

struct DesktopMotionServices<'a> {
    random: &'a mut ScriptRandom,
    events: &'a mut Vec<LogicEvent>,
    frame: u64,
}

impl motion_vm::MotionServices for DesktopMotionServices<'_> {
    fn random_integer(&mut self) -> u32 { self.random.next_integer() }
    fn random_float_bits(&mut self) -> u32 { self.random.next_float_bits() }
    fn debug(&mut self, text: &[u8]) -> cs2_script::Result<()> {
        self.events.push(LogicEvent {
            frame: self.frame,
            kind: "motion-debug".into(),
            detail: encoding_rs::SHIFT_JIS.decode(text).0.into_owned(),
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "player_tests.rs"]
mod tests;

/// Pure settings operations used by native platform adapters.
pub mod host_ui {
    pub use crate::settings_menu_native::{settings_decimal_text, settings_decimal_value,
        settings_preset_edit, settings_sound_edit, input_view_checks, font_face_indices, font_select, font_reset};
}
#[cfg(all(windows, feature = "gpu-raster"))]
pub use portable_host::{HostWindowsDevice, HostWindowsSurface};

mod script_host;

mod legacy_cst_runtime;
mod legacy_fes_runtime;
mod compatibility_report;
mod player_session;
mod player_support;
use player_support::*;
pub use player_support::{run, run_headless, run_headless_with_message, run_headless_with_messages, run_headless_with_encoding};

mod player_tick;
mod player_scene;
