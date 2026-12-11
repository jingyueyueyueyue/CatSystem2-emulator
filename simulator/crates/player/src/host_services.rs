//! Scoped service borrows. VM dispatch receives explicit subsystem capabilities.
//! No allocation, VM replacement, or implicit Deref grants cross-service access.
use super::*;

pub(super) struct ObservationBorrow<'a> {
    pub(super) events: &'a mut Vec<LogicEvent>,
    pub(super) capture_script_evidence: bool,
    pub(super) frame: u64,
}

pub(super) struct ExecutionBorrow<'a> {
    pub(super) configured_shared_slots: usize,
    pub(super) text_encoding: ScriptTextEncoding,
    pub(super) shared_values: &'a mut Vec<u32>,
    pub(super) current_parameter: &'a mut u32,
    pub(super) current_task_id: u32,
    pub(super) pointer_position: [i32; 2],
    pub(super) task_time: u32,
    pub(super) task_origin: u32,
    pub(super) auto_select: u32,
    pub(super) scene_animation_enabled: u32,
    pub(super) fullscreen: u32,
    pub(super) fullscreen_mw_pos: u32,
    pub(super) next_task_id: &'a mut u32,
    pub(super) task_parents: &'a mut native_tasks::TaskParentLinks,
    pub(super) input_task: &'a mut DesktopInputTask,
    pub(super) task_vms: &'a mut BTreeMap<u32, Vm>,
    pub(super) message_wait_address: &'a mut Option<u32>,
    pub(super) script_random: &'a mut ScriptRandom,
    pub(super) menu_item_requests: &'a mut Vec<(u32, u32)>,
    pub(super) debug_mode: u32,
    pub(super) sound_config_enabled: u32,
}

pub(super) struct StorageBorrow<'a> {
    pub(super) xml_handles: &'a mut BTreeMap<u32, ConfigXml>,
    pub(super) next_xml_handle: &'a mut u32,
    pub(super) script_replacements: &'a BTreeMap<Vec<u8>, Vec<u8>>,
    pub(super) string_values: &'a mut BTreeMap<u32, Vec<u8>>,
    pub(super) backlogs: &'a mut BTreeMap<u32, DesktopBacklog>,
    pub(super) record_stacks: &'a mut BTreeMap<u32, DesktopRecordStack>,
    pub(super) system_config_blocks: &'a mut [Vec<u8>; 4],
    pub(super) css_handles: &'a mut BTreeMap<u32, CssFile>,
    pub(super) integer_maps: &'a mut BTreeMap<u32, BTreeMap<Vec<u8>, u32>>,
    pub(super) cst_contexts: &'a mut BTreeMap<u32, CstContextState>,
    pub(super) motion_controllers: &'a mut BTreeMap<u32, MotionControllerState>,
    pub(super) motion_snapshots: &'a mut BTreeMap<u32, MotionSnapshotState>,
    pub(super) save_root: &'a Path,
}

pub(super) struct SceneBorrow<'a> {
    pub(super) scene_nodes: &'a mut BTreeMap<u32, SceneNode>,
    pub(super) image_handles: &'a mut BTreeMap<u32, RgbaFrame>,
    pub(super) image_resources: &'a mut BTreeMap<u32, DesktopImageResource>,
    pub(super) canvas: Option<&'a mut Canvas>,
    pub(super) back_buffer: Option<&'a Canvas>,
    pub(super) particles: &'a mut BTreeMap<u32, ParticleObjectState>,
}

pub(super) struct MediaBorrow<'a> {
    pub(super) audio_host: &'a mut dyn AudioHost,
    pub(super) movie_host: Option<&'a mut MpegMovieHost>,
    pub(super) movie_playbacks: &'a mut BTreeMap<u32, u64>,
    pub(super) movie_resources: &'a mut BTreeMap<u32, String>,
    pub(super) sound_channels: &'a mut BTreeMap<u32, SoundChannelState>,
    pub(super) sound_groups: &'a [SoundGroup],
    pub(super) sound_config: &'a mut DesktopSoundConfig,
}

pub(super) struct LoggingHost<'a> {
    pub(super) observation: ObservationBorrow<'a>,
    pub(super) execution: ExecutionBorrow<'a>,
    pub(super) storage: StorageBorrow<'a>,
    pub(super) scene: SceneBorrow<'a>,
    pub(super) media: MediaBorrow<'a>,
    pub(super) resources: &'a ResourceIndex,
    pub(super) data_services: &'a mut data_services::DataServices,
}
